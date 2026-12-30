//! The context bar: how much of the model's window the last prompt took, drawn the same way
//! wherever it is read.
//!
//! Three surfaces show this number — the line under the composer, the full-screen read-out, and the
//! dashboard's stats row — and they had three arithmetics. The dashboard's was the one that was
//! wrong: its denominator was the compaction rail because that was the only number the stats event
//! carried, so `ctx 12.3K/279K` was saying the prompt was 4% of a number the model had never been
//! told, and the rail's own share of the window was drawn nowhere.
//!
//! So the shape lives here, and a surface only chooses a width and a colour. That is the whole
//! point: a bar whose denominator differs per screen is a bar two screens can disagree about.

/// The column where compaction begins. `│` is one cell wide in a monospaced terminal and reads as
/// a tripwire even where there is no colour at all.
pub const MARKER: char = '│';

/// The fill once it has reached the marker: the "living on borrowed time" zone. A shape rather
/// than a colour, so it survives a pipe, a `--no-color` run, and a screenshot.
pub const PAST_MARKER: char = '▓';

/// `1234` → `1.2K`, `1234567` → `1.2M`. One decimal below 100 units, none above, so the
/// numbers stop changing width on every turn.
pub fn short_tokens(n: u64) -> String {
    match n {
        0..=999 => n.to_string(),
        1_000..=999_999 => {
            let v = n as f64 / 1_000.0;
            if v < 100.0 {
                format!("{v:.1}K")
            } else {
                format!("{v:.0}K")
            }
        }
        _ => {
            let v = n as f64 / 1_000_000.0;
            if v < 100.0 {
                format!("{v:.1}M")
            } else {
                format!("{v:.0}M")
            }
        }
    }
}

/// A proportional bar. `width` cells; the fill is clamped, so an over-budget prompt shows a
/// full bar rather than a panic or a negative count.
///
/// A tiny but non-zero fill would otherwise round to nothing and read as "empty", so it gets
/// a one-eighth block — the smallest thing that is still true.
pub fn bar(fraction: f64, width: usize) -> String {
    // `#1399`: no cells, no bar. The one-eighth fill below is drawn as `width - 1` empty cells,
    // which a zero width underflows — `bar_marked` has always guarded this and this one, the
    // entry point the other surfaces call directly, did not.
    if width == 0 {
        return String::new();
    }
    let fraction = fraction.clamp(0.0, 1.0);
    let filled = ((fraction * width as f64).round() as usize).min(width);
    if filled == 0 && fraction > 0.0 {
        return format!("▏{}", "░".repeat(width - 1));
    }
    format!("{}{}", "█".repeat(filled), "░".repeat(width - filled))
}

/// A bar whose denominator is the whole window, with the compaction threshold marked as one
/// column. `share` and `marker` are both shares of that window; `marker` outside `(0, 1)` is
/// not a tripwire (`0` is off, `1` is the hard limit the bar's own end already is) and the bar
/// falls back to being unmarked.
///
/// The marker takes its cell from the fill, so it stays visible at every share including
/// zero — a tripwire nobody can see before it trips is not a tripwire. It lands on the cell
/// that *contains* the threshold (floor), so `marker = 0.85` on a 10-cell bar is column 8 of
/// 0–9, between the 80% and 90% cells. Once the fill reaches the marker the fill itself changes
/// shape: `▓` is the "living on borrowed time" zone, a fact a pipe and a monochrome terminal
/// both keep, rather than a silent relabelling of the denominator.
pub fn bar_marked(share: f64, marker: f64, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let show = !marker.is_nan() && marker > 0.0 && marker < 1.0;
    if !show {
        return bar(share, width);
    }
    let column = ((marker * width as f64) as usize).min(width - 1);
    let share = share.clamp(0.0, 1.0);
    let filled = ((share * width as f64).round() as usize).min(width);
    let fill = if share >= marker { PAST_MARKER } else { '█' };
    let mut cells: Vec<char> = (0..width)
        .map(|i| {
            if i == column {
                MARKER
            } else if i < filled {
                fill
            } else {
                '░'
            }
        })
        .collect();
    // The sliver rule of `bar`, unless the marker already owns that first cell.
    if filled == 0 && share > 0.0 && column != 0 {
        cells[0] = '▏';
    }
    cells.into_iter().collect()
}

/// One reading of the context bar: what was used, out of what, with the tripwire where the
/// compaction policy puts it.
///
/// `#1304`: the denominator is the model's **window** and nothing else. A rail pinned in
/// `provider.context_budget_tokens` is a mark on that bar, never its axis — and when the rail is
/// as large as the window there is no mark to draw, so the read-out names it at the end instead.
/// An install that pins a rail and states no window gets no percentage at all: `used` is the
/// server's count and the rail is an estimate, and a ratio of two different measurements is a
/// number no surface can back.
///
/// `used` is `None` before the first turn, which is not the same as zero: a bar that is 0% full
/// and a bar that has not been measured look identical, and only one of them is a fact.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Reading {
    /// Tokens in the last assembled prompt. The server's own count when it gave one, else the
    /// runtime's estimate from characters.
    pub used: Option<u64>,
    /// The model's window where it is known, else the configured rail, else 0 for "nobody
    /// stated a number".
    pub denominator: usize,
    /// Where compaction starts, as a share of the denominator. `None` when it is off, unknown, or
    /// at the bar's end (a mark that cannot be drawn).
    pub marker: Option<f64>,
    /// The rail a person pinned in `provider.context_budget_tokens`, in estimated tokens. It is
    /// not the denominator; it is what the read-out names when it cannot be a mark.
    pub rail: Option<usize>,
}

impl Reading {
    pub fn new(used: Option<u64>, denominator: usize, marker: Option<f64>) -> Self {
        Self {
            used,
            denominator,
            marker,
            rail: None,
        }
    }

    /// The pinned rail in force, when there is one (`#1304`).
    pub fn with_rail(mut self, rail: usize) -> Self {
        self.rail = (rail > 0).then_some(rail);
        self
    }

    /// Whether the rail in force sits at the window's end, so the bar cannot mark it — the case
    /// the read-out has to name in words because it cannot draw it.
    pub fn rail_at_the_end(&self) -> bool {
        self.rail.is_some() && self.denominator > 0 && self.marker.is_none()
    }

    /// The fill as a share of the window. `None` when there is nothing to be a share of.
    pub fn share(&self) -> Option<f64> {
        let used = self.used?;
        (self.denominator > 0).then_some(used as f64 / self.denominator as f64)
    }

    /// Whether the prompt has gone past the tripwire. False when there is no tripwire.
    pub fn passed(&self) -> bool {
        match (self.share(), self.marker) {
            (Some(share), Some(marker)) => share >= marker,
            _ => false,
        }
    }

    /// The bar itself, `width` cells wide. Callers that render a read-out go through
    /// [`Self::pieces`], which drops the bar entirely before the first turn (`#3027`); this is the
    /// raw drawing, and it still marks the tripwire on an empty fill for a surface that wants it.
    pub fn bar(&self, width: usize) -> String {
        bar_marked(
            self.share().unwrap_or(0.0),
            self.marker.unwrap_or(0.0),
            width,
        )
    }

    /// The read-out's parts, for a surface that colours them differently: `12.3K/328K`, the bar
    /// with its tripwire, `4%`, and — when nobody stated a denominator — the reason there is no
    /// bar instead of a bar against a number the model was never told.
    pub fn pieces(&self, width: usize) -> Pieces {
        // `#3027`: before the first turn nothing has been measured, so there is no gauge to draw
        // and no tripwire to mark — an empty bar plus a red rail reads as `0% used` against a
        // denominator nobody measured, which is the same lie the `--` in the numbers refuses. The
        // window and the rail are facts about the process, not about a turn, and `/status` states
        // them (`budget_line`); the one line reprinted under every prompt says `ctx --` and stops.
        // The web has read `ctx --` before the first turn all along (`index.html`).
        //
        // The one case this does not swallow: **no denominator at all**, where there is nothing to
        // be a share of and `no budget` is the answer to a different question (`#1304`). That
        // stays, measured or not.
        if self.used.is_none() && (self.denominator > 0 || self.rail.is_some()) {
            return Pieces {
                numbers: "--".to_string(),
                bar: String::new(),
                percent: None,
                note: None,
            };
        }
        if self.denominator == 0 {
            // `#1304`: a pinned rail with no window is not a bar. `used` is the server's count of
            // the last prompt and the rail is `ceil(chars / 4)`, so the two may be written side by
            // side only with the word that says which is which — and never as a percentage.
            if let Some(rail) = self.rail {
                return Pieces {
                    numbers: match self.used {
                        Some(used) => format!(
                            "{} of {} rail (estimated)",
                            short_tokens(used),
                            short_tokens(rail as u64)
                        ),
                        None => format!("-- of {} rail (estimated)", short_tokens(rail as u64)),
                    },
                    bar: String::new(),
                    percent: None,
                    note: None,
                };
            }
            return Pieces {
                numbers: match self.used {
                    Some(used) => format!("{} tokens", short_tokens(used)),
                    None => "--".to_string(),
                },
                bar: String::new(),
                percent: None,
                note: Some("no budget"),
            };
        }
        let denom = short_tokens(self.denominator as u64);
        Pieces {
            numbers: match self.used {
                Some(used) => format!("{}/{}", short_tokens(used), denom),
                None => format!("--/{denom}"),
            },
            bar: self.bar(width),
            percent: self.share().map(|s| format!("{:.0}%", s * 100.0)),
            note: self
                .rail_at_the_end()
                .then_some("compacts at 100% of the window, rail `provider.context_budget_tokens`"),
        }
    }

    /// The whole read-out in words: `ctx 12.3K/328K ██░░░░░░│░░ 4%`, `ctx --` before the first
    /// turn (`#3027`), or a plain token count when nobody stated a denominator.
    ///
    /// The three surfaces read this, and the two that draw colour read [`Self::pieces`], so none
    /// of them can drift into a second opinion about a percentage.
    pub fn text(&self, width: usize) -> String {
        self.pieces(width).text()
    }
}

/// One read-out, in the pieces a surface needs to colour it.
#[derive(Debug, Clone, PartialEq)]
pub struct Pieces {
    /// `12.3K/328K`, `--` before the first turn (`#3027`), or `12.3K tokens`.
    pub numbers: String,
    /// The bar, tripwire included. Empty when there is no denominator.
    pub bar: String,
    /// `4%` — absent before the first turn, and when there is nothing to be a share of.
    pub percent: Option<String>,
    /// Why there is no bar: `no budget`.
    pub note: Option<&'static str>,
}

impl Pieces {
    /// The pieces as one line, with the `ctx` word that keeps a bar from reading as a stray
    /// drawing next to `first 5.2s`.
    pub fn text(&self) -> String {
        let mut out = format!("ctx {}", self.numbers);
        if !self.bar.is_empty() {
            out.push(' ');
            out.push_str(&self.bar);
        }
        if let Some(percent) = &self.percent {
            out.push(' ');
            out.push_str(percent);
        }
        if let Some(note) = self.note {
            out.push_str(" · ");
            out.push_str(note);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bar_is_the_same_shape_when_the_denominator_is_the_window() {
        let r = Reading::new(Some(30_000), 100_000, Some(0.8));
        assert_eq!(r.text(10), "ctx 30.0K/100K ███░░░░░│░ 30%");
        // Where the rail sits, and that the fill changes shape past it.
        assert!(!r.passed());
        let past = Reading::new(Some(90_000), 100_000, Some(0.8));
        assert!(past.passed());
        assert!(past.bar(10).contains(PAST_MARKER), "{}", past.bar(10));
    }

    /// `#1399`: a zero-width bar has nothing to draw — and the one-eighth fill used to ask for
    /// `width - 1` empty cells, which is a panic in a debug build and a `usize::MAX` repeat in a
    /// release one. `bar_marked` has always guarded it; this is the entry point that did not.
    #[test]
    fn a_zero_width_bar_is_empty_instead_of_underflowing() {
        assert_eq!(bar(0.01, 0), "");
        assert_eq!(bar(0.0, 0), "");
        assert_eq!(bar(1.0, 0), "");
        assert_eq!(bar_marked(0.01, 0.8, 0), "");
        // One cell is still one cell, with the tiny-fill marker on it.
        assert_eq!(bar(0.01, 1), "▏");
    }

    #[test]
    fn no_turn_yet_is_not_zero_percent() {
        let r = Reading::new(None, 328_000, Some(0.85));
        // `#3027`: nothing measured yet, so there is no gauge, no tripwire and no denominator on
        // this one line — `ctx --`, exactly what the dashboard has always printed before turn 1.
        assert_eq!(r.text(10), "ctx --");
        let pieces = r.pieces(10);
        assert!(pieces.bar.is_empty(), "no empty gauge: {:?}", pieces.bar);
        assert!(
            !r.text(10).contains(MARKER),
            "no red tripwire against a number nobody measured: {}",
            r.text(10)
        );
        assert!(pieces.percent.is_none() && pieces.note.is_none());
        assert_eq!(r.share(), None);
        assert!(!r.passed());
        // And a measured turn still draws the gauge against the window.
        let live = Reading::new(Some(12_300), 328_000, Some(0.85));
        assert!(
            live.text(10).starts_with("ctx 12.3K/328K "),
            "{}",
            live.text(10)
        );
        assert!(live.text(10).ends_with(" 4%"), "{}", live.text(10));
    }

    #[test]
    fn a_window_nobody_stated_says_so_instead_of_dividing_by_it() {
        let r = Reading::new(Some(5_000), 0, None);
        assert_eq!(r.text(10), "ctx 5.0K tokens · no budget");
        assert_eq!(Reading::new(None, 0, None).text(10), "ctx -- · no budget");
        assert_eq!(r.bar(10), "░░░░░░░░░░");
    }

    /// One decimal below a hundred units, none above, so a number stops changing width as it
    /// grows — the reason a bar next to it does not shuffle sideways every turn.
    #[test]
    fn token_counts_stay_short_and_stable_width() {
        assert_eq!(short_tokens(0), "0");
        assert_eq!(short_tokens(999), "999");
        assert_eq!(short_tokens(1_234), "1.2K");
        assert_eq!(short_tokens(23_100), "23.1K");
        assert_eq!(short_tokens(327_680), "328K");
        assert_eq!(short_tokens(1_234_567), "1.2M");
        assert_eq!(short_tokens(12_000_000), "12.0M");
    }

    #[test]
    fn a_tiny_fill_still_shows_a_sliver() {
        assert_eq!(bar(0.002, 4), "▏░░░");
        assert_eq!(bar(0.0, 4), "░░░░", "zero really is empty");
    }

    #[test]
    fn the_bar_clamps_instead_of_overflowing() {
        assert_eq!(bar(0.0, 4), "░░░░");
        assert_eq!(bar(0.5, 4), "██░░");
        assert_eq!(bar(1.0, 4), "████");
        assert_eq!(bar(4.0, 4), "████", "an over-budget prompt fills the bar");
        assert_eq!(
            bar(-1.0, 4),
            "░░░░",
            "and a nonsense value cannot underflow"
        );
    }

    #[test]
    fn a_marked_bar_puts_the_tripwire_where_the_policy_says_and_never_hides_it() {
        // 0.85 of a 10-cell bar is the cell covering 80–90%, so column 8 (0-indexed).
        assert_eq!(bar_marked(0.0, 0.85, 10), "░░░░░░░░│░", "visible at zero");
        assert_eq!(bar_marked(0.5, 0.85, 10), "█████░░░│░");
        assert_eq!(
            bar_marked(1.0, 0.85, 10),
            "▓▓▓▓▓▓▓▓│▓",
            "a full window is past the tripwire, and the marker still owns its cell"
        );
    }

    #[test]
    fn a_marked_bar_marks_the_edges_of_the_scale_honestly() {
        // The cell containing the threshold, not the nearest one: 0.85 * 10 = 8.5 floors to 8.
        assert_eq!(
            bar_marked(0.82, 0.85, 10),
            "████████│░",
            "just under is not passed"
        );
        assert_eq!(
            bar_marked(0.85, 0.85, 10),
            "▓▓▓▓▓▓▓▓│░",
            "at the threshold the fill itself changes state"
        );
        // A threshold in the first cell still leaves a bar behind it.
        assert_eq!(bar_marked(0.0, 0.05, 10), "│░░░░░░░░░");
        assert_eq!(
            bar_marked(0.0, 0.85, 1),
            "│",
            "a one-cell bar has no room but the marker"
        );
        assert_eq!(bar_marked(0.5, 0.85, 0), "", "no width, no bar");
    }

    /// `#1304`: a rail equal to the window is drawn at the bar's end and *named* there. The bar
    /// cannot carry a mark at 100% (`bar_marked` refuses a marker that is not below the end, and
    /// that is right for the shape), so the sentence is what keeps `87%` with no `│` from reading
    /// as a tripwire that was missed.
    #[test]
    fn a_rail_at_the_window_is_named_at_the_end_instead_of_being_a_mark() {
        let r = Reading::new(Some(286_294), 327_680, None).with_rail(327_680);
        let pieces = r.pieces(10);
        assert_eq!(pieces.numbers, "286K/328K", "the window is still the axis");
        assert_eq!(pieces.percent.as_deref(), Some("87%"));
        assert!(
            !pieces.bar.contains(MARKER),
            "no mark to draw: {}",
            pieces.bar
        );
        assert!(r.rail_at_the_end());
        assert!(
            pieces
                .note
                .unwrap_or_default()
                .contains("100% of the window")
                && pieces
                    .note
                    .unwrap_or_default()
                    .contains("context_budget_tokens"),
            "the rail is named: {:?}",
            pieces.note
        );
        assert_eq!(
            r.text(10),
            "ctx 286K/328K █████████░ 87% · compacts at 100% of the window, rail \
             `provider.context_budget_tokens`"
        );
    }

    /// `#1304`: below the window the rail is a mark at its own share, exactly as `compact_at` is —
    /// the two differ in where the number comes from, not in how it is drawn.
    #[test]
    fn a_rail_below_the_window_is_a_mark_at_its_share() {
        let r = Reading::new(Some(0), 327_680, Some(0.85)).with_rail(278_528);
        assert_eq!(r.text(10), "ctx 0/328K ░░░░░░░░│░ 0%");
        assert!(r.marker.is_some() && !r.rail_at_the_end());
        assert!(r.pieces(10).note.is_none(), "the mark is the statement");
    }

    /// `#1304`: no window and a pinned rail prints what each number measures, and no percentage.
    #[test]
    fn a_rail_with_no_window_is_not_a_percentage() {
        let r = Reading::new(Some(286_294), 0, None).with_rail(327_680);
        let pieces = r.pieces(10);
        assert_eq!(pieces.numbers, "286K of 328K rail (estimated)");
        assert!(pieces.bar.is_empty(), "{}", pieces.bar);
        assert!(
            pieces.percent.is_none(),
            "counts over an estimate is not a share"
        );
        assert_eq!(r.text(10), "ctx 286K of 328K rail (estimated)");
        // `#3027`: before the first turn there is still nothing measured, so the rail is not drawn
        // against a `--` count either — the same quiet `ctx --` every other idle reading gives.
        assert_eq!(
            Reading::new(None, 0, None).with_rail(327_680).text(10),
            "ctx --"
        );
    }

    #[test]
    fn a_marker_outside_the_scale_is_not_drawn_at_all() {
        assert_eq!(
            bar_marked(0.5, 0.0, 10),
            bar(0.5, 10),
            "compact_at = 0 is off: an unmarked bar"
        );
        assert_eq!(
            bar_marked(0.5, 1.0, 10),
            bar(0.5, 10),
            "the hard limit is the bar's own end"
        );
        assert_eq!(bar_marked(0.5, f64::NAN, 10), bar(0.5, 10));
    }
}
