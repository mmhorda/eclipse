//! Drawing. Takes [`App`] and a frame; touches no state.
//!
//! The transcript is laid out here rather than with a scrolling widget, because the
//! window it shows depends on how many lines the blocks wrap to — which is only known
//! once the width is known, which is only known inside `draw`.

use super::app::{
    self, Activity, App, Block, Help, Menu, NewConfirm, NoteKind, Picker, ToolState, Welcome,
};
use crate::approve::Choice;
use crate::status;
use eclipse_core::md;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block as Box_, BorderType, Clear, Paragraph, Wrap};
use ratatui::Frame;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

const ACCENT: Color = rgb(eclipse_core::palette::ACCENT);
/// The two ends of the wordmark's gradient: warm cream at the top of the letters, amber at the
/// foot. The ring that used to sit beside them is gone; the letters keep the light, because a
/// wordmark in one flat colour reads as a heading and this is meant to read as a mark.
const WORDMARK_TOP: Color = rgb(eclipse_core::palette::WORDMARK_TOP);
const WORDMARK_FOOT: Color = rgb(eclipse_core::palette::WORDMARK_FOOT);
const USER: Color = rgb(eclipse_core::palette::USER);
const OK: Color = rgb(eclipse_core::palette::OK);
const BAD: Color = rgb(eclipse_core::palette::BAD);
const WARN: Color = rgb(eclipse_core::palette::WARN);
// `#3037`: the ANSI slot 8 is darker than `(96, 96, 96)` on plenty of themes, which put the
// secondary text *below* the faintest rules — the hierarchy upside down, and off the one table.
const DIM: Color = rgb(eclipse_core::palette::DIM);
const FAINT: Color = rgb(eclipse_core::palette::FAINT);

/// One triple from [`eclipse_core::palette`], as the terminal's own colour. The table is the single
/// definition — the dashboard is handed the same numbers as CSS when its page is rendered — so this
/// is a conversion, not a second list that could drift away from it.
const fn rgb((r, g, b): (u8, u8, u8)) -> Color {
    Color::Rgb(r, g, b)
}

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Draw the live region: the tail of anything still being written, the composer, and what the
/// interface has to say about the turn. Everything above this region has already been printed
/// into the terminal's own scrollback, which is where the transcript lives and where the reader
/// scrolls and selects with the terminal's own mouse.
/// `room` is how many lines the pane may occupy above the live region: the terminal's height less
/// the window and the header. A block that asked for more would be printed anyway and its top would
/// scroll off, so the pane is told the truth and picks a shape that fits.
pub fn draw(f: &mut Frame, app: &App, committed: usize, room: usize) {
    let area = f.area();
    // The badge owns a row, and only while there is something to say: it is the top right of
    // the one region that is reliably on screen, and the readout below is already full at 80
    // columns with the context bar, the cache share and the keys.
    let badge_row = u16::from(app.update.is_some());
    // `#723`: one region above the prompt holds all four sections of what the run is doing — the
    // plan (`#657`), the background runs (`#713`), the messages waiting for it and the children
    // it delegated — in a fixed order and inside one height budget. It is laid out here rather
    // than printed into the transcript because it is a read-out: the same stack, at the same
    // place, every frame, and a list printed into the transcript would scroll away exactly when
    // it changed. An empty section costs nothing, so an install with none of them gains no line.
    let panel = panel_lines(app, area.width as usize, panel_budget(area.height));
    // `#1302`: the composer is as tall as the line wraps onto. It comes out of the transcript
    // above, which is `Min(0)` — a long prompt shortens the conversation on screen rather than
    // pushing the composer off it.
    let prompt = prompt_height(&app.input, area.width, area.height);
    let rows = Layout::vertical([
        Constraint::Length(badge_row),
        Constraint::Min(0), // the running turn, as far as it fits
        Constraint::Length(panel.len() as u16), // the four sections, as many as fit
        Constraint::Length(1), // rule
        Constraint::Length(prompt), // composer: one row per drawn row of the line
        Constraint::Length(1), // readout
    ])
    .split(area);

    if badge_row > 0 {
        badge(f, app, rows[0]);
    }
    transcript(f, app, rows[1], committed, room);
    if !panel.is_empty() {
        f.render_widget(Paragraph::new(panel), rows[2]);
    }
    rule(f, rows[3]);
    composer(f, app, rows[4]);
    readout(f, app, rows[5]);

    let card = if let Some(s) = &app.secret {
        // `#2407`: the masked secret prompt is drawn first, above the question and the approval.
        Some(secret_prompt(f, area, s))
    } else if let Some(a) = &app.asking {
        // `#714`: the question takes the frame before the picker and the approval, because it is
        // the only one of the three a run can be stopped on with no other key meaning anything.
        Some(asking(f, area, a))
    } else if let Some(a) = &app.approval {
        // `#857`: the approval is drawn before the picker because keys go to the approval first
        // (`act()`). Drawing a picker on top of a card that is receiving `y`/`s`/`N` hid the call
        // while the keystroke granted it.
        Some(approval(f, area, &a.tool, &a.summary, a.choice))
    } else if let Some(c) = &app.confirm_new {
        // `#1462`: the same precedence the keyboard gives it, one rung below the two the loop can
        // raise on its own.
        Some(new_session(f, area, c))
    } else if let Some(p) = &app.picker {
        Some(picker(f, area, p))
    } else if let Some(h) = &app.help {
        // `#2925`: the help page draws over the whole frame like a list does — `draw` returns the
        // rect so the rule can give way across it.
        Some(help_page(f, area, h))
    } else {
        if let Some(m) = &app.menu {
            menu(f, area, rows[3], m);
        }
        None
    };
    // `#2912`: a card is centred in the whole frame, so at thirteen rows its bottom edge lands on
    // the row the separator rule is drawn on — and the card draws its rounded `╰───╯` over a rule
    // that keeps running on both sides of it, `────╰─────╯────`, which reads as a line leaking
    // through the card's own border. The rule is the frame's, so the frame is what gives way: the
    // card keeps the row it landed on, and the rule is dropped either side of it. Where the card
    // does not reach the rule row this does nothing at all.
    if let Some(rect) = card {
        let bottom = rect.y + rect.height;
        if rows[3].y >= rect.y && rows[3].y < bottom {
            let left = rect.x.saturating_sub(rows[3].x);
            let right = (rows[3].x + rows[3].width).saturating_sub(rect.x + rect.width);
            for (x, span) in [(rows[3].x, left), (rect.x + rect.width, right)] {
                if span > 0 {
                    f.render_widget(
                        Clear,
                        Rect {
                            x,
                            y: rows[3].y,
                            width: span,
                            height: 1,
                        },
                    );
                }
            }
        }
    }
}

/// The share of the live region the panel may take, with a floor so a section with news can still
/// name its row.
///
/// `#723`: one budget for the whole stack — never one per section — and it is the frame's third,
/// because the transcript is the work and the panel is the read-out of it. At `LIVE_HEIGHT` that is
/// six lines; at the thirty rows the geometry is specified at, ten, which leaves the transcript
/// seventeen of its thirty.
fn panel_budget(height: u16) -> usize {
    let share = ((height as usize) / 3).max(6);
    share.min((height as usize).saturating_sub(4))
}

/// The region above the prompt: the plan, the background runs, the flare runs, the words waiting
/// for the run and the children it delegated, in that order, inside one height budget (`#723`,
/// `#1166`).
///
/// Everything here comes from [`eclipse_core::panel`], the same module the dashboard's page reads,
/// so the two fronts cannot draw a different count for the same session or invent a second
/// spelling for a state. An empty section draws nothing at all.
fn panel_lines(app: &App, width: usize, budget: usize) -> Vec<Line<'static>> {
    let sections = eclipse_core::panel::sections(
        app.plan.as_ref(),
        &app.tasks,
        &app.queued,
        &app.children,
        &app.flares,
        eclipse_core::panel::Scope::Session(app.session.as_deref()),
    );
    let stack = eclipse_core::panel::stack(sections, |k| app.section_open(k), budget);
    let room = width.saturating_sub(3);
    let mut out: Vec<Line<'static>> = Vec::new();
    for drawn in &stack.drawn {
        // `▸` is one line with nothing behind it, `▾` is rows: the marks the transcript's folds
        // already use, because they mean the same thing.
        let mark = if drawn.rows.is_empty() { '▸' } else { '▾' };
        out.push(Line::from(vec![
            Span::styled(format!(" {mark} "), Style::default().fg(ACCENT)),
            Span::styled(truncate(&drawn.header, room), Style::default().fg(DIM)),
        ]));
        let widths = column_widths(&drawn.rows, room);
        for row in &drawn.rows {
            let colour = if row.bad {
                BAD
            } else if row.current {
                ACCENT
            } else {
                DIM
            };
            out.push(Line::from(Span::styled(
                format!("   {}", cells_line(&row.cells, &widths, room)),
                Style::default().fg(colour),
            )));
        }
    }
    if let Some(line) = stack.more_line() {
        out.push(Line::from(Span::styled(
            format!(" {line}"),
            Style::default().fg(FAINT),
        )));
    }
    out.truncate(budget);
    out
}

/// Each column's width in a section: as wide as its widest cell, so a table of rows lines up
/// without any front hard-coding a number that a longer session id would break.
///
/// In cells (`#1466`): the number is spent as a *cell* width by [`cells_line`]'s padding and by
/// [`truncate`], so measuring it in `char`s sized a CJK column at half the room it needs and let
/// the table's second column start at a different cell on every row.
fn column_widths(rows: &[eclipse_core::panel::PanelRow], room: usize) -> Vec<usize> {
    let cols = rows.iter().map(|r| r.cells.len()).max().unwrap_or(0);
    let cap = room / cols.max(1);
    (0..cols)
        .map(|i| {
            rows.iter()
                .filter_map(|r| r.cells.get(i))
                .map(|c| UnicodeWidthStr::width(c.as_str()))
                .max()
                .unwrap_or(0)
                .min(cap)
        })
        .collect()
}

/// One row's cells, padded to `widths` and joined by two spaces, cut to `room`.
fn cells_line(cells: &[String], widths: &[usize], room: usize) -> String {
    let mut out = String::new();
    for (i, cell) in cells.iter().enumerate() {
        if i > 0 {
            out.push_str("  ");
        }
        out.push_str(cell);
        if i + 1 < cells.len() {
            let pad = widths
                .get(i)
                .copied()
                .unwrap_or(0)
                .saturating_sub(UnicodeWidthStr::width(cell.as_str()));
            out.push_str(&" ".repeat(pad));
        }
    }
    truncate(&out, room)
}

/// The update badge: `↑ 0.6.1 available · eclipse upgrade`, right-aligned on its own row at the
/// top of the live region. Amber, because it is a thing to do rather than a thing that went
/// wrong, and the command is dimmed so the version is what the eye lands on.
fn badge(f: &mut Frame, app: &App, area: Rect) {
    if let Some(line) = badge_line(app, area.width as usize) {
        f.render_widget(Paragraph::new(line), area);
    }
}

/// The badge's own row at `width` cells, or `None` when the install is current (`#3052`).
///
/// A separate function so the row can be measured: a `TestBackend` clips a draw at the rect the
/// widget was given, so a badge that ran past the pane came back truncated in the buffer and an
/// assertion on the frame passed against the bug. This is the row, before any clipping.
fn badge_line(app: &App, width: usize) -> Option<Line<'static>> {
    let behind = app.update.as_ref()?;
    let pairs = vec![
        (
            format!("↑ {} available", behind.shown_latest()),
            Style::default().fg(WARN),
        ),
        (" · eclipse upgrade".to_string(), Style::default().fg(FAINT)),
    ];
    let shown: usize = pairs
        .iter()
        .map(|(t, _)| UnicodeWidthStr::width(t.as_str()))
        .sum::<usize>()
        .min(width);
    let pad = width.saturating_sub(shown);
    let mut spans = vec![Span::raw(" ".repeat(pad))];
    spans.extend(fitting(pairs, width.saturating_sub(pad)).spans);
    Some(Line::from(spans))
}

/// What a ` · ` separator costs on the header, and the floors the two bounded fields keep when the
/// row has to give something up (`#2081`).
///
/// Two cells is a `…` and a letter, which is what `short_path` needs to say *where* the run is; four
/// is an ellipsis and three letters, which is enough of a session id to tell one from another.
const HEAD_SEP: usize = 3;
const WORKSPACE_FLOOR: usize = 2;
const SESSION_FLOOR: usize = 4;

/// The header's line: the version, the profile, the session and the workspace. Printed once above
/// the first frame, because it is a fact about the session and facts belong in the transcript.
pub fn header_line(app: &App, width: usize) -> Line<'static> {
    let mut spans = vec![
        Span::styled(" ◐ ", Style::default().fg(ACCENT)),
        Span::styled(
            "eclipse",
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            // `#3052`: this span used to carry a trailing space *and* the separator below leads
            // with one, so the header read `eclipse 0.41.21  ·  …` — a double space between the
            // version and the first field that no other pair of fields on the row has.
            format!(" {}", env!("CARGO_PKG_VERSION")),
            Style::default().fg(FAINT),
        ),
    ];
    if let Some(p) = &app.profile {
        // `#1975`: the profile and the session are the two fields nothing bounds — a profile name,
        // a store id — and on a 40-cell header an untruncated one ran past the edge and took the
        // workspace with it. What is left after the fixed head, the separators still to come and
        // the two cells `short_path` needs is shared between them, in that order, and cut with an
        // ellipsis.
        //
        // `#2081`: the session keeps a floor of its own here (`#1466` gave the workspace the same
        // treatment). A header that names the profile and drops the session entirely says less than
        // either of them alone.
        let room = width.saturating_sub(
            cells_of_spans(&spans) + HEAD_SEP + HEAD_SEP + WORKSPACE_FLOOR + SESSION_FLOOR,
        );
        if room > HEAD_SEP {
            spans.push(Span::styled(
                format!(" · {}", truncate(p, room - HEAD_SEP)),
                Style::default().fg(DIM),
            ));
        }
    }
    // `#2081`: a ` · ` belongs to the field behind it. Pushed on its own, a header with no room for
    // the next field ended in a dangling separator — and, at twenty-five cells, one cell past the
    // edge, because a separator costs three and the row had two.
    //
    // The session takes what is left after its own separator *and* the workspace's, so the path the
    // row ends with is never squeezed out by a long session id.
    let room = width.saturating_sub(cells_of_spans(&spans) + HEAD_SEP + HEAD_SEP + WORKSPACE_FLOOR);
    if room > 0 {
        let session = app.session.as_deref().unwrap_or("new session");
        spans.push(Span::styled(" · ", Style::default().fg(FAINT)));
        spans.push(Span::styled(
            truncate(session, room),
            Style::default().fg(DIM),
        ));
    }
    // Keep the head of the line intact and let the workspace shrink into what is left. The spend
    // is in cells (`#1466`): a CJK session id is two columns per `char`, so a `char` budget handed
    // `short_path` more room than the row had and the header ran off the edge.
    let room = width.saturating_sub(cells_of_spans(&spans) + HEAD_SEP);
    // The workspace is the one field that says *where* the run is, so it is the last thing the row
    // gives up: a version string one character longer (0.35.9 → 0.35.10) used to leave exactly eight
    // cells and drop it whole. Two cells is a `…` and a letter, and `short_path` keeps the tail.
    if room >= WORKSPACE_FLOOR {
        spans.push(Span::styled(" · ", Style::default().fg(FAINT)));
        spans.push(Span::styled(
            super::app::short_path(&app.workspace, room),
            Style::default().fg(FAINT),
        ));
    }
    Line::from(spans)
}

fn rule(f: &mut Frame, area: Rect) {
    let line = "─".repeat(area.width as usize);
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(line, Style::default().fg(FAINT)))),
        area,
    );
}

/// How many whole wrapped lines fit in `chars` characters, and whether the last one has to be cut.
///
/// `/reasoning clamp <n>` is a character budget: a preview a folded block is allowed to show.
/// Cutting on a line boundary keeps the preview readable; the one ellipsis marks that there was
/// more.
fn clamp_chars(wrapped: &[String], chars: usize) -> (usize, bool) {
    let mut used = 0usize;
    for (i, line) in wrapped.iter().enumerate() {
        let len = line.chars().count();
        if used + len > chars {
            return (i, true);
        }
        used += len;
    }
    (wrapped.len(), false)
}

/// The same lines the pane is windowed from, for tests that need to see what a block renders as.
#[cfg(test)]
pub fn lines_for_test(app: &App, width: usize, height: usize) -> Vec<Line<'static>> {
    build_lines_from(&app.blocks, 0, app, width, height)
}

/// The transcript as the terminal will hold it: every block, wrapped to `width`.
#[cfg(test)]
pub fn transcript_lines(app: &App, width: usize, height: usize) -> Vec<Line<'static>> {
    build_lines_from(&app.blocks, 0, app, width, height)
}

/// The lines of the blocks in `from..to`, and nothing above `from`.
///
/// The printer used to lay the whole transcript out twice — once as a vector and once again, block
/// by block, to turn two block counts into line offsets (`#758`). Slicing at `to` keeps the indices
/// the view looks up intact, and starting at `from` skips the scrollback entirely.
pub fn transcript_lines_between(
    app: &App,
    from: usize,
    to: usize,
    width: usize,
    height: usize,
) -> Vec<Line<'static>> {
    let to = to.min(app.blocks.len());
    build_lines_from(&app.blocks[..to], from.min(to), app, width, height)
}

/// The last `lines` lines of the *finished* transcript, at `width` (`#2907`).
///
/// The visible screen is wiped by a horizontal shrink — `ratatui` clears it, because every row it
/// had laid out at the old width is now wrong — and by `/clear` (`#2924`). What the reader had on
/// screen goes with it: the terminal's scrollback still holds the earlier copy, but the rows that
/// were visible are blank. This is what puts the tail of the conversation back into them, and it
/// stops at [`finished_blocks`] so a reply that is still streaming is drawn by the live window and
/// nowhere else — printing it here as well would show it twice.
///
/// `#3030`: the exception is the part of a streaming answer that has *already* been handed over —
/// its speaker head and `0..app.tail_chars`. Those rows are in the scrollback already and the live
/// region deliberately does not redraw them, so a wipe would take them off the screen for good.
/// They come back here, and only them.
pub fn transcript_tail(app: &App, width: usize, height: usize, lines: usize) -> Vec<Line<'static>> {
    let finished = finished_blocks(app);
    let mut all = transcript_lines_between(app, 0, finished, width, height);
    // `#3030`: an answer that has already handed part of itself to the scrollback is not in
    // `finished_blocks` — it is still streaming — but the rows the reader had on screen held its
    // head and its handed-over prefix. `build_lines_from` skips both for the live region while
    // `app.tail_header` is true, so a redock that redrew only the finished blocks would leave the
    // answer starting mid-sentence under no speaker. Put back exactly what was handed over: the
    // head and `0..tail_chars`, so the live region still owns the rest and nothing is drawn twice.
    //
    // `finished == app.printed` asks whether the streaming reply is the next block to be printed
    // and nothing finished sits in front of it; `tail_reply` then confirms it is an answer and
    // that the hand-over really happened before `finished_blocks` stopped.
    if app.tail_header && finished == app.printed {
        if let Some((text, false)) = tail_reply(app) {
            let (indent, budget) = margin(width);
            all.extend(reply_head(app, width));
            let upto = app.tail_chars.min(text.chars().count());
            if upto > 0 {
                all.extend(reply_lines(text, 0, upto, budget, indent));
            }
        }
    }
    let keep = lines.min(all.len());
    all[all.len() - keep..].to_vec()
}

/// The block the printer is inside, when that block is an answer (`#837`).
///
/// Only a reply is handed over while it grows. Reasoning is folded to a preview and a count, and a
/// tool call is a handful of lines: neither can outgrow the window, and both would lose their own
/// shape (a fold, a verdict) if part of them were printed mid-flight.
pub fn tail_reply(app: &App) -> Option<(&str, bool)> {
    match app.blocks.get(app.printed) {
        Some(Block::Reply { text, done }) => Some((text.as_str(), *done)),
        _ => None,
    }
}

/// The rule and the name a reply opens with, for the first chunk handed over (`#837`). The rule is
/// left out when the block above already ended on one, exactly as the block renderer does.
fn reply_head(app: &App, width: usize) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    let on_rule = app.printed > 0 && ends_on_rule(&app.blocks[app.printed - 1]);
    if !on_rule {
        out.push(rule_line(width));
    }
    out.push(Line::from(vec![
        Span::styled("◐ ", Style::default().fg(ACCENT)),
        Span::styled("eclipse", Style::default().fg(ACCENT)),
    ]));
    out
}

/// The rest of a reply after `from` characters: what the window still shows, and what the printer
/// still owes when the block finishes (`#837`).
pub fn reply_rest(text: &str, from: usize) -> String {
    text.chars().skip(from).collect()
}

/// The rule and the empty line a finished answer ends with, for a block whose head was handed over
/// while it streamed (`#837`): its closer still has to come from somewhere, and the block renderer
/// never reaches it.
pub fn reply_close(width: usize) -> Vec<Line<'static>> {
    vec![rule_line(width), Line::from("")]
}

/// Indented, wrapped lines of a piece of answer text — no rule, no name, no cursor line: the head of
/// the block already carried those (`#837`).
/// The two cells of margin a reply is drawn inside, and what is left for the text.
///
/// `#948`: the margin is the frame's, so at a width that cannot hold it the margin goes rather
/// than the content — two cells of indent in a one-cell pane is a row the terminal re-wraps
/// however the bar was drawn. `#1005`: one writer applied that and two did not, so the same pane
/// drew differently depending on which path the text arrived by.
fn margin(width: usize) -> (&'static str, usize) {
    if width > 2 {
        ("  ", width - 2)
    } else {
        ("", width)
    }
}

/// Indented, wrapped lines of a piece of answer text — no rule, no name, no cursor line: the head of
/// the block already carried those (`#837`).
///
/// `from` is where the piece starts, in characters, and the parse still starts at the top of
/// `text` — see [`reply_lines`]. `#2353`: the finished flush of an answer whose head was handed to
/// the scrollback while it streamed owes only its remainder, and slicing the text before parsing
/// it made a seam inside a fence lose its `│ ` gutter, draw the closer as an opener `┌`, and paint
/// the prose after it as code.
pub fn reply_fragment(text: &str, from: usize, width: usize) -> Vec<Line<'static>> {
    // `#870`: `tail_chunk` cuts on `\n`, so every line-aligned piece ends with one, and `wrap`
    // reads the trailing newline as an extra empty paragraph — a blank line printed into
    // scrollback at every chunk seam, double-spacing multi-line answers as they streamed.
    let rest = reply_rest(text, from);
    let body = rest.trim_matches('\n');
    // Nothing to say is nothing to print: `wrap("")` is one empty line, which would put an indented
    // blank under the chunk that does not correspond to anything in the answer.
    if body.trim().is_empty() {
        return Vec::new();
    }
    // The offsets the parser is asked for are the piece's, not the slice's: `start` is the first
    // character after the blank lines the cut left, `end` the last one before the ones it made.
    let start = from + rest.chars().count() - rest.trim_start_matches('\n').chars().count();
    let end = start + body.chars().count();
    let (indent, budget) = margin(width);
    reply_lines(text, start, end, budget, indent)
}

/// One line of a tool body drawn in its own tokens (`#2981`).
///
/// The tokenizer is `eclipse_core::md`'s and the colours are `span_style`'s — the same two
/// functions a reply goes through, so a shell command and a fenced block cannot come out in two
/// different palettes on one screen. `gutter` is the frame's own indent and bar, drawn outside the
/// tokens so it never gets coloured with them.
fn body_line(indent: &str, line: &str, lang: md::Lang) -> Vec<Span<'static>> {
    let mut spans = vec![
        Span::styled(format!("{indent}  "), Style::default().fg(FAINT)),
        Span::styled("│ ", Style::default().fg(FAINT)),
    ];
    for span in md::code_spans(lang, line) {
        spans.push(Span::styled(span.text, span_style(span.kind, span.style)));
    }
    spans
}

/// The style one span of a reply is drawn in (`#901`).
///
/// The interface draws on whatever background the reader chose, so these are the colours `palette`
/// publishes for both surfaces and no others: a token cannot be violet in the page and amber here.
fn span_style(kind: md::Kind, emphasis: md::Style) -> Style {
    let base = match kind {
        md::Kind::Plain => Style::default(),
        md::Kind::Code => Style::default().fg(WARN),
        md::Kind::Link => Style::default().fg(USER).add_modifier(Modifier::UNDERLINED),
        md::Kind::Url => Style::default().fg(DIM),
        md::Kind::Image => Style::default().fg(FAINT),
        md::Kind::Bullet => Style::default().fg(USER),
        md::Kind::Bar => Style::default().fg(DIM),
        md::Kind::Keyword => Style::default().fg(rgb(eclipse_core::palette::CODE_KEYWORD)),
        md::Kind::Str => Style::default().fg(rgb(eclipse_core::palette::CODE_STRING)),
        md::Kind::Comment => Style::default().fg(rgb(eclipse_core::palette::CODE_COMMENT)),
        md::Kind::Number => Style::default().fg(rgb(eclipse_core::palette::CODE_NUMBER)),
        md::Kind::Func => Style::default().fg(rgb(eclipse_core::palette::CODE_FUNC)),
        md::Kind::Type => Style::default().fg(rgb(eclipse_core::palette::CODE_TYPE)),
    };
    // `#2719`, `#2721`: emphasis is a flag and not a kind, so a bold word inside a link's label
    // is drawn bold *and* underlined instead of one replacing the other.
    let mut out = base;
    if emphasis.strong {
        out = out.add_modifier(Modifier::BOLD);
    }
    if emphasis.em {
        out = out.add_modifier(Modifier::ITALIC);
    }
    out
}

/// One line's spans, wrapped into rows of `width`, each row a list of styled runs.
///
/// The wrap is [`wrap_spans`]' own — the walk the scrollback hand-over measures rows with — so the
/// rows drawn and the rows counted cannot disagree by a word (`#837`). Kinds are carried per
/// character and sliced back out of the rows: `wrap` joins words with the spaces the source had, so
/// a row's text is a contiguous slice of the line it came from.
fn styled_rows(spans: &[md::Span], width: usize) -> Vec<Vec<(String, Style)>> {
    if spans.is_empty() {
        return vec![Vec::new()];
    }
    let plain: String = spans.iter().map(|s| s.text.as_str()).collect();
    let chars: Vec<char> = plain.chars().collect();
    // `#2721`: what each character is *and* how it is emphasised — a bold link label is one run of
    // bold underlink, not two runs of different kinds.
    let mut looks: Vec<(md::Kind, md::Style)> = Vec::with_capacity(chars.len());
    for span in spans {
        looks.extend(std::iter::repeat_n(
            (span.kind, span.style),
            span.text.chars().count(),
        ));
    }
    let (rows, starts) = wrap_spans(&plain, width);
    rows.iter()
        .enumerate()
        .map(|(i, row)| {
            let start = starts.get(i).copied().unwrap_or(0);
            let len = row.chars().count();
            let mut out: Vec<(String, Style)> = Vec::new();
            let mut k = 0;
            while k < len {
                let look = looks
                    .get(start + k)
                    .copied()
                    .unwrap_or((md::Kind::Plain, md::Style::default()));
                let mut j = k + 1;
                while j < len
                    && looks
                        .get(start + j)
                        .copied()
                        .unwrap_or((md::Kind::Plain, md::Style::default()))
                        == look
                {
                    j += 1;
                }
                let text: String = if start + j <= chars.len() {
                    chars[start + k..start + j].iter().collect()
                } else {
                    // A row the line cannot be sliced by (only reachable if a caller wraps at a
                    // width the line was not padded for): draw what the row says, unstyled,
                    // rather than lose it.
                    row.chars().skip(k).take(j - k).collect()
                };
                out.push((text, span_style(look.0, look.1)));
                k = j;
            }
            out
        })
        .collect()
}

/// The rows of a reply between two character offsets, parsed from the top of the reply.
///
/// The parse starts at `0` even when only the tail is drawn: a chunk that begins inside a fence has
/// no other way to know it is code. Only the *reporting* is sliced, and the parser is linear, so
/// the price is a few hundred microseconds on a long answer.
fn reply_lines(
    text: &str,
    from: usize,
    to: usize,
    width: usize,
    indent: &str,
) -> Vec<Line<'static>> {
    let width = width.max(1);
    let mut out = Vec::new();
    let parsed = md::parse_range(text, from, to);
    let mut at = 0usize;
    while at < parsed.len() {
        // `#2746`: a table's rows are measured together, because a column's width belongs to the
        // table and not to the row: one row cannot align itself.
        if let md::LineKind::Table { align, .. } = &parsed[at].kind {
            let mut end = at;
            while end < parsed.len() && matches!(parsed[end].kind, md::LineKind::Table { .. }) {
                end += 1;
            }
            let slice = &parsed[at..end];
            let rows: Vec<&md::Line> = slice.iter().collect();
            let widths = crate::markdown::table_widths(&rows, width);
            let aligns = align.clone();
            for line in slice {
                let head = matches!(line.kind, md::LineKind::Table { head: true, .. });
                let spans = match &widths {
                    Some(w) => crate::markdown::table_row_spans(line, &aligns, w),
                    None => line.spans.clone(),
                };
                let base = if head {
                    Style::default().add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                out.extend(draw_styled(&spans, base, None, width, indent));
            }
            at = end;
            continue;
        }
        let line = &parsed[at];
        at += 1;
        // `gutter` is the frame's left edge for a code line. It is drawn on *every* row of a
        // wrapped line, so it sits outside the wrap — like the indent — rather than as the first
        // word of the code. `#918`: baked into the wrapped content, it stayed on the first row and
        // the overflow wrapped onto a second with no bar, so the leftover (a lone `)` from
        // `print(probe(ep))` at a narrow width) read as a stray fragment instead of code.
        let (base, spans, gutter) = match &line.kind {
            // The frame is the terminal's own: a left edge and a label, never a rule to the
            // margin, because the width a line was drawn at is the width it keeps.
            md::LineKind::Fence { info, .. } => (
                Style::default().fg(DIM),
                vec![md::Span {
                    text: if info.is_empty() {
                        "┌".to_string()
                    } else {
                        format!("┌ {info}")
                    },
                    kind: md::Kind::Bar,
                    style: md::Style::default(),
                    url: None,
                }],
                None,
            ),
            md::LineKind::FenceEnd => (
                Style::default().fg(DIM),
                vec![md::Span {
                    text: "└".to_string(),
                    kind: md::Kind::Bar,
                    style: md::Style::default(),
                    url: None,
                }],
                None,
            ),
            md::LineKind::Code => {
                if line.spans.is_empty() {
                    (Style::default(), Vec::new(), None)
                } else {
                    (Style::default(), line.spans.clone(), Some("│ "))
                }
            }
            md::LineKind::Heading(level) => {
                let base = match level {
                    1 => Style::default()
                        .fg(ACCENT)
                        .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
                    2 => Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
                    _ => Style::default().add_modifier(Modifier::BOLD),
                };
                (base, line.spans.clone(), None)
            }
            // `#2718`: a table's head row is bold, and its cells are drawn the way any other
            // line's spans are. A terminal cannot column-align without the width the parse does
            // not hand it, so the alignment stays data — the ` │ ` separators carry the frame.
            md::LineKind::Table { head, .. } => (
                if *head {
                    Style::default().add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                },
                line.spans.clone(),
                None,
            ),
            // `#2720`: a list item's depth is a `Bar` span of indent, which `span_style` already
            // draws dim — the row is a body line with its tree drawn in.
            md::LineKind::ListItem { .. } | md::LineKind::Body => {
                (Style::default(), line.spans.clone(), None)
            }
        };
        // A code line gives up two cells to the bar, so it wraps that much narrower — but only when
        // the bar itself fits; `draw_styled` applies that rule.
        out.extend(draw_styled(&spans, base, gutter, width, indent));
    }
    out
}

/// One line's spans wrapped to `width` and drawn under `base`, with an optional frame `bar` on every
/// row of the wrap (`#2746`).
///
/// Shared by the body of the walk and by a table's rows: the wrap and the frame are the same rule
/// for both, and a table row that wrapped differently from a paragraph would leave a column edge at
/// a different x on the row that wrapped.
fn draw_styled(
    spans: &[md::Span],
    base: Style,
    bar: Option<&str>,
    width: usize,
    indent: &str,
) -> Vec<Line<'static>> {
    let bar = bar.filter(|_| width > 2);
    let budget = if bar.is_some() {
        width.saturating_sub(2).max(1)
    } else {
        width
    };
    let mut out = Vec::new();
    for row in styled_rows(spans, budget) {
        let mut parts = Vec::with_capacity(row.len() + 2);
        parts.push(Span::styled(indent.to_string(), Style::default()));
        if let Some(bar) = bar {
            parts.push(Span::styled(bar.to_string(), Style::default().fg(DIM)));
        }
        for (text, style) in row {
            parts.push(Span::styled(text, base.patch(style)));
        }
        out.push(Line::from(parts));
    }
    out
}

/// The table a character offset lands strictly inside, as the offsets of its first row and of the
/// line just past its last one (`#2905`).
///
/// A table is a run of pipe rows whose column count is the delimiter row's, under a row the
/// delimiter settled — the same reading `md::Parser` makes. It is walked here rather than asked of
/// the parse because the printer needs the *offsets* and `parse_range` answers lines. A pipe row
/// inside a fence is code, so the fence is followed with the parser's own rule, not restated.
fn table_around(text: &str, at: usize) -> Option<(usize, usize)> {
    let mut fence = md::Parser::default();
    let mut lines: Vec<(usize, &str)> = Vec::new();
    let mut off = 0usize;
    for line in text.split('\n') {
        lines.push((off, line));
        off += line.chars().count() + 1;
    }
    let total = text.chars().count();
    let mut i = 0usize;
    while i < lines.len() {
        fence.line(lines[i].1);
        if fence.in_fence() {
            i += 1;
            continue;
        }
        let Some(cells) = md::table_cells(lines[i].1) else {
            i += 1;
            continue;
        };
        let cols = cells.len();
        // A pipe row is a table's head only when the delimiter row under it says so.
        if lines
            .get(i + 1)
            .and_then(|(_, d)| md::table_aligns(d, cols))
            .is_none()
        {
            i += 1;
            continue;
        }
        // The block: the head, its delimiter, and every pipe row of the same column count.
        let mut end = i + 2;
        while end < lines.len() && md::table_cells(lines[end].1).is_some_and(|c| c.len() == cols) {
            end += 1;
        }
        let start = lines[i].0;
        let stop = lines.get(end).map_or(total, |(o, _)| *o).min(total);
        if at > start && at < stop {
            return Some((start, stop));
        }
        i = end;
    }
    None
}

/// The next slice of a still-growing answer for the scrollback, and the character count it brings
/// the hand-over to (`#837`).
///
/// `None` when the answer still fits the window. Otherwise the slice is the front of what is left,
/// cut at whitespace so neither side of the cut holds half a word, and wrapped at the width in force
/// now: a chunk that is already printed keeps its own wrapping, which is what every program that
/// writes while it runs does with a terminal.
pub fn tail_chunk(
    app: &App,
    text: &str,
    from: usize,
    width: usize,
    keep: usize,
) -> Option<(usize, Vec<Line<'static>>)> {
    let chars: Vec<char> = text.chars().skip(from).collect();
    let rest: String = chars.iter().collect();
    let (_, starts) = wrap_spans(&rest, width.saturating_sub(2));
    // The name is a row of the window until it scrolls away, so it is spent from the budget: a
    // chunk that ignored it left the answer one line too tall on the frame it was printed.
    let head = !app.tail_header;
    // `#2909`: a streaming reply is not only its text rows. While the block is unfinished
    // `build_lines_from` draws two more under the text — the `▌` cursor line and the blank line
    // that closes the block — and both come out of the same window. A `room` that counted only
    // text left the block one or two rows taller than the pane, and `transcript()` keeps its
    // window by dropping the *top* rows, so a line fell out of the middle of what was on screen:
    // `LINE02` between `LINE01` and `LINE04`, until the next hand-over moved the seam past it.
    // The cursor is there for exactly as long as the block is unfinished, which is the only case
    // `tail_chunk` is called in.
    const STREAM_CHROME: usize = 2;
    let room = keep
        .saturating_sub(usize::from(head))
        .saturating_sub(STREAM_CHROME)
        .max(1);
    if starts.len() <= room {
        return None;
    }
    // Everything before the line that will start the window is handed over, and the cut is exactly
    // where that line begins — a cut at the nearest separator was short of the line and left the
    // window overflowing, or past it and printed the answer's tail before its middle.
    let want = starts.len() - room;
    let cut = starts
        .get(want)
        .copied()
        .unwrap_or(chars.len())
        .min(chars.len());
    if cut == 0 {
        return None;
    }
    // `#2905`: a table's column widths belong to the whole table (`#2746`), so a cut inside one
    // pads the head row against itself and the body rows against themselves — the ` │ ` lands at
    // one x above the seam and another below it, which is the ragged table the report measured
    // (`7/14` over `13/20`). The cut steps past the table it would have split, handing the whole
    // of it over at once. A table still open at the end of the reply has nothing to step to: the
    // cut stays where it is for this frame and moves past the table as soon as a row after it
    // arrives.
    let cut = match table_around(text, from + cut) {
        Some((_, end)) if end - from < chars.len() => end - from,
        _ => cut,
    };
    if cut == 0 {
        return None;
    }
    let mut out = if head {
        reply_head(app, width)
    } else {
        Vec::new()
    };
    let (indent, budget) = margin(width);
    out.extend(reply_lines(text, from, from + cut, budget, indent));
    Some((from + cut, out))
}

/// How many rows of the live region the transcript may use (`#837`): the viewport less the rule, the
/// composer and the read-out, and less the badge and the plan panel when they are drawn.
/// `#870`: the live window is `LIVE_HEIGHT` rows only when the terminal has them. On a shorter
/// terminal the viewport is clipped, and the arithmetic that assumed 13 rows kept rows that were
/// never going to be drawn.
pub fn live_keep(app: &App, width: usize, live_rows: usize) -> usize {
    live_rows
        .saturating_sub(3)
        .saturating_sub(usize::from(app.update.is_some()))
        .saturating_sub(panel_lines(app, width, panel_budget(live_rows as u16)).len())
        .max(1)
}

/// The last reasoning block that is already in the scrollback, folded, and has text — the one `^T`
/// can no longer open in place.
///
/// Reasoning is folded by default, so this is the normal case after a turn ends: the block was
/// printed as one summary row, and the rest of it is behind a boundary that only moves forward.
/// `^T` prints it again below rather than pretending it can reach back.
pub fn last_folded_printed_reasoning(app: &App) -> Option<usize> {
    let upto = app.fold.len().min(app.blocks.len()).min(app.printed);
    (0..upto).rev().find(|&i| {
        app.fold.get(i).copied().flatten() == Some(false)
            && matches!(&app.blocks[i], Block::Reasoning { text, .. }
                if text.lines().any(|l| !l.trim().is_empty()))
    })
}

/// That block's reasoning again, as new lines: a copy under a rule, never an edit of what is
/// above it. What `^T` does for history now that the scrollback cannot be rewritten.
pub fn reasoning_echo(app: &App, index: usize, width: usize) -> Vec<Line<'static>> {
    let indent = "  ";
    let text = match app.blocks.get(index) {
        Some(Block::Reasoning { text, .. }) => text,
        _ => return Vec::new(),
    };
    let wrapped = wrap(text, width.saturating_sub(4));
    let mut out = vec![
        Line::from(""),
        rule_line(width),
        Line::from(Span::styled(
            format!(
                "{indent}💭 reasoning, printed again · {} line(s)",
                wrapped.len()
            ),
            Style::default().fg(FAINT),
        )),
    ];
    for (i, l) in wrapped.iter().enumerate() {
        let head = if i == 0 { "💭 " } else { "   " };
        out.push(Line::from(vec![
            Span::styled(format!("{indent}{head}"), Style::default().fg(FAINT)),
            Span::styled(l.clone(), Style::default().fg(DIM)),
        ]));
    }
    out.push(rule_line(width));
    out.push(Line::from(""));
    out
}

/// How many blocks are finished, and so may be printed.
///
/// The last block stays back while it is still being written: a line that is still growing
/// would be printed once and then disagree with the next frame. Everything before it is final.
///
/// It is the **first** unfinished block that is the boundary, not the last one (#608): a turn
/// emits every `ToolCall` of a batch before running any of them, so a batch of three left the
/// first two running while a third sat behind them — and those two were printed into the
/// append-only scrollback as permanent amber `⏺`, with their results updating a block the
/// printer had already passed.
///
/// This is a block count, not a line count, and that is the point: a terminal's scrollback is
/// append-only, but the *height* of what is already in it is not stable across a `^T` or a
/// resize. A watermark in lines would then point into a transcript that has been rearranged
/// around it — printing again what was already printed, and later skipping lines nobody saw.
/// A block boundary survives both, because the blocks themselves are never reordered.
pub fn finished_blocks(app: &App) -> usize {
    app.blocks
        .iter()
        .position(|b| {
            matches!(
                b,
                Block::Reply { done: false, .. }
                    | Block::Reasoning { done: false, .. }
                    | Block::Tool {
                        state: ToolState::Running,
                        ..
                    }
            )
        })
        .unwrap_or(app.blocks.len())
}

/// How many lines the first `blocks` blocks take at this width — where a block boundary falls
/// in the current rendering. Used both as the print boundary and as the window's first line, so
/// the two cannot disagree about where history ends.
#[cfg(test)]
pub fn line_offset_of(app: &App, blocks: usize, width: usize, height: usize) -> usize {
    let upto = blocks.min(app.blocks.len());
    build_lines_from(&app.blocks[..upto], 0, app, width, height).len()
}

/// How many of the transcript's lines are finished, and so may be printed.
///
/// The printer asks [`line_offset_of`] for its two boundaries and never for this; the tests ask
/// for this, because "how tall is the printed part" is the invariant they are about.
#[cfg(test)]
pub fn stable_line_count(app: &App, width: usize, height: usize) -> usize {
    line_offset_of(app, finished_blocks(app), width, height)
}

/// How many calls each tool row stands for (`#1179`).
///
/// The lane collapses `shell ls` twice in a row into one row with `×2`, and it can, because a chat
/// message is editable. A terminal only appends, so the count has to be decided before the row is
/// printed — and once a row *is* printed it cannot be rewritten. Hence the one rule here: a repeat
/// is collapsed only while its first member is still on screen (`i >= app.printed`). If the leader
/// is already in the scrollback, the second call is drawn as its own row: skipping it would drop a
/// call that nobody would ever see, which is worse than a duplicate.
///
/// `1` is a solo call, a count is a row that leads its run, and `0` is a member drawn by its leader.
fn repeated_calls(app: &App) -> Vec<usize> {
    let mut counts = vec![1usize; app.blocks.len()];
    let mut i = 0;
    while i < app.blocks.len() {
        // `#2212`: the row's whole face is the key, not just `(name, args, state)`. A refusal and a
        // real failure are both `Failed` and differ only in whether the result *is* a refusal, so
        // folding on the state alone drew a broken call as `⊘ … ×2` — a failure hidden behind a
        // user's no. The verdict and the rows below the call are the rest of what a row says, so a
        // difference in either makes it a different row too.
        //
        // `#2834`: that answer is `approvals::is_declined`, the one predicate the lane and the
        // dashboard read — not `output.contains("declined")`, which called any failed call whose
        // output happened to carry the word a refusal: `echo "PR declined" && false` drew the amber
        // `⊘` instead of the red `✗`, and folded into the refusal above it.
        let (name, args, state, refused, verdict, diff) = match &app.blocks[i] {
            Block::Tool {
                name,
                args,
                state,
                output,
                diff,
                ..
            } => (
                name,
                args,
                *state,
                eclipse_core::approvals::is_declined(output),
                eclipse_core::present::verdict(name, output, *state == ToolState::Failed),
                diff,
            ),
            _ => {
                i += 1;
                continue;
            }
        };
        // A call still running is nobody's repeat: its row is the one that says what is happening.
        if state == ToolState::Running {
            i += 1;
            continue;
        }
        // `#1207`: a repeat is the same call *and* the same outcome. An identical call that failed
        // right after one that succeeded was absorbed into the leader and drawn `✓ … ×2`, so the
        // failure left the transcript — the one thing a terminal must never do.
        let mut end = i + 1;
        loop {
            match app.blocks.get(end) {
                Some(Block::Tool {
                    name: next_name,
                    args: next_args,
                    state: next_state,
                    output: next_output,
                    diff: next_diff,
                    ..
                }) if next_name == name
                    && next_args == args
                    && *next_state == state
                    && eclipse_core::approvals::is_declined(next_output) == refused
                    && eclipse_core::present::verdict(
                        next_name,
                        next_output,
                        *next_state == ToolState::Failed,
                    ) == verdict
                    && next_diff == diff =>
                {
                    end += 1;
                }
                _ => break,
            }
        }
        if end - i > 1 && i >= app.printed {
            counts[i] = end - i;
            for count in counts.iter_mut().take(end).skip(i + 1) {
                *count = 0;
            }
        }
        // `#1208`: a run whose leader is already in the scrollback cannot be collapsed around that
        // leader — but its members still on screen can collapse among themselves. Stepping one
        // block at a time through the printed part lets the first on-screen member lead, instead of
        // `i = end` skipping the whole run and drawing the pair as two rows.
        i = if i >= app.printed { end } else { i + 1 };
    }
    counts
}

/// A rule across the transcript. A turn is easier to find with the eye when it is framed than when
/// it is only a line of differently coloured text: the frame says "this is one exchange" without a
/// word of explanation.
fn rule_line(width: usize) -> Line<'static> {
    Line::from(Span::styled(
        "─".repeat(width.max(1)),
        Style::default().fg(FAINT),
    ))
}

/// Every block, wrapped to `width`, as styled lines ready to be windowed.
/// Whether drawing this block leaves a rule at the bottom of what it printed.
///
/// Only a question and a finished answer close with one. It is asked instead of laid out, because
/// the whole point of `build_lines_from` is that the blocks above the window are never laid out at
/// all (`#758`).
fn ends_on_rule(block: &Block) -> bool {
    match block {
        Block::User(_) => true,
        Block::Reply { text, done } => *done && !text.trim().is_empty(),
        _ => false,
    }
}

/// Lay out the transcript from block `start` on, keeping the block indices the rest of the view
/// looks up (`app.fold`, `app.display_for`) pointing at the real blocks.
///
/// A frame draws only the tail: everything before `printed` is already in the terminal's
/// scrollback, and laying it out again to count it made every frame cost O(history) — twice, once
/// for the transcript and once for the offset (`#758`).
fn build_lines_from(
    blocks: &[Block],
    start: usize,
    app: &App,
    width: usize,
    height: usize,
) -> Vec<Line<'static>> {
    let start = start.min(blocks.len());
    let mut out: Vec<Line<'static>> = Vec::new();
    let (indent, budget) = margin(width);
    // True when the block just drawn already ended on a rule: two rules in a row is a seam that
    // reads as a mistake, and it is the one thing that gives a framed transcript away as assembled.
    // At a seam the block before the window supplies it, from its own shape rather than its lines.
    let mut on_rule = start > 0 && ends_on_rule(&blocks[start - 1]);
    // `#1179`: how many calls each tool row stands for. A repeated call is a count on one row, not
    // a second row — the same collapse the chat lane draws — and it is worked out here because a
    // terminal can only append: see `repeated_calls`.
    let repeats = repeated_calls(app);
    for (out_block_index, block) in blocks.iter().enumerate().skip(start) {
        match block {
            Block::Welcome(welcome) => {
                out.extend(welcome_fitted(
                    welcome,
                    app.session.as_deref(),
                    width,
                    height,
                ));
                on_rule = false;
            }
            Block::User(text) => {
                out.push(rule_line(width));
                let wrapped = wrap(text, width.saturating_sub(2));
                for (i, l) in wrapped.iter().enumerate() {
                    if i == 0 {
                        out.push(Line::from(vec![
                            Span::styled("❯ ", Style::default().fg(ACCENT)),
                            Span::styled(l.clone(), Style::default().fg(USER)),
                        ]));
                    } else {
                        out.push(Line::from(vec![
                            Span::styled(indent.to_string(), Style::default()),
                            Span::styled(l.clone(), Style::default().fg(USER)),
                        ]));
                    }
                }
                out.push(rule_line(width));
                out.push(Line::from(""));
                on_rule = true;
            }
            Block::Reply { text, done } => {
                // A message with no text is a turn that only called tools. Its calls are printed
                // above; an empty card with a name on it would say nothing and frame nothing.
                if text.trim().is_empty() && *done {
                    continue;
                }
                // `#837`: a still-growing answer may already have been handed to the scrollback as
                // it streamed, and the rule and the name went with its first chunk. What is left on
                // screen is the text after the hand-over — drawing the head again would put two
                // copies of it on the screen, one above the window and one in it.
                let handed_over = !*done && out_block_index == app.printed && app.tail_header;
                if !handed_over {
                    // The answer gets a rule and a name, the way the question got a frame: the two
                    // are different voices in one column, and the eye should not have to work that
                    // out from colour alone. After a question or a tool call the rule is there.
                    if !on_rule {
                        out.push(rule_line(width));
                    }
                    out.push(Line::from(vec![
                        Span::styled("◐ ", Style::default().fg(ACCENT)),
                        Span::styled("eclipse", Style::default().fg(ACCENT)),
                    ]));
                }
                // `#901`: a reply is markdown, parsed once in core and painted here. The
                // hand-over offset is a character count into the same text, so a chunk that begins
                // inside a fence is still drawn as code.
                let from = if handed_over { app.tail_chars } else { 0 };
                out.extend(reply_lines(
                    text,
                    from,
                    text.chars().count(),
                    budget,
                    indent,
                ));
                if !done {
                    out.push(Line::from(Span::styled(
                        format!("{indent}▌"),
                        Style::default().fg(ACCENT),
                    )));
                }
                if *done {
                    out.push(rule_line(width));
                }
                out.push(Line::from(""));
                on_rule = *done;
            }
            Block::Reasoning { text, done } => {
                // `/reasoning hide`: no block at all. Nothing is lost — the text is in the session —
                // and a hidden block contributes no lines, so the printer's count stays honest.
                let display = app.display_for(out_block_index);
                if display.hidden() {
                    continue;
                }
                // `#3052`: the text starts at column 5 — two cells of margin and the three-cell
                // glyph — so a row of `width - 4` cells ran one past the pane on its first row and
                // the continuation rows were one cell short of the column above them.
                let wrapped = wrap(text, width.saturating_sub(5));
                // The fold state this block renders at: its own, once it has been printed, so a
                // line already in the scrollback cannot change height under it. `^T` still opens
                // the tail — everything not yet printed — which is the only part it can.
                let open = app.fold_for(out_block_index) || display.unfolded();
                // `#2569`: `folded` is one row — the summary and a count — here as on the page, so
                // a reader who set `[cli] reasoning_display = "folded"` sees what the word says.
                // `^T` opens the block in place while it is still on screen, and `/reasoning full`
                // keeps it open. `/reasoning clamp <n>` asks for a preview and keeps the old shape:
                // at most `n` characters of wrapped text and one ellipsis where it was cut.
                let cut = display.clamp().map(|chars| clamp_chars(&wrapped, chars));
                let shown: &[String] = if open {
                    &wrapped
                } else {
                    match &cut {
                        Some(cut) => &wrapped[..wrapped.len().min(cut.0)],
                        None => &[],
                    }
                };
                // A block that is still on screen can be opened in place. One already handed to
                // the scrollback cannot — a terminal only appends — so the promise has to change
                // with it, or the tail is describing something that will not happen. `^T` prints
                // that text again below instead.
                let hint = if app.fold.get(out_block_index).copied().flatten() == Some(false) {
                    "^T prints it below"
                } else {
                    "^T shows it all"
                };
                if shown.is_empty() {
                    // Folded, and no preview asked for: the glyph, the summary and how to open it
                    // on one row, and nothing under it — and nothing at all for a block with no
                    // text, which is what a model that thought and said nothing leaves behind.
                    if text.trim().is_empty() {
                        out.push(Line::from(""));
                        continue;
                    }
                    // `#3101`: the count is core's, in characters, and says `thinking` while the
                    // block is still growing — the same sentence the page and the phone draw. It
                    // used to be `wrapped.len()`, so the same thought was `12 line(s)` here, `1
                    // line` on the page and `4210 chars` on the phone, and the terminal's number
                    // moved whenever the window was resized.
                    let mut tail = eclipse_core::present::reasoning_summary(text, !*done);
                    if !open {
                        tail.push_str(" · ");
                        tail.push_str(hint);
                    }
                    let colour = if *done { FAINT } else { ACCENT };
                    out.push(Line::from(vec![
                        Span::styled(format!("{indent}💭 "), Style::default().fg(FAINT)),
                        Span::styled(tail, Style::default().fg(colour)),
                    ]));
                    out.push(Line::from(""));
                    continue;
                }
                for (i, l) in shown.iter().enumerate() {
                    // `#3052`: the first row opens with the three-cell `💭 ` prefix and every row
                    // under it was indented two cells, so a wrapped thought stepped one cell left of
                    // the one above it — and with the prefix counted, the row was one cell past the
                    // pane as well. The echo (`reasoning_echo`) has always used three; this is the
                    // same `if` the echo uses, and the wrap gives up that fifth cell.
                    let head = if i == 0 { "💭 " } else { "   " };
                    // One ellipsis where a character clamp cut the preview, so the truncation is
                    // visible in the text rather than only in the count below it.
                    let body = match &cut {
                        Some((_, true)) if !open && i + 1 == shown.len() => format!("{l}…"),
                        _ => l.clone(),
                    };
                    out.push(Line::from(vec![
                        Span::styled(format!("{indent}{head}"), Style::default().fg(FAINT)),
                        Span::styled(body, Style::default().fg(DIM)),
                    ]));
                }
                let hidden = wrapped.len().saturating_sub(shown.len());
                if hidden > 0 || !done || !shown.is_empty() {
                    let mut tail = String::new();
                    if hidden > 0 {
                        tail.push_str(&format!("+{hidden} line(s)"));
                    }
                    if !*done {
                        if !tail.is_empty() {
                            tail.push_str(" · ");
                        }
                        tail.push_str("thinking");
                    }
                    if !open && (hidden > 0 || !*done) {
                        if !tail.is_empty() {
                            tail.push_str(" · ");
                        }
                        tail.push_str(hint);
                    }
                    if !tail.is_empty() {
                        let colour = if *done { FAINT } else { ACCENT };
                        out.push(Line::from(vec![
                            Span::styled(format!("{indent}  "), Style::default()),
                            Span::styled(tail, Style::default().fg(colour)),
                        ]));
                    }
                }
                out.push(Line::from(""));
            }
            Block::Tool {
                name,
                args,
                state,
                output,
                diff,
                ..
            } => {
                // One line per call. What a call printed belongs in the log, not in the
                // conversation: three lines of exit code and stdout per call buries the answer the
                // reader is actually waiting for. The glyph says how it went without a word.
                //
                // `#1179`: the words are `present`'s, so one call reads one way in a chat, on the
                // dashboard and here. The view holds no tool registry, so an unfamiliar tool is
                // named rather than described — `present`'s own fallback for exactly that case.
                // `#2919`: a row that stays in the transcript is a call that has *finished*, so it
                // reads in the past tense — `✓ 💻 Ran · rm -f … · exit 0`, not `Running · … · exit
                // 0`, which said a settled call was still in flight. A call still going keeps the
                // present-tense phrase: it really is running.
                let phrase = {
                    let call = eclipse_core::present::call(name, args, None);
                    if *state == ToolState::Running {
                        call
                    } else {
                        call.settled()
                    }
                };
                // `#1626`: `[cli] tool_display = "hidden"` draws no call row at all. Nothing is
                // lost — every call is in the session store, and `eclipse sessions show` prints
                // it — and this is the only place a call row is made, so one `continue` covers
                // the whole transcript.
                if app.tool_display == eclipse_core::config::ToolDisplay::Hidden {
                    continue;
                }
                // A repeat is drawn by its leader (`repeated_calls`): a row that stands for one of
                // several identical calls has nothing of its own to say.
                let repeat = repeats.get(out_block_index).copied().unwrap_or(1);
                if repeat == 0 {
                    continue;
                }
                // A refusal is not a failure — nothing broke, someone said no — so it gets its own
                // mark rather than the cross. `#2834`: the refusal is `approvals::is_declined`, the
                // sentence the gate itself writes, not the word `declined` anywhere in the output.
                let refused =
                    *state == ToolState::Failed && eclipse_core::approvals::is_declined(output);
                let (glyph, colour) = match state {
                    ToolState::Running => ("⏺", WARN),
                    ToolState::Ok => ("✓", OK),
                    // `#3087`: `■` (U+25A0), warn — Hermes' own value for a cancelled child
                    // (`ui-tui/src/lib/subagentGlyph.ts`), taken rather than invented. Its `⊘`
                    // belongs to `rejected`, which is the slot our refusal already holds, so `■`
                    // is the one that transfers without a collision. Never falls through to
                    // `Failed`: a cancelled call is not a break.
                    ToolState::Cancelled => ("■", WARN),
                    ToolState::Failed if refused => ("⊘", WARN),
                    ToolState::Failed => ("✗", BAD),
                };
                // The face comes with the phrase (`present::call`), from the one map the lane and
                // the dashboard draw (`#1124`), so `💻` means the same thing wherever a person meets
                // the call. The tick is the signal, so the line stays quiet unless it failed.
                let body = if *state == ToolState::Failed {
                    colour
                } else {
                    DIM
                };
                let room = width.saturating_sub(indent.len() + 2);
                let mut head = phrase.plain();
                if repeat > 1 {
                    head.push_str(&format!(" · ×{repeat}"));
                }
                // `#1179`: what it did, as a count rather than the first line of its output —
                // `exit 0 · 14 lines`, `12 matches in 3 files`. The glyph already says whether it
                // went well, so the verdict is the quiet half of the line and it arrives with the
                // result, never while the call is still running.
                let verdict = if *state != ToolState::Running {
                    eclipse_core::present::verdict(name, output, *state == ToolState::Failed)
                } else {
                    String::new()
                };
                // `#2569`: folded is the row alone — the same word the page's `tool_display` uses.
                // A call whose argument is a block (a command, a program's code) keeps one clipped
                // line of it on the row so the row still says what ran; `full` and `^T` draw the
                // block under the row, whole. A block already printed keeps the shape it was
                // printed at, which is what `fold_for`'s frozen slot is for.
                let open = app.tool_display == eclipse_core::config::ToolDisplay::Full
                    || app.fold_for(out_block_index);
                // `#2922`: at eighty columns denying a long shell call dropped the command from the
                // row completely — `⊘ 💻 Ran · the user declined to run \`shell\`: declined in the
                // panel` — so the one thing the row exists to say (which command was refused) went
                // missing exactly where the refusal message was longest. The command keeps a floor
                // of its own cells, and it is the *verdict* that is clipped to pay for them: a
                // clipped reason still reads as a reason, and a row with no command on it says
                // nothing at all about what was declined.
                const COMMAND_FLOOR: usize = 12;
                // `#3038`: every budget below was measured in `chars()` while the row itself is
                // cut in cells — and the tool's own icon is two of them (`💻`, `📄`), so the
                // command and verdict were charged a cell less than they cost and the row ran
                // past `room`.
                let cells = |t: &str| UnicodeWidthStr::width(t);
                // `#3038`: the diff badge (`· +12 −3`) is appended after the head is cut, so the
                // head's budget has to be what is left once the badge has taken its cells.
                let badge = if diff.is_empty() {
                    0
                } else {
                    let (added, removed) = eclipse_core::diff::change(diff);
                    cells(&format!(" · +{added} ")) + cells(&format!("\u{2212}{removed}"))
                };
                let room = room.saturating_sub(badge);
                let mut verdict = verdict;
                if !open {
                    if let Some(block) = &phrase.block {
                        let one: String = block.split_whitespace().collect::<Vec<_>>().join(" ");
                        let full_room = room.saturating_sub(cells(&head) + cells(&verdict) + 5);
                        let spare = if full_room >= 8 {
                            full_room
                        } else {
                            // The verdict gives way, down to whatever the row can still spend.
                            let left = room.saturating_sub(cells(&head) + COMMAND_FLOOR + 5);
                            let take = left.min(cells(&verdict).saturating_sub(2));
                            verdict = truncate(&verdict, cells(&verdict) - take);
                            room.saturating_sub(cells(&head) + cells(&verdict) + 5)
                        };
                        if spare >= 8 {
                            head.push_str(" · ");
                            head.push_str(&truncate(&crate::ui::sanitize(&one, false), spare));
                        }
                    }
                }
                if !verdict.is_empty() {
                    head.push_str(" · ");
                    head.push_str(&verdict);
                }
                // `#2981` AC-4: the row carries the diff counts in colour — `+N` in OK and `−M`
                // in BAD — so a folded edit says what it did at a glance, the same two numbers
                // the dashboard draws as badges. Built as its own spans, because the rest of the
                // head is one colour and these two are not.
                let mut head_spans: Vec<Span> = Vec::new();
                if !diff.is_empty() {
                    let (added, removed) = eclipse_core::diff::change(diff);
                    head_spans.push(Span::styled(
                        truncate(&crate::ui::sanitize(&head, false), room),
                        Style::default().fg(body),
                    ));
                    head_spans.push(Span::styled(
                        format!(" · +{added} "),
                        Style::default().fg(OK),
                    ));
                    head_spans.push(Span::styled(
                        format!("\u{2212}{removed}"),
                        Style::default().fg(BAD),
                    ));
                } else {
                    head_spans.push(Span::styled(
                        truncate(&crate::ui::sanitize(&head, false), room),
                        Style::default().fg(body),
                    ));
                }
                let mut line_spans = vec![Span::styled(
                    format!("{indent}{glyph} "),
                    Style::default().fg(colour),
                )];
                line_spans.extend(head_spans);
                out.push(Line::from(line_spans));
                // `#1626`: `tool_display = "full"` is the call **plus its arguments**. The ones a
                // call already draws under itself — a command, a written file — are not repeated
                // here: that would be the same content twice, which is the rule the dashboard
                // follows for the same key.
                if open
                    && phrase.block.is_none()
                    && phrase.preview.is_none()
                    && !args.trim().is_empty()
                    && args.trim() != "{}"
                {
                    let room = width.saturating_sub(indent.len() + 6);
                    for piece in wrap(&crate::ui::sanitize(args, false), room) {
                        out.push(Line::from(vec![
                            Span::styled(format!("{indent}  "), Style::default().fg(FAINT)),
                            Span::styled("│ ", Style::default().fg(FAINT)),
                            Span::styled(piece, Style::default().fg(DIM)),
                        ]));
                    }
                }
                // The one argument worth showing as a block — a command — goes under the call,
                // whole. A command clipped to fit a row is a row that lies about what ran (`#1179`
                // makes the same point for the card the dashboard draws).
                if open {
                    if let Some(block) = &phrase.block {
                        // `#2981`: the command's body is drawn in its own tokens — Bash, from the
                        // core table — instead of one flat `DIM` run. `wrap` is skipped: a token
                        // run cannot be wrapped without splitting a span, and the frame indents
                        // the block anyway.
                        for line in block.lines() {
                            out.push(Line::from(body_line(indent, line, md::Lang::Bash)));
                        }
                    }
                    // `#1611`: a write's file, or a program's code, while there is nothing better
                    // to draw. Once the result lands the diff says what changed — which is more
                    // than the new content — so the preview stands only when no rows arrived:
                    // while the call is still running, or when the store could not say what it
                    // replaced.
                    if diff.is_empty() {
                        if let Some(preview) = &phrase.preview {
                            // `#2981`: the preview is a file's own code, so `Lang::from_path` picks
                            // the language from the row's path — the same table the dashboard's
                            // `Lang::from_path` uses. A tool whose phrase carries no path (a
                            // `execute_code` body) keeps the flat colour.
                            let lang = md::Lang::from_path(&phrase.words);
                            for line in preview.lines() {
                                out.push(Line::from(body_line(indent, line, lang)));
                            }
                        }
                    }
                }
                // An edit is the one call that draws more than its row (`#656`): the diff is the
                // deliverable of the turn, and a reader deciding whether to keep it should not
                // have to open the log.
                //
                // `#3053`: the marker column was left out here on the argument that the colour is
                // the signal — which is no signal at all with `NO_COLOR`, on a monochrome theme, or
                // to a reader who cannot tell red from green, and it is gone the moment the line is
                // copied out of the scrollback. `print_diff` in `ui.rs` already carries `+`/`-`
                // whenever colour is off; the pane carries them always, because a diff row has to
                // say which side it is on before it says it in colour.
                if !diff.is_empty() {
                    let (shown, hidden) = eclipse_core::diff::preview(diff, app::DIFF_ROWS);
                    let room = width.saturating_sub(indent.len() + 4);
                    for row in shown {
                        let (mark, colour) = match row.kind {
                            eclipse_core::diff::Kind::Add => ('+', OK),
                            eclipse_core::diff::Kind::Remove => ('-', BAD),
                            eclipse_core::diff::Kind::Context => (' ', DIM),
                            eclipse_core::diff::Kind::Sep => (' ', FAINT),
                        };
                        out.push(Line::from(vec![
                            Span::styled(format!("{indent} {mark}"), Style::default().fg(colour)),
                            Span::styled(
                                truncate(
                                    &crate::ui::sanitize(&row.text, false),
                                    room.saturating_sub(2),
                                ),
                                Style::default().fg(colour),
                            ),
                        ]));
                    }
                    if hidden > 0 {
                        // `#3054`: `⋯` (midline) and `line(s)` here, `…` and a real plural in
                        // every other count in this file. One ellipsis and one plural rule.
                        out.push(Line::from(Span::styled(
                            format!(
                                "{indent}  … {hidden} more {}",
                                if hidden == 1 { "line" } else { "lines" }
                            ),
                            Style::default().fg(FAINT),
                        )));
                    }
                }
                on_rule = false;
            }
            Block::Note { kind, text } => {
                let (glyph, colour) = match kind {
                    NoteKind::Info => ("·", DIM),
                    NoteKind::Warn => ("!", WARN),
                    NoteKind::Error => ("✗", BAD),
                };
                on_rule = false;
                for (i, l) in wrap(text, width.saturating_sub(4)).iter().enumerate() {
                    let head = if i == 0 { glyph } else { " " };
                    out.push(Line::from(vec![
                        Span::styled(format!("{indent}{head} "), Style::default().fg(colour)),
                        Span::styled(l.clone(), Style::default().fg(colour)),
                    ]));
                }
            }
        }
    }
    out
}

/// The wordmark: seven letters, five rows, four columns each, one column between. Every glyph is
/// exactly four wide — a narrower letter shifts everything after it and the word stops reading as
/// a word.
const WORDMARK: [[&str; 5]; 7] = [
    ["█████", "█    ", "████ ", "█    ", "█████"], // E
    ["▄███▄", "█    ", "█    ", "█    ", "▀███▀"], // C
    ["█    ", "█    ", "█    ", "█    ", "█████"], // L
    ["█████", "  █  ", "  █  ", "  █  ", "█████"], // I
    ["████ ", "█   █", "████ ", "█    ", "█    "], // P
    ["▄███▄", "█    ", "▀███▄", "    █", "▀███▀"], // S
    ["█████", "█    ", "████ ", "█    ", "█████"], // E
];

/// Width as drawn: five cells per letter, two between. One cell was not enough — at one the
/// letters touch and `ECLIPSE` reads as a row of blocks.
const WORDMARK_COLS: usize = 7 * 5 + 6 * 2;

/// Render the wordmark into five rows of equal width.
fn wordmark() -> Vec<String> {
    (0..5)
        .map(|row| {
            WORDMARK
                .iter()
                .map(|letter| letter[row])
                .collect::<Vec<_>>()
                .join("  ")
        })
        .collect()
}

/// Where a wordmark row sits in its gradient: the top row is the brightest.
fn wordmark_row_colour(row: usize, rows: usize) -> Color {
    let t = if rows <= 1 {
        0.0
    } else {
        row as f32 / (rows - 1) as f32
    };
    let (Color::Rgb(r0, g0, b0), Color::Rgb(r1, g1, b1)) = (WORDMARK_TOP, WORDMARK_FOOT) else {
        return WORDMARK_TOP;
    };
    let mix = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * t).round() as u8;
    Color::Rgb(mix(r0, r1), mix(g0, g1), mix(b0, b1))
}

/// `session` comes from the app rather than the pane: the pane is drawn once at startup, before
/// a session id exists, and a banner that keeps saying "new" after the first message is a lie.
/// Build a line that is never wider than `width`, whatever the caller passes in. The pane is the
/// only place that draws values the program does not control (an endpoint, a workspace path), so
/// trimming happens here rather than at each call site.
fn fitting(pairs: Vec<(String, Style)>, width: usize) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut used = 0usize;
    for (text, style) in pairs {
        let room = width.saturating_sub(used);
        if room == 0 {
            break;
        }
        let text = truncate(&text, room);
        // `#1412`: the width that was spent is the width that was drawn. `truncate` measures in
        // cells, so a `char` count here under-billed every wide glyph (two cells, one `char`) and
        // over-billed every combining mark (one cell, two `char`s): the line then ran past the
        // pane, or gave up on a span that would have fitted.
        let n = UnicodeWidthStr::width(text.as_str());
        if n == 0 {
            break;
        }
        used += n;
        spans.push(Span::styled(text, style));
        if used >= width {
            break;
        }
    }
    Line::from(spans)
}

#[cfg(test)]
fn welcome_lines(welcome: &Welcome, session: Option<&str>, width: usize) -> Vec<Line<'static>> {
    welcome_fitted(welcome, session, width, usize::MAX)
}

/// The pane in the arrangement it can *afford*. Height is the constraint that bit: a pane asking
/// for more lines than the terminal has is scrolled, and the line that scrolls off the top of a
/// pane is its first.
fn welcome_fitted(
    welcome: &Welcome,
    session: Option<&str>,
    width: usize,
    height: usize,
) -> Vec<Line<'static>> {
    let facts = facts(welcome, session);

    // The picture beats the lists and the lists beat the picture's own height: on a short terminal
    // the art gives way last, but it does give way — a pane asking for more lines than the
    // terminal has is scrolled, and the first thing to scroll off is the top of the letters.
    for (art, tools, skills) in [
        (true, true, true),
        (true, true, false),
        (true, false, false),
        (false, false, false),
    ] {
        let lines = pane(welcome, &facts, width, art, tools, skills);
        if lines.len() <= height {
            return lines;
        }
    }
    pane(welcome, &facts, width, false, false, false)
}

fn facts(welcome: &Welcome, session: Option<&str>) -> Vec<(&'static str, String)> {
    let mut facts: Vec<(&'static str, String)> = vec![
        ("version", welcome.version.clone()),
        ("endpoint", welcome.endpoint.clone()),
        ("workspace", welcome.workspace.clone()),
        // `#1495`: the id in full. Eight characters of the tail (`…0-4242-0`) cannot be compared
        // with the id that was typed, and comparing it is the whole point of having one in hand.
        ("session", session.unwrap_or("new").to_string()),
    ];
    if let Some(profile) = &welcome.profile {
        facts.insert(1, ("profile", profile.clone()));
    }
    // The state, not the history: this block is drawn once, and the readout under the prompt is
    // what keeps saying it. A `--yes` run has to be visible from the first frame, though — it is
    // the only warning before the first tool call.
    facts.push((
        "approvals",
        if welcome.approvals {
            "auto"
        } else if welcome.judged {
            // `#3045`: `smart` settles some calls without asking, so it is not `ask`.
            "smart"
        } else {
            "ask"
        }
        .to_string(),
    ));
    facts
}

/// Widest label plus a two-space gutter, so `workspace` lines up with `model` rather than
/// sitting one space off. Widest in cells, because the gutter it feeds is a padding (`#1466`).
fn label_width(facts: &[(&str, String)]) -> usize {
    facts
        .iter()
        .map(|(l, _)| UnicodeWidthStr::width(*l))
        .max()
        .unwrap_or(0)
        + 2
}

/// The launch hint, in the widest form the terminal can hold.
///
/// This row is the whole summary of the interface that a new person gets, so it carries the one
/// thing nothing else tells them: `!command` runs a shell command here without spending a turn or
/// a token. It is in `/help` and in the user guide, but nobody reads `/help` before their first
/// question, and a feature that is only discoverable by someone already looking for it does not
/// exist. `/model` gave up its place in this row: the status line under the composer already
/// names the model, so the row was spending its width on something already on screen.
///
/// Three tiers, each one item shorter than the last, because the row is a single line and a
/// truncated hint is worse than a shorter one.
fn hints(width: usize) -> Vec<(String, Style)> {
    const SEP: &str = "   ·   ";
    let accent = Style::default().fg(ACCENT);
    let faint = Style::default().fg(FAINT);
    let tiers: [&[(&str, Style)]; 3] = [
        &[
            ("/", accent),
            (" commands", faint),
            (SEP, faint),
            ("!command", accent),
            (" runs a shell command", faint),
            (SEP, faint),
            ("^D", accent),
            (" quits", faint),
        ],
        &[
            ("/", accent),
            (" commands", faint),
            (SEP, faint),
            ("!command", accent),
            (" runs a shell", faint),
            (SEP, faint),
            ("^D", accent),
            (" quits", faint),
        ],
        &[
            ("/", accent),
            (" commands", faint),
            (SEP, faint),
            ("!", accent),
            (" shell", faint),
            (SEP, faint),
            ("^D", accent),
            (" quits", faint),
        ],
    ];
    let fits = |t: &[(&str, Style)]| -> usize {
        t.iter()
            .map(|(text, _)| UnicodeWidthStr::width(*text))
            .sum()
    };
    let chosen = tiers
        .iter()
        .find(|t| fits(t) <= width)
        .or(tiers.last())
        .copied()
        .unwrap_or_default();
    chosen
        .iter()
        .map(|(text, style)| (text.to_string(), *style))
        .collect()
}

/// The pane itself, with or without its wordmark and its two lists.
fn pane(
    welcome: &Welcome,
    facts: &[(&'static str, String)],
    width: usize,
    with_art: bool,
    with_tools: bool,
    with_skills: bool,
) -> Vec<Line<'static>> {
    let mut out: Vec<Line<'static>> = Vec::new();
    let label_width = label_width(facts);

    // The wordmark when the terminal can hold it, the name in words when it cannot: a block
    // wordmark that wraps reads as a row of debris, and forty-seven columns is what the letters
    // cost. The version is a fact below, not a suffix on the drawing.
    if with_art && width >= WORDMARK_COLS {
        // Two blank rows above the letters and two below: the mark was sitting flush under the
        // top edge and one row above `version`, which read as a table heading crowding its first
        // row. Space is what separates a mark from the text it introduces.
        out.push(Line::from(""));
        out.push(Line::from(""));
        for (row, line) in wordmark().iter().enumerate() {
            out.push(Line::from(Span::styled(
                line.clone(),
                Style::default().fg(wordmark_row_colour(row, 5)),
            )));
        }
        out.push(Line::from(""));
        out.push(Line::from(""));
    } else {
        out.push(Line::from(vec![
            Span::styled("ECLIPSE", Style::default().fg(ACCENT)),
            Span::styled(format!(" {}", welcome.version), Style::default().fg(DIM)),
        ]));
        out.push(Line::from(""));
    }
    for (label, value) in facts.iter() {
        out.push(fitting(
            vec![
                (format!("{label:<label_width$}"), Style::default().fg(FAINT)),
                (value.clone(), Style::default().fg(colour_for(label, value))),
            ],
            width,
        ));
    }

    if with_tools {
        out.push(Line::from(""));
        let count = welcome.tool_count();
        out.push(fitting(
            vec![
                ("tools".to_string(), Style::default().fg(FAINT)),
                (format!("  {count}"), Style::default().fg(OK)),
                (" offered".to_string(), Style::default().fg(FAINT)),
            ],
            width,
        ));
        for (source, names) in &welcome.groups {
            wrapped_group(&mut out, source, names, width);
        }
    }

    if with_skills && welcome.skill_count() > 0 {
        out.push(fitting(
            vec![
                ("skills".to_string(), Style::default().fg(FAINT)),
                (
                    format!("  {}", welcome.skill_count()),
                    Style::default().fg(OK),
                ),
                (" available".to_string(), Style::default().fg(FAINT)),
            ],
            width,
        ));
        for (source, names) in &welcome.skills {
            wrapped_group(&mut out, source, names, width);
        }
    }

    out.push(Line::from(""));
    out.push(fitting(hints(width), width));
    out.push(Line::from(""));
    out
}

/// One `source: a, b, c` line of the pane, wrapped by hand: a tool or skill list can be long,
/// and one line running off the right edge is the only way this pane can look broken.
fn wrapped_group(out: &mut Vec<Line<'static>>, source: &str, names: &[String], width: usize) {
    let mut line = truncate(&format!("  {source}: "), width.saturating_sub(1));
    for (i, name) in names.iter().enumerate() {
        let piece = if i == 0 {
            name.clone()
        } else {
            format!(", {name}")
        };
        if UnicodeWidthStr::width(line.as_str()) + UnicodeWidthStr::width(piece.as_str())
            > width.saturating_sub(1)
        {
            // A wrapped line does not start with the separator: `, skill_view` at the left edge
            // reads as a typo, and the indent already says the line continues. `#1972`: the name
            // that starts it is cut to the pane like every other piece — an MCP tool's qualified
            // name is longer than the pane, and an untruncated continuation line is the one way
            // this pane can look broken.
            out.push(Line::from(Span::styled(
                line.trim_end().to_string(),
                Style::default().fg(DIM),
            )));
            line = truncate(&format!("    {name}"), width.saturating_sub(1));
            continue;
        }
        line.push_str(&piece);
    }
    out.push(Line::from(Span::styled(line, Style::default().fg(DIM))));
}

/// Which fact is worth the reader's eye: the model answers, everything else is provenance.
fn colour_for(label: &str, value: &str) -> Color {
    match (label, value) {
        ("model", _) => USER,
        ("profile", _) => OK,
        // Amber, and only when it is on: `ask` is the ordinary answer and must not be dressed up.
        ("approvals", "auto" | "smart") => ACCENT,
        _ => DIM,
    }
}

fn transcript(f: &mut Frame, app: &App, area: Rect, printed: usize, room: usize) {
    // The same budget the printer used: a block built against a different one comes out a different
    // shape. `printed` is a block count, so it is turned into this frame's line offset — the window
    // and the printer agree on which block history ends at even when the height of what is behind
    // it changed under a `^T` or a resize.
    // Whatever is before `printed` is already in the terminal's scrollback, so it is not laid out
    // at all: what is left is the turn in flight, and only its tail can be on screen at once.
    let rest: Vec<Line> = build_lines_from(&app.blocks, printed, app, area.width as usize, room);
    let (height, total) = (area.height as usize, rest.len());
    let visible = if total > height {
        rest.into_iter().skip(total - height).collect()
    } else {
        rest
    };
    f.render_widget(Paragraph::new(Text::from(visible)), area);
}

/// The lines a bordered list spends on something other than a row: the top border, which carries
/// the title and the count; the line under the rows, which carries the filter, the count of what
/// did not fit and the keys; and the bottom border. Both lists are exactly `LIST_CHROME + rows`
/// tall — one rule, so their height arithmetic cannot drift apart again (`#726`).
const LIST_CHROME: u16 = 3;

/// The rows a list shows when the frame can give them: the menu's ceiling and the picker's floor.
///
/// The menu is not modal — a person is typing into the line under it — so on a `LIVE_HEIGHT`
/// region it gets `13 - 3 - 3 = 7` rows above the rule. The picker owns the keyboard and may cover
/// that band, so it gets `13 - 3 = 10` and never shows fewer than seven. One number, because two
/// constants for one settlement is exactly how `MENU_ROWS = 8` and a three-row picker happened.
const LIST_ROWS: usize = 7;

/// Whether a row has a second fact worth a line of its own: a route says where it goes, a task
/// says which run it is and what it last did, a session says when and how much. The list draws
/// names first and spends what is left on these, top-down (`#726`).
fn has_detail(kind: app::PickerKind, item: &app::Picked) -> bool {
    match kind {
        // A model is a name and nothing else; `current` already rides beside it.
        app::PickerKind::Model => false,
        app::PickerKind::Provider => !item.preview.trim().is_empty(),
        app::PickerKind::Tasks | app::PickerKind::Sessions | app::PickerKind::Children => true,
    }
}

/// The `/resume` list: a modal over the transcript, built the same way as the approval modal —
/// one way of asking the reader to choose something, not two.
///
/// The box asks for what it draws: [`LIST_CHROME`] lines, one row per name, then a detail line for
/// the rows that have one, from whatever the frame has left after the names. It used to charge
/// every row two lines before drawing anything, so five models wanted seventeen rows and came out
/// as three (`#726`).
/// The name of the filter row, and the cells it spends (`#3058`).
const FILTER_LABEL: &str = " filter ";

fn picker(f: &mut Frame, area: Rect, picker: &Picker) -> Rect {
    let w = (area.width as f32 * 0.7) as u16;
    // A frame shorter than the chrome still gets a box it fits in: the rows give way, the border
    // does not spill past the region.
    let chrome = LIST_CHROME.min(area.height);
    let capacity = area.height.saturating_sub(chrome) as usize;
    let names = picker.items.len().min(capacity);
    // `#3031`: an empty filter match drew one body row (`no match — esc clears the filter`) the
    // height never charged for, so the box asked for three lines and pushed two into its one inner
    // row — the footer went every time, and with it the filter the reader was typing into and the
    // keys that would clear it. The row is charged here, and clamped to what the region has.
    let empty_row = usize::from(picker.items.is_empty()).min(capacity);
    // A window that follows the cursor rather than moving the list.
    let first = picker.cursor.saturating_sub(names.saturating_sub(1));
    let detail_rows = picker
        .items
        .iter()
        .skip(first)
        .take(names)
        .filter(|i| has_detail(picker.kind, i))
        .count()
        .min(capacity.saturating_sub(names).saturating_sub(empty_row));
    let h = chrome
        .saturating_add((names + empty_row) as u16)
        .saturating_add(detail_rows as u16);
    let x = area.x + (area.width.saturating_sub(w)) / 2;
    let y = area.y + (area.height.saturating_sub(h)) / 2;
    let rect = Rect {
        x,
        y,
        width: w,
        height: h,
    };
    f.render_widget(Clear, rect);

    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut details_left = detail_rows;
    // `#1973`: a row is one terminal line and the height above charged it as one, so a label and
    // note wider than the box wrapped — and the wrapped rows pushed the last entries and the key
    // line off the bottom of the box. Every row, detail line and the footer are cut to the inner
    // width instead, the way `menu_lines` and `approval` cut theirs.
    let inner = w.saturating_sub(2) as usize;
    for (i, item) in picker.items.iter().enumerate().skip(first).take(names) {
        let current = i == picker.cursor;
        let mut spans: Vec<(String, Style)> = Vec::new();
        if current {
            spans.push(("  › ".to_string(), Style::default().fg(ACCENT)));
            spans.push((item.label(), Style::default().add_modifier(Modifier::BOLD)));
        } else {
            spans.push((format!("    {}", item.label()), Style::default().fg(DIM)));
        }
        // `current`, `pinned`: the one fact a row has beyond its name, on the same line, because a
        // line of its own is one the height maths never charged for.
        if !item.note.is_empty() {
            spans.push((format!("  {}", item.note), Style::default().fg(FAINT)));
        }
        lines.push(fitting(spans, inner));
        if details_left > 0 && has_detail(picker.kind, item) {
            details_left -= 1;
            lines.push(Line::from(Span::styled(
                truncate(&format!("     {}", detail_of(picker.kind, item)), inner),
                Style::default().fg(FAINT),
            )));
        }
    }
    // `#2913`: a filter that matches nothing drew a body with no rows at all — the box was its own
    // title, an empty middle and a footer. The command list already says `no command matches` in
    // that case, and this is the same sentence for the same reason: a list that vanishes reads as
    // a list that broke.
    // `#3031`: only when the region gave the row a line to sit on — on a three-row frame the
    // footer the reader is typing into is worth more than the sentence saying there is no match.
    if picker.items.is_empty() && empty_row > 0 {
        lines.push(Line::from(Span::styled(
            truncate("  no match — esc clears the filter", inner),
            Style::default().fg(FAINT),
        )));
    }
    // The line under the rows: the filter, which is always drawn because a list you can type
    // into must say so, and the keys. It was a line above the title, a blank and a keys line —
    // four rows of chrome for the same two facts.
    //
    // `#2913`: a filter that matches nothing drew a body with no rows and a footer still offering
    // `↑↓ choose · enter open` — the two halves of the box disagreeing with each other, and `enter`
    // on the empty box a no-op. The body says what happened and the keys say only what is left to
    // do, which is the shape the command list had already chosen (`menu_lines`).
    //
    // `#3028`: on the second `/model` step esc steps back to the provider list, so the footer has
    // to say so — a hint promising `close` on a key that goes back is a hint that lies.
    //
    // `#3058`: and the verb is the key's own, in the mood the rest of the line uses. `esc` on a
    // filter that holds something clears it, and on an empty one it closes the list (or steps
    // back); `esc clears/closes` mixed two tenses in one slash and named the wrong action for
    // whichever state the line was actually in. `enter` says what it does to the list it is on: a
    // stored session or a task is opened, a provider is picked, a model is switched.
    let esc = if !picker.query.is_empty() {
        "esc clear"
    } else if picker.has_back() {
        "esc back"
    } else {
        "esc close"
    };
    // What the filter part of the line costs, so the keys can be given the rest of the row.
    let filter = if picker.query.is_empty() {
        "type to narrow".to_string()
    } else {
        picker.query.clone()
    };
    let keys = if picker.items.is_empty() {
        // The body already says what happened and the arrows have no row to move on: only the key
        // that leaves is left.
        format!(" · {esc}")
    } else {
        let enter = match picker.kind {
            app::PickerKind::Provider => "enter pick",
            app::PickerKind::Model => "enter switch",
            app::PickerKind::Sessions | app::PickerKind::Tasks | app::PickerKind::Children => {
                "enter open"
            }
        };
        // `#3058`: the keys have a short form, the way the question card and the approval do
        // (`hint_for`), because a narrow box gave up the tail of the line instead — `… · enter …`,
        // a key line that names half the key. `tab` is the first thing to go; `choose` is not,
        // because it is the only thing on the row that says `↑↓` does anything.
        let long = format!(" · ↑↓/tab choose · {enter} · {esc}");
        let short = format!(" · ↑↓ choose · {enter} · {esc}");
        let filter_w =
            UnicodeWidthStr::width(FILTER_LABEL) + UnicodeWidthStr::width(filter.as_str());
        hint_for(inner.saturating_sub(filter_w), &long, &short).to_string()
    };
    // `#3058`: the placeholder gives way before the keys do. A line reading
    // ` filter type to narrow · ↑↓/tab choose · enter switch · esc close` fits a 54-cell box only
    // while the hint is still offering itself; one cell narrower and the key line is what gets cut,
    // and a cut key line is a key nobody knows about. The filter keeps its own name — that is what
    // says the row is typeable — and drops the invitation. It is left out of the list entirely
    // rather than pushed empty: `fitting` stops at a zero-width span and would take the keys with it.
    let keys_w = UnicodeWidthStr::width(keys.as_str());
    let label_w = UnicodeWidthStr::width(FILTER_LABEL);
    let drops_placeholder = picker.query.is_empty() && label_w + filter.len() + keys_w > inner;
    let mut footer = vec![(FILTER_LABEL.to_string(), Style::default().fg(FAINT))];
    if !drops_placeholder {
        footer.push((filter, Style::default().fg(FAINT)));
    }
    footer.push((keys, Style::default().fg(FAINT)));
    // The keys are the last thing on the box's last line, so they are what a narrow terminal would
    // have pushed out; `fitting` cuts them instead of letting them wrap (`#1973`).
    lines.push(fitting(footer, inner));

    let block = Box_::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(ACCENT))
        // The frame is named for the question it is asking, and the count rides on the border with
        // it: the first content line used to carry both, and a content line costs a row.
        .title(Span::styled(
            format!(
                " {} {} · {} ",
                match picker.kind {
                    app::PickerKind::Sessions => "resume",
                    app::PickerKind::Provider => "ask",
                    app::PickerKind::Model => "switch",
                    // Opening a task or a child opens the session it runs in: the same verb, and
                    // the one the reader is about to do.
                    app::PickerKind::Tasks | app::PickerKind::Children => "open",
                },
                picker.title,
                picker.count_label()
            ),
            Style::default().fg(ACCENT),
        ));
    f.render_widget(
        Paragraph::new(Text::from(lines))
            .block(block)
            .wrap(Wrap { trim: false })
            .alignment(Alignment::Left),
        rect,
    );
    rect
}

/// `#2925`: the `/help` page, drawn as a bordered window over the frame.
///
/// The text is longer than any frame — thirty-three commands, the key hints and the field legend —
/// so printing it into the scrollback put the top of it above the screen where nothing could
/// reach it, while the rows above the composer sat blank. The page shows a window over the rows,
/// with a title carrying the position so a reader knows how far down they are, and a footer naming
/// the keys that move it.
/// The width a modal box takes out of the frame: 70% of it, the same share the picker, the
/// approval card and the question card use.
///
/// `#3035`: the help page wrapped to the *frame* and was then drawn at 70% of it, so every line
/// lost a third of itself to the `…` cut. One helper, so the wrap and the box cannot disagree.
pub(crate) fn help_box_width(frame_width: u16) -> u16 {
    (frame_width as f32 * 0.7) as u16
}

/// The cells inside that box, which is what a line of the page is wrapped to (`#3035`).
pub(crate) fn help_inner_width(frame_width: usize) -> usize {
    help_box_width(frame_width as u16).saturating_sub(2) as usize
}

fn help_page(f: &mut Frame, area: Rect, help: &Help) -> Rect {
    // The same box the picker and the approval card draw: two thirds of the frame, centred, with
    // the rows that fit inside it.
    let w = help_box_width(area.width);
    let inner = help_inner_width(area.width as usize);
    // Two borders and the footer line; the footer is what says how far down the page the reader is.
    let chrome = 3u16.min(area.height);
    let rows = area.height.saturating_sub(chrome).max(1) as usize;
    let h = (rows + chrome as usize).min(area.height as usize) as u16;
    let x = area.x + (area.width.saturating_sub(w)) / 2;
    let y = area.y + (area.height.saturating_sub(h)) / 2;
    let rect = Rect {
        x,
        y,
        width: w,
        height: h,
    };
    f.render_widget(Clear, rect);

    // The window: `help.top` clamped here as well as in `move_by`, so a page opened before the
    // frame had its height cannot draw past its own end.
    let top = help.top.min(help.lines.len().saturating_sub(rows));
    let mut lines: Vec<Line<'static>> = Vec::new();
    for line in help.lines.iter().skip(top).take(rows) {
        lines.push(Line::from(Span::styled(
            truncate(line, inner),
            Style::default().fg(DIM),
        )));
    }
    // The last row of the box: where the reader is, and the keys that move them. A page that fits
    // says so and offers only the ways out, so it does not advertise movement it cannot do.
    //
    // `#3058`: the keys the routing actually binds (`act()`, the Help overlay) — `esc`, `q` and
    // `enter` all close it, `j`/`k` and Tab/BackTab move a row, `space` is a pageful, and `g`/`G`
    // are the two ends. The footer named only arrows, PgUp/PgDn and Home/End, so the letters a
    // reader is most likely to try were the ones the box never mentioned.
    let fits = help.lines.len() <= rows;
    let footer = if fits {
        " esc/q/enter close".to_string()
    } else {
        let last = (top + rows).min(help.lines.len());
        format!(
            " {}-{} of {} · ↑↓/jk · PgUp/PgDn/space · g/G · esc/q close{}",
            top + 1,
            last,
            help.lines.len(),
            if top > 0 && help.at_end() {
                " · end"
            } else {
                ""
            }
        )
    };
    lines.push(Line::from(Span::styled(
        truncate(&footer, inner),
        Style::default().fg(FAINT),
    )));

    let block = Box_::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(ACCENT))
        .title(Span::styled(" help ", Style::default().fg(ACCENT)));
    let _ = help;
    f.render_widget(
        Paragraph::new(Text::from(lines))
            .block(block)
            .wrap(Wrap { trim: false })
            .alignment(Alignment::Left),
        rect,
    );
    rect
}

/// The second line of a row, when it has one.
fn detail_of(kind: app::PickerKind, item: &app::Picked) -> String {
    match kind {
        app::PickerKind::Provider => item.preview.clone(),
        app::PickerKind::Tasks => format!("{} · {}", item.id, item.preview),
        app::PickerKind::Sessions => format!(
            "{} · {} {} · {}",
            item.ago,
            item.messages,
            if item.messages == 1 {
                "message"
            } else {
                "messages"
            },
            item.id
        ),
        // A child's second line is what it cost: the route and the session are on the name row,
        // because those are what a person reads a child by.
        app::PickerKind::Children => item.preview.clone(),
        app::PickerKind::Model => String::new(),
    }
}

/// The menu's rows, each at most `width` columns: `› /name args  help`, the cursor's row marked
/// and bold. The window follows the cursor, so the row the reader is on is always drawn.
fn menu_lines(menu: &Menu, rows: usize, width: usize) -> Vec<Line<'static>> {
    // A line that is a command word with nothing matching it keeps the menu, and the menu says what
    // is wrong rather than disappearing: a list that vanishes reads as "the menu broke", and it left
    // no way back but clearing the line (#253).
    if menu.items.is_empty() {
        return vec![Line::from(Span::styled(
            // `#3058`: the trailing `— esc closes this` said the same thing as the footer row
            // under it, which prints `esc close`. One box, one sentence, one key line.
            truncate("  no command matches", width),
            Style::default().fg(FAINT),
        ))];
    }
    let rows = rows.min(LIST_ROWS).min(menu.items.len());
    let label_width = menu
        .items
        .iter()
        .map(|c| UnicodeWidthStr::width(c.label().as_str()))
        .max()
        .unwrap_or(0);
    let first = menu.cursor.saturating_sub(rows.saturating_sub(1));
    menu.items
        .iter()
        .enumerate()
        .skip(first)
        .take(rows)
        .map(|(i, c)| {
            let current = i == menu.cursor;
            let mark = if current { "› " } else { "  " };
            // Pad by the difference in cells rather than with `{:<label_width$}`, which pads by
            // `char`s (`#1466`): one CJK label made its own row two columns longer than the rest
            // and the help column stepped sideways on exactly that row.
            let pad = label_width.saturating_sub(UnicodeWidthStr::width(c.label().as_str()));
            let text = truncate(
                &format!("{mark}{}{}  {}", c.label(), " ".repeat(pad), c.help),
                width,
            );
            if current {
                Line::from(Span::styled(
                    text,
                    Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
                ))
            } else {
                Line::from(Span::styled(text, Style::default().fg(DIM)))
            }
        })
        .collect()
}

/// The line under the menu's rows: how many did not fit, and the keys. It is the same line the
/// picker gives its filter and keys, which is what makes both boxes `LIST_CHROME + rows` tall.
///
/// `#2914`: `nothing` is a query that matched no command, and the row above already says so
/// (`menu_lines`). Offering `↑↓ choose · enter open` under that sentence is one box telling a
/// person two things at once, and the arrow keys have no row to move on: the only key left with a
/// meaning is the one that closes it.
///
/// `#3058`: `tab` fills the word the cursor is on — the routing binds it (`act()`, the Menu
/// overlay) and this line never said so, so the one key that saves typing a whole command name was
/// invisible. The empty-menu row also printed `esc close` twice: once in the sentence above
/// (`no command matches — esc closes this`) and once here.
fn menu_footer(hidden: usize, nothing: bool, width: usize) -> Line<'static> {
    let mut text = String::new();
    if hidden > 0 {
        text.push_str(&format!("  … {hidden} more · "));
    }
    if nothing {
        text.push_str("esc close");
    } else {
        text.push_str("↑↓ choose · tab fill · enter run · esc close");
    }
    Line::from(Span::styled(
        truncate(&text, width),
        Style::default().fg(FAINT),
    ))
}

/// The command list, just above the line it completes.
///
/// The menu is not modal — a person is typing into the composer under it — so it may take rows
/// from the transcript but not the rule, the composer or the readout: `room` is measured to the
/// rule, and the box is placed against it. It used to be placed against the composer and to
/// juggle `room - 2`, which cost it a row per list and let the frame decide how many it showed.
fn menu(f: &mut Frame, area: Rect, rule: Rect, menu: &Menu) -> Rect {
    let room = rule.y.saturating_sub(area.y) as usize;
    if area.width < 6 || room <= LIST_CHROME as usize {
        return Rect::new(area.x, area.y, 0, 0);
    }
    let width = area.width as usize - 2;
    let rows = menu
        .items
        .len()
        .min(LIST_ROWS)
        .min(room - LIST_CHROME as usize)
        .max(1);
    let mut lines = menu_lines(menu, rows, width);
    let hidden = menu.items.len().saturating_sub(lines.len());
    lines.push(menu_footer(hidden, menu.items.is_empty(), width));
    let h = LIST_CHROME + (lines.len() - 1) as u16;
    let rect = Rect {
        x: area.x,
        y: rule.y - h,
        width: area.width,
        height: h,
    };
    f.render_widget(Clear, rect);
    let block = Box_::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(ACCENT))
        .title(Span::styled(
            format!(" commands · {} ", menu.items.len()),
            Style::default().fg(ACCENT),
        ));
    f.render_widget(Paragraph::new(Text::from(lines)).block(block), rect);
    rect
}

/// The glyph the composer opens with. Its two cells are the gutter every wrapped row keeps, so a
/// continuation row's text lines up under the first row's text.
pub(crate) const PROMPT_GUTTER: u16 = 2;

/// The most rows the composer may take (`#1302`). Ten is the largest share of a screen a prompt
/// should ever have — a third of thirty rows — and past it a long message would be reading the
/// conversation back rather than the line being written.
const PROMPT_ROWS: u16 = 10;

/// How many rows the composer draws: the line soft-wrapped to the pane in cells, capped at ten
/// rows or a third of the frame, whichever is smaller, and never below one row.
fn prompt_height(input: &str, width: u16, frame: u16) -> u16 {
    let room = width.saturating_sub(PROMPT_GUTTER) as usize;
    let rows = prompt_rows(input, room).len() as u16;
    rows.min((frame / 3).clamp(1, PROMPT_ROWS))
}

/// Where each drawn row of the composer begins, in characters: a *soft* wrap at `room` cells, so
/// no newline is inserted and `Enter` still submits exactly what was typed.
///
/// Counted in cells, never `char`s (`#409`), and in **grapheme clusters** rather than in single
/// `char`s (`#1413`): a CJK character or an emoji is one `char` and two cells, and a ZWJ sequence
/// such as `👩‍🔬` is three `char`s that the terminal draws as one glyph — a walk that steps per
/// `char` breaks between the join and the glyph it joins. The offsets stay *character* indices,
/// because that is the unit the cursor and every slice in the composer is counted in.
pub(crate) fn prompt_rows(text: &str, room: usize) -> Vec<usize> {
    let room = room.max(1);
    let mut starts = vec![0];
    let mut used = 0usize;
    let mut at = 0usize;
    for cluster in text.graphemes(true) {
        let w = UnicodeWidthStr::width(cluster);
        if used + w > room && used > 0 {
            starts.push(at);
            used = 0;
        }
        used += w;
        at += cluster.chars().count();
    }
    starts
}

fn composer(f: &mut Frame, app: &App, area: Rect) {
    let prompt = Span::styled("❯ ", Style::default().fg(ACCENT));
    // `#3051`: a masked secret prompt is raised *while* the call is running, so `busy()` was true
    // and this row said `esc stops the run` under a card whose esc declines the password instead.
    // The card's own footer wording is what this row repeats; the precedence is `draw()`'s, so the
    // row and the card above it cannot describe different keys.
    if app.secret.is_some() {
        f.render_widget(
            Paragraph::new(Line::from(vec![
                prompt,
                Span::styled(
                    "entering a secret (enter sends, esc declines)",
                    Style::default().fg(WARN),
                ),
            ])),
            area,
        );
        return;
    }
    // `#3051`: the card prints `1-4 y/n` and `esc deny` (`#2918`, `#2996`) and this row named only
    // the two ends of it — half the keys that answer a call which can delete files.
    if app.approval.is_some() {
        f.render_widget(
            Paragraph::new(Line::from(vec![
                prompt,
                Span::styled(
                    "waiting for a decision (1-4 / y / n / enter / esc)",
                    Style::default().fg(WARN),
                ),
            ])),
            area,
        );
        return;
    }
    // `#2921`: the same override for the question card. Its own footer says `esc decline`, and the
    // composer row underneath said `esc stops the run` — two answers on one screen, and the one a
    // person reads at the line they are typing on was the wrong one: `esc` declines the question
    // (`act()`, the Question overlay) and the run goes on. Where a card owns the keyboard, the row
    // that says what the keys do is the card's to set.
    if app.asking.is_some() {
        f.render_widget(
            Paragraph::new(Line::from(vec![
                prompt,
                Span::styled(
                    "answering a question (esc declines)",
                    Style::default().fg(WARN),
                ),
            ])),
            area,
        );
        return;
    }
    let hint = if app.busy() {
        Some(Span::styled(
            "  esc stops the run",
            Style::default().fg(FAINT),
        ))
    } else if app.input.is_empty() {
        Some(Span::styled(
            "  ask anything, or / for commands",
            Style::default().fg(FAINT),
        ))
    } else {
        None
    };
    // `#2930`: a draft typed while the run works was drawn straight against the hint —
    // `❯ second message test  esc stops the run` — with nothing saying where the words stop and
    // the hint starts. The hint loses its two leading cells and gains a `·`, which is the mark
    // every other hint on this bar uses, so a line that was typed reads as one line of text and a
    // hint that was printed reads as one. A placeholder (`ask anything…`) is only drawn on an
    // empty line, so the separator is only needed while there is a draft to separate it from.
    let hint = hint.map(|h| {
        if app.input.is_empty() {
            h
        } else {
            Span::styled(format!("·{}", h.content.trim_start_matches(' ')), h.style)
        }
    });

    // `#1302`: the line soft-wraps onto the rows this area has, and the window scrolls inside the
    // composer so the cursor's row stays on screen. Everything is counted in terminal *cells*, not
    // `char`s (`#409`); the offset inside the cursor's row comes from `prompt_window`, the same
    // arithmetic that kept the hardware cursor honest when the composer was one row.
    let room = area.width.saturating_sub(PROMPT_GUTTER) as usize;
    let chars: Vec<char> = app.input.chars().collect();
    let cursor = app.cursor.min(chars.len());
    let starts = prompt_rows(&app.input, room);
    // The row the cursor is on: the last row that begins at or before it. A cursor exactly at a
    // row's end belongs to the next row, which is where a terminal would draw it.
    let at = starts.partition_point(|&s| s <= cursor).saturating_sub(1);
    // `room + 1`: a row is at most `room` cells wide, and the extra cell lets the cursor rest at
    // the end of a full row instead of the window scrolling that row one character left.
    let (_, before_cursor) = prompt_window(&chars[starts[at]..], cursor - starts[at], room + 1);
    let visible = (area.height as usize).max(1);
    let top = (at + 1).saturating_sub(visible);

    let mut lines: Vec<Line> = Vec::new();
    for (row, &start) in starts.iter().enumerate().skip(top).take(visible) {
        let end = starts.get(row + 1).copied().unwrap_or(chars.len());
        // The glyph opens the first row; a continuation row keeps its two cells as a gutter.
        let lead = if row == 0 {
            prompt.clone()
        } else {
            Span::styled(" ".repeat(PROMPT_GUTTER as usize), Style::default())
        };
        let text: String = chars[start..end].iter().collect();
        let mut spans = vec![lead, Span::styled(text, Style::default())];
        if row + 1 == starts.len() {
            if let Some(h) = &hint {
                spans.push(h.clone());
            }
        }
        lines.push(Line::from(spans));
    }
    f.render_widget(Paragraph::new(Text::from(lines)), area);
    // `#3051`: the hardware cursor was hidden only under an approval or a run, so it stayed
    // blinking in the composer behind `/new`, a picker or the help page — where the keys that move
    // it go to the modal, not to the line. The guard is `Overlay::blocks_paste`'s question asked
    // again: does a modal own the keyboard? Only the `/` menu is left out, because it is not a
    // modal — it is drawn beside a line that is still taking text and still moving its cursor.
    if !app.busy() && !app.overlay().blocks_paste() {
        let x = area.x + PROMPT_GUTTER + before_cursor as u16;
        let x = x.min(area.x + area.width.saturating_sub(1));
        let y = area.y + (at - top) as u16;
        let y = y.min(area.y + area.height.saturating_sub(1));
        f.set_cursor_position((x, y));
    }
}

/// How long the run in flight has been going, for the status bar (`#759`).
///
/// `Status::started` is when the process launched — uptime, not the run. The run's own clock is
/// set where `running` becomes true and cleared with it, so two runs in one session each count
/// from their own start.
fn run_seconds(app: &App) -> Option<f64> {
    if !app.running {
        return None;
    }
    app.run_started
        .map(|started| started.elapsed().as_secs_f64())
}

fn readout(f: &mut Frame, app: &App, area: Rect) {
    let s = &app.status;
    let glyph = match &app.activity {
        Activity::Idle => "·".to_string(),
        Activity::Requesting => SPINNER[(app.ticks % 10) as usize].to_string(),
        Activity::Streaming => SPINNER[(app.ticks % 10) as usize].to_string(),
        Activity::Tool(_) => "⚙".to_string(),
        Activity::Retaining => "🧠".to_string(),
    };
    let state = match &app.activity {
        Activity::Idle => String::new(),
        Activity::Requesting => " thinking".to_string(),
        Activity::Streaming => " streaming".to_string(),
        Activity::Tool(t) => format!(" {t}"),
        // `#3059`: `retaining` is the compaction module's verb; the bar says what it is doing.
        Activity::Retaining => " saving memory".to_string(),
    };

    // `#2911`: each field of the left end says whether the bar cannot do without it. The model and
    // the effort are what the bar is *for*; the run clock, the queue, the notice count and the
    // approval chip are news, and news is what goes when the pane is narrow. The activity glyph
    // and the state word ride with the model — `muse-glimmer-1.5-30b write_file · 20.7s` is one
    // sentence about one run.
    let mut left: Vec<(Span, bool)> = vec![
        (
            Span::styled(format!(" {glyph} "), Style::default().fg(ACCENT)),
            true,
        ),
        (
            Span::styled(s.model.clone(), Style::default().fg(DIM)),
            true,
        ),
        (Span::styled(state, Style::default().fg(WARN)), true),
    ];
    if let Some(seconds) = run_seconds(app) {
        left.push((
            Span::styled(format!(" · {seconds:.1}s"), Style::default().fg(FAINT)),
            false,
        ));
    }
    // `#646`: words typed while the run works that it has not read yet. On the bar for as long as
    // they wait, because a message the model has not seen must never look like one it has.
    if !app.queued.is_empty() {
        left.push((
            Span::styled(
                if app.queued.len() == 1 {
                    " · 1 message queued for this run".to_string()
                } else {
                    format!(" · {} messages queued for this run", app.queued.len())
                },
                Style::default().fg(WARN),
            ),
            false,
        ));
    }
    if app.listing_models {
        left.push((
            Span::styled(" · listing models", Style::default().fg(FAINT)),
            false,
        ));
    }
    // `#264`: the effort the next request carries, every frame. Amber only while the session is
    // the reason — the file's own level is the ordinary case and does not need shouting.
    if let Some(effort) = &s.effort {
        left.push((
            Span::styled(
                format!(" · effort {}", effort.label),
                Style::default().fg(if effort.session { ACCENT } else { FAINT }),
            ),
            true,
        ));
    }
    // `#2701` follow-on: how many notices want attention. The terminal cannot be told by a
    // sidebar row, so the count goes on the bar that is always on screen — and only while it is
    // above zero, because a row of a live readout is the scarcest thing in the pane. `/notices`
    // prints the feed; the acknowledge is `eclipse notices --ack`.
    if app.notices_unread > 0 {
        left.push((
            Span::styled(
                if app.notices_unread == 1 {
                    " · ⚠ 1 notice".to_string()
                } else {
                    format!(" · ⚠ {} notices", app.notices_unread)
                },
                Style::default().fg(WARN),
            ),
            false,
        ));
    }
    // `#2995`: the newest turn ran out of its iteration budget, so there is work left and this bar
    // is the one place the terminal can offer a way to it. The word is the same one Telegram's card
    // and the dashboard's verdict word use, and the key is the same `c` the dashboard draws — a
    // second spelling for one action is how a person learns the wrong key. It goes away on the next
    // run (`submit_as` clears it), so it never offers to continue work that is already done.
    if app.budget_ended && !app.busy() {
        left.push((
            Span::styled(" · ▶ continue (c)".to_string(), Style::default().fg(ACCENT)),
            false,
        ));
    }
    // One field, in the accent colour, for as long as it is on. This is the whole point of
    // `/yolo`: an interface that can skip every dangerous call says so while it is skipping them.
    //
    // `#2926`: at eighty columns the chip was the first thing the left end gave up, and it did
    // not go away — it was cut to `· approvals:…`, so the one state the accent colour exists to
    // shout about read as a truncated word. The label has a short spelling for a narrow bar
    // (`auto`, which is the word the long one ends on) and the chip says that instead.
    //
    // The chip is the one field that is *always* kept: it is the state the accent colour exists to
    // shout about, so it is never the field a narrow bar gives up — which is why it is the one
    // field with a second spelling. Below the width the long label needs it says `· auto`, the
    // word the long one ends on, rather than being cut to `· approvals:…` (`#2926`).
    let chip = if area.width >= READOUT_CHIP_WIDTH {
        " · approvals: auto"
    } else {
        " · auto"
    };
    if app.yolo.on() {
        left.push((Span::styled(chip, Style::default().fg(ACCENT)), true));
    } else if s.judged {
        // `#340`: `smart` is on, so some calls run without a card. Silent for `ask`, which is the
        // default and the ordinary case — the word here means "something is deciding for you".
        // `#3045`: the same word `Status::line` and the panel use — one mode, one name, and it is
        // the mode's own (`smart`), not a second word for it. `#2926` shape: the long label, or
        // the word it ends on when the bar is narrow.
        let smart = if area.width >= READOUT_CHIP_WIDTH {
            " · approvals: smart"
        } else {
            " · smart"
        };
        left.push((Span::styled(smart, Style::default().fg(ACCENT)), true));
    }

    let mut right: Vec<Span> = Vec::new();
    // The compaction tripwire is the one cell of the bar that is not "how full" but "when does
    // it start paying": it is coloured apart from the fill, and the whole readout turns warm
    // once the prompt has gone past it.
    let passed = app::context_passed(s);
    let text = app::context_text(s, 10);
    let mut rest = text.split(status::MARKER);
    if let Some(head) = rest.next() {
        right.push(Span::styled(
            head.to_string(),
            Style::default().fg(if passed { WARN } else { DIM }),
        ));
    }
    for part in rest {
        right.push(Span::styled(
            status::MARKER.to_string(),
            Style::default().fg(BAD),
        ));
        if !part.is_empty() {
            right.push(Span::styled(
                part.to_string(),
                Style::default().fg(if passed { WARN } else { DIM }),
            ));
        }
    }
    if let Some(last) = &s.last {
        right.push(Span::styled(" · ", Style::default().fg(FAINT)));
        right.push(Span::styled(
            app::tokens_per_sec_text(last),
            Style::default().fg(DIM),
        ));
        if let Some(share) = app::cache_share_text(last) {
            right.push(Span::styled(" · ", Style::default().fg(FAINT)));
            right.push(Span::styled(
                // `#2439`: a share, not a speed — and `100%` only when the cache really was full.
                format!("↺{share}"),
                Style::default().fg(OK),
            ));
        }
    }
    // `#2903`: `Σ 0/0` right after a reply that was plainly streamed says the backend counted
    // nothing, and it said it as a fact — a server that sends no `usage` object, or sends one
    // with two zeroes in it, is not a server that served nothing. The chip is the running total
    // of what the provider reported, so with nothing reported there is nothing to total and the
    // chip is left off rather than printing a zero it cannot vouch for.
    let mut optional: Vec<Vec<Span>> = Vec::new();
    if s.totals.turns > 1 && (s.totals.prompt_tokens > 0 || s.totals.completion_tokens > 0) {
        optional.push(vec![
            Span::styled(" · ", Style::default().fg(FAINT)),
            Span::styled(
                format!(
                    "Σ {}/{}",
                    status::short_tokens(s.totals.prompt_tokens),
                    status::short_tokens(s.totals.completion_tokens)
                ),
                Style::default().fg(FAINT),
            ),
        ]);
    }
    optional.push(vec![
        Span::styled(" · ", Style::default().fg(FAINT)),
        Span::styled(
            if app.busy() {
                "esc stop "
            } else {
                // `#3054`: every other key hint in this interface writes a control key `^D`
                // (49 of them); this was the one `⌃D`.
                "/help · ^D quit "
            },
            Style::default().fg(FAINT),
        ),
    ]);

    // Right-align by measuring: a Paragraph has no "two ends" mode. `#1974`: what the left end may
    // spend is what the right end does not need, so a bar with no room left is cut on the left
    // instead of being pushed past `width` — on a narrow terminal that wrapped the status line
    // onto a second row and clipped its tail.
    //
    // `#2911`: three things the old bar got wrong all come out of this one subtraction. It left no
    // gap between the ends, so a cut left segment touched `ctx` — `effort lowctx 9.1K/524K`, the
    // two fields reading as one word. It cut the *left* to fit the right, so the low-value badges
    // (`Σ`, `/help · ⌃D quit`) were kept while the model name and the effort level — the two facts
    // the bar exists for — were erased to nothing at eighty columns. So: the gap is reserved
    // first, and the optional right-hand badges are shed, lowest value first, before the left is
    // cut at all.
    // The right end as it would be drawn with everything on it: the badges are shed from that,
    // not from a bar that has not put them on yet.
    let mut right_text: String = right
        .iter()
        .chain(optional.iter().flatten())
        .map(|s| s.content.as_ref())
        .collect();
    let mut room = readout_room(area.width, &right_text);
    // What the left end must still be able to say: the model it is talking to and at what effort.
    // Everything after those two — the run clock, the queue, the notice count — is news that can
    // wait for a wider terminal.
    let must_say = essential_width(&left);
    while !optional.is_empty() && room < must_say {
        // `optional` is built in value order, so the last group is the one to give up first:
        // the keys hint, then the totals. Each takes its own ` · ` with it.
        optional.pop();
        let mut kept: Vec<Span> = right.clone();
        for group in &optional {
            kept.extend(group.iter().cloned());
        }
        right_text = kept.iter().map(|s| s.content.as_ref()).collect();
        room = readout_room(area.width, &right_text);
    }
    for group in &optional {
        right.extend(group.iter().cloned());
    }
    // What the right end really costs *now*: the badges that were shed are not on the bar, and the
    // ones that stayed are — the gap is measured against what is drawn, never against what was
    // built before the shedding.
    right_text = right.iter().map(|s| s.content.as_ref()).collect();
    // The activity word is empty at rest, and `fitting` stops at a zero-width span: dropping those
    // here keeps the queued/effort/approval fields that come after it.
    let fits: Vec<(String, Style)> = left
        .into_iter()
        .map(|(s, _)| (s.content.to_string(), s.style))
        .filter(|(text, _)| !text.is_empty())
        .collect();
    let mut spans: Vec<Span> = fitting(fits, room).spans;
    let left_text: String = spans.iter().map(|s| s.content.as_ref()).collect();
    let pad = readout_pad(&left_text, &right_text, area.width);
    spans.push(Span::raw(" ".repeat(pad)));
    spans.extend(right);
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// The gap between the readout's two ends, in cells (`#1411`).
///
/// The two ends are right-aligned by hand because a `Paragraph` has no "two ends" mode, so the
/// padding has to be measured in the unit the terminal draws in: a `char` count short-changes every
/// wide glyph — a CJK or emoji glyph is one `char` and two cells — and the line then overflows
/// `width` and wraps, pushing the status bar onto a second row.
/// The cells the bar keeps empty between its two ends, so a cut left end never runs into the
/// right one (`#2911`).
const READOUT_GAP: usize = 2;

/// The narrowest pane that has room for the approvals chip's long label (`#2926`).
const READOUT_CHIP_WIDTH: u16 = 96;

fn readout_pad(left: &str, right: &str, width: u16) -> usize {
    let used = UnicodeWidthStr::width(left) + UnicodeWidthStr::width(right);
    // `#1974`: a bar already filled to `width` has no gap to spend. The `.max(1)` that used to be
    // here inserted a cell that did not exist, so a saturated bar ran one past the pane and the
    // terminal wrapped it onto a second row, clipping the keys at the end of it.
    (width as usize).saturating_sub(used)
}

/// The cells of the bar the left end may spend, once the right end and the gap are paid for
/// (`#2911`).
///
/// The gap is reserved here rather than left to chance: the two ends sat against each other, so a
/// bar with no room left drew `effort lowctx 9.1K/524K` — the last word of the left end and the
/// first of the right end reading as one field. A cell of gap is worth one cell of the left end,
/// and none at all when the pane has nothing to spare.
fn readout_room(width: u16, right: &str) -> usize {
    let width = width as usize;
    let right = UnicodeWidthStr::width(right);
    let gap = u16::from(width > right + READOUT_GAP) as usize * READOUT_GAP;
    width.saturating_sub(right + gap)
}

/// How much of the left end the bar must be able to say before any optional badge on the right is
/// kept: the model in use, its state, and the effort it is running at (`#2911`).
///
/// The point of measuring it is that `/help · ⌃D quit` and the running totals are never worth
/// more cells than the model name and the effort level are.
fn essential_width(left: &[(Span, bool)]) -> usize {
    left.iter()
        .filter(|(_, essential)| *essential)
        .map(|(s, _)| UnicodeWidthStr::width(s.content.as_ref()))
        .sum()
}

/// The rows the question card draws inside its border, and nothing else (`#3052`).
///
/// Extracted so the *rows* can be measured rather than the frame: a `TestBackend` clips a draw at
/// the rect its widget was given, so a row that runs past the card's border shows up truncated in
/// the buffer and an assertion on the frame passes against the bug. The overflow was real — it
/// pushed the border and the cursor out of the card — and this is what a test has to read.
fn asking_rows(
    a: &crate::tui::app::Asking,
    inner: usize,
    first: usize,
    shown: usize,
) -> Vec<Line<'static>> {
    let rows = a.rows();
    let mut lines = vec![
        Line::from(Span::styled(
            truncate(&a.asked.question, inner),
            Style::default().add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
    ];
    for n in first..(first + shown).min(rows) {
        let is_option = n < a.asked.options.len();
        let at = n == a.at;
        let lead = if at {
            Span::styled("  › ", Style::default().fg(ACCENT))
        } else {
            Span::raw("    ")
        };
        let style = if at {
            Style::default().add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(DIM)
        };
        if is_option {
            let o = &a.asked.options[n];
            // The tick is what a `multi` question toggles; a single answer has none, because a box
            // that can never be filled is a lie about how the question works.
            let tick = if a.asked.multi {
                if a.chosen[n] {
                    "[x] "
                } else {
                    "[ ] "
                }
            } else {
                ""
            };
            // `#3052`: the option's label was pushed whole and the description was cut to
            // `inner - 12` regardless of how much the label had already spent, so a long label ran
            // past the box's border and a long description did too. `fitting` is the one helper
            // that bills what it draws, and it is what the picker and the readout already use.
            let mut pairs = vec![
                (lead.content.to_string(), lead.style),
                (format!("{}. ", n + 1), Style::default().fg(ACCENT)),
                (format!("{tick}{}", o.label), style),
            ];
            if let Some(description) = &o.description {
                pairs.push((format!("  {description}"), Style::default().fg(FAINT)));
            }
            lines.push(fitting(pairs, inner));
        } else if Some(n) == a.done_row() {
            lines.push(fitting(
                vec![
                    (lead.content.to_string(), lead.style),
                    ("done — send what is ticked".into(), style),
                ],
                inner,
            ));
        } else {
            // The decline row, and the typed line when it is open: they are the same row, because a
            // person who wants to say something else and a person who wants to say nothing are one
            // keypress apart.
            let prompt = "type your answer: ";
            match &a.text {
                // `#3052`: the typed text was drawn whole and pushed the accent cursor past the
                // border as soon as the answer was longer than the box — `inner` less the lead,
                // the label and the cursor's own one cell is what is left for the words.
                Some(text) if at => {
                    let room = inner
                        .saturating_sub(UnicodeWidthStr::width(lead.content.as_ref()))
                        .saturating_sub(UnicodeWidthStr::width(prompt))
                        .saturating_sub(1);
                    let chars: Vec<char> = text.chars().collect();
                    let (start, _) = prompt_window(&chars, chars.len(), room);
                    let tail: String = chars[start..].iter().collect();
                    lines.push(Line::from(vec![
                        lead,
                        Span::styled(prompt, Style::default().fg(WARN)),
                        Span::styled(tail, Style::default()),
                        Span::styled("▏", Style::default().fg(ACCENT)),
                    ]));
                }
                _ => lines.push(fitting(
                    vec![
                        (lead.content.to_string(), lead.style),
                        ("decline".into(), style),
                    ],
                    inner,
                )),
            }
        }
    }
    if a.text.is_some() && a.at != a.decline_row() {
        // The line is open and the cursor is elsewhere: say what is being typed.
        lines.push(Line::from(Span::styled(
            truncate(
                &format!("type your answer: {}", a.text.clone().unwrap_or_default()),
                inner,
            ),
            Style::default().fg(WARN),
        )));
    }
    lines
}

/// `#714`: the model's question, in the approval's shape and the approval's frame.
///
/// Numbered rows, `e` for a line of your own, escape to decline with the cursor already resting
/// there. The frame is ten rows tall, so a nine-option question is shown as a window around the
/// cursor rather than a box that pushes the decline row off the bottom — the same lesson `#609`
/// taught the approval.
fn asking(f: &mut Frame, area: Rect, a: &crate::tui::app::Asking) -> Rect {
    let w = (area.width as f32 * 0.7) as u16;
    let inner = w.saturating_sub(2) as usize;
    let rows = a.rows();
    // Two borders, the question, a blank, the rows, a blank and one line of keys. Whatever is left
    // is the window the rows get.
    //
    // `#3034`: a typed answer drawn *above* the decline row costs one row of its own, and the
    // height never charged for it — so the box overflowed by exactly that line and clipped the key
    // hint off the bottom. It is charged here, and clamped to the region.
    let extra = u16::from(a.text.is_some() && a.at != a.decline_row());
    let chrome = 6u16 + extra;
    let room = area.height.saturating_sub(chrome).max(1); // rows that fit
    let shown = (rows as u16).min(room) as usize;
    let h = (chrome + shown as u16).min(area.height);
    let x = area.x + (area.width.saturating_sub(w)) / 2;
    let y = area.y + (area.height.saturating_sub(h)) / 2;
    let rect = Rect {
        x,
        y,
        width: w,
        height: h,
    };
    f.render_widget(Clear, rect);

    // The window follows the cursor: the row it is on is always drawn.
    let first = if a.at >= shown {
        (a.at + 1).saturating_sub(shown)
    } else {
        0
    };
    let mut lines = asking_rows(a, inner, first, shown);
    lines.push(Line::from(""));
    // The keys line is the one row of the frame that may be cut, and a cut key line is a key
    // nobody knows about: the short form says the same thing without the row that is printed on
    // every option anyway.
    //
    // `#3058`: the verb follows the row the cursor is on. `enter` ticks an option of a multi
    // question, sends the `done` row, declines on the decline row, and answers a single-choice one
    // — printing `enter tick` on all four was the box offering a key that does something else. And
    // while a typed answer is open the card is in a different mode altogether: `esc` goes back to
    // the options (`a.text = None`) rather than declining, so the line says `esc back` and names no
    // movement, because `↑↓` does nothing there.
    let (full, short) = if a.text.is_some() {
        ("enter send · esc back", "enter send · esc back")
    } else if a.asked.multi && a.at == a.decline_row() {
        (
            "↑↓ move · 1-9 jump · enter decline · e type · esc decline",
            "↑↓ · enter decline · e type · esc",
        )
    } else if a.asked.multi && Some(a.at) == a.done_row() {
        (
            "↑↓ move · 1-9 jump · enter send · e type · esc decline",
            "↑↓ · enter send · e type · esc",
        )
    } else if a.asked.multi {
        (
            "↑↓ move · 1-9 jump · enter tick · e type · esc decline",
            "↑↓ · enter tick · e type · esc",
        )
    } else {
        (
            "↑↓ move · 1-9 jump · enter answer · e type · esc decline",
            "↑↓ · enter answer · e type · esc",
        )
    };
    let hint = if UnicodeWidthStr::width(full) <= inner {
        full
    } else {
        short
    };
    lines.push(Line::from(Span::styled(hint, Style::default().fg(FAINT))));
    let block = Box_::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(ACCENT))
        .title(Span::styled(" question ", Style::default().fg(ACCENT)));
    f.render_widget(Paragraph::new(Text::from(lines)).block(block), rect);
    rect
}

/// `#2407`: the masked secret prompt — the typed line is dots, never the characters.
/// The ten-cell label and the one-cell cursor the dot budget has to leave room for (`#3032`).
const LABEL: &str = "password: ";
const CURSOR: &str = "\u{258f}";
/// The secret prompt's key hint, long and short (`#3032`).
const SECRET_HINT_FULL: &str = "type the secret · enter send · esc decline · it is never saved";
const SECRET_HINT_SHORT: &str = "enter send · esc decline · never saved";

fn secret_prompt(f: &mut Frame, area: Rect, s: &crate::tui::app::SecretPrompt) -> Rect {
    let w = (area.width as f32 * 0.7) as u16;
    let inner = w.saturating_sub(2) as usize;
    // `#3032`: the height was a hand-counted `6` for five content rows under two borders, so the
    // key hint — the line that says the secret is never saved — was clipped off every time. The
    // rect comes from the lines asked for, plus the two borders (`modal_rect`).
    let label_room = UnicodeWidthStr::width(LABEL);
    let cursor_room = UnicodeWidthStr::width(CURSOR);
    // `#3032`: the dots were capped at `inner - 2` and ignored the ten-cell label and the cursor,
    // so a long password ran past the box and took the cursor off the end of the row.
    let dot_room = inner.saturating_sub(label_room).saturating_sub(cursor_room);
    let masked: String = "\u{2022}".repeat(s.text.chars().count().min(dot_room));
    let mut lines = vec![
        Line::from(Span::styled(
            truncate(&s.asked.summary(), inner),
            Style::default().add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        Line::from(vec![
            Span::styled(LABEL, Style::default().fg(WARN)),
            Span::styled(masked, Style::default()),
            Span::styled(CURSOR, Style::default().fg(ACCENT)),
        ]),
        Line::from(""),
    ];
    // `#3032`: this sentence is 62 cells and the box is 54 wide at eighty columns, so it wrapped
    // onto a second row and was cut anyway. Short form first, then cut — the same shape the
    // approval card's hint took.
    lines.push(Line::from(Span::styled(
        truncate(hint_for(inner, SECRET_HINT_FULL, SECRET_HINT_SHORT), inner),
        Style::default().fg(FAINT),
    )));
    let rect = modal_rect(area, w, lines.len());
    f.render_widget(Clear, rect);
    let block = Box_::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(ACCENT))
        .title(Span::styled(" secret ", Style::default().fg(ACCENT)));
    f.render_widget(Paragraph::new(Text::from(lines)).block(block), rect);
    rect
}

/// Where a modal sits and how tall it is: the rows it asked for under two borders (`#3032`).
///
/// Every modal used to carry its own hand-counted `h = 6` / `h = 8`, and two of them were off by
/// one — the footer went and nobody saw it, because the tests that covered those boxes only
/// looked for a word the body happened to contain too. Counting what is drawn cannot drift from
/// what is drawn.
fn modal_rect(area: Rect, w: u16, content_rows: usize) -> Rect {
    let h = (content_rows as u16).saturating_add(2).min(area.height);
    Rect {
        x: area.x + (area.width.saturating_sub(w)) / 2,
        y: area.y + (area.height.saturating_sub(h)) / 2,
        width: w,
        height: h,
    }
}

/// The longest of these that fits `inner` cells (`#3032`).
///
/// A hint that wraps is a hint whose last line is cut; a modal footer has to be one row, so it
/// says the shorter thing rather than wrapping the longer one.
fn hint_for<'a>(inner: usize, long: &'a str, short: &'a str) -> &'a str {
    if UnicodeWidthStr::width(long) <= inner {
        long
    } else {
        short
    }
}

/// The rows an approval card gives its summary (`#2917`): the command wrapped to the card's inner
/// width, bounded by the rows the frame can spare.
///
/// `#609` cut it to one line because the card is drawn in the live region and a command that
/// wrapped pushed `Deny` — the only safe answer — off the bottom of the box. Cutting it at one
/// line spent the same height on a decision made from a command's first seventy characters: the
/// trailing flags, the path, the redirect were exactly what the ellipsis hid. So the card grows
/// as far as the frame allows (the live region is thirteen rows, the card's chrome is ten at
/// three answers) and says how much is still not shown when the bound bites.
fn approval_summary(summary: &str, inner: usize, cap: usize) -> Vec<String> {
    let cap = cap.max(1);
    let wrapped = wrap(&one_line(summary), inner.max(1));
    if wrapped.len() <= cap {
        return wrapped;
    }
    // The last row is the count of what did not fit, so one row fewer of the command is shown.
    let hidden = wrapped.len() - cap + 1;
    let mut shown: Vec<String> = wrapped.into_iter().take(cap - 1).collect();
    // `#3060`: one row left over read as "1 more lines".
    shown.push(truncate(
        &format!(
            "… {hidden} more {}",
            if hidden == 1 { "line" } else { "lines" }
        ),
        inner,
    ));
    shown
}

fn approval(f: &mut Frame, area: Rect, tool: &str, summary: &str, choice: Choice) -> Rect {
    let w = (area.width as f32 * 0.7) as u16;
    let inner = w.saturating_sub(2) as usize;
    // The rows the card spends on everything but the summary: two borders, the title, one row per
    // answer and the key hint — `6 + answers` — plus the two blank rows it breathes with, which is
    // the `7 + answers` the card shipped with when the summary was one line (`#609`).
    //
    // `#2996`: the fourth answer costs a row, and a card that spent it *and* its breathing room
    // reached the composer row the person reads the keys on (`#3051`) — at `LIVE_HEIGHT` the card
    // was eleven rows in a thirteen-row region and its bottom edge cut the composer row in half.
    // So: the two blank rows are the rows that give way first, when the padded card would no longer
    // leave the composer and the read-out their own. The frame is still the ceiling (`#2917`: a
    // long command is what the decision is made on, and the card grows for it), and the answers,
    // the keys and the summary's own rows are never what is spent.
    let room = (area.height as usize).saturating_sub(2);
    let answers = Choice::ALL.len();
    let padded = 7 + answers;
    let tight = 5 + answers;
    let spaced = room > padded;
    let chrome = if spaced { padded } else { tight };
    // One summary row is always shown; every row the frame can spare above the chrome is another.
    let cap = (area.height as usize).saturating_sub(chrome) + 1;
    let summary_rows = approval_summary(summary, inner, cap);
    let h = (chrome + summary_rows.len().saturating_sub(1)).min(area.height as usize) as u16;
    let x = area.x + (area.width.saturating_sub(w)) / 2;
    let y = area.y + (area.height.saturating_sub(h)) / 2;
    let rect = Rect {
        x,
        y,
        width: w,
        height: h,
    };
    f.render_widget(Clear, rect);
    // `#2080`: the title, every label and the key hint are one row each, for the reason above.
    // They were drawn whole and wrapped, so a long tool name, a wide one, or a terminal narrow
    // enough that the hint is wider than the card pushed `Deny` off the bottom just as a long
    // summary did. The summary is the one thing that is allowed to wrap (`#2917`), because it is
    // the text the decision is made on.
    // `Allow ` and `?` are seven cells of the title row; `  › ` and `    ` are four of every label.
    let title_room = inner.saturating_sub(7);
    let label_room = inner.saturating_sub(4);
    let mut lines = vec![Line::from(vec![
        Span::styled("Allow ", Style::default().fg(DIM)),
        Span::styled(
            truncate(tool, title_room),
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        ),
        Span::styled("?", Style::default().fg(DIM)),
    ])];
    for row in &summary_rows {
        lines.push(Line::from(Span::styled(row.clone(), Style::default())));
    }
    // `#2996`: the two blank rows go first when the band is too short for the padded card — the
    // answers and the keys are what a decision is made on, and this is what makes `tight` above
    // honest rather than a number that promised two rows it still drew.
    if spaced {
        lines.push(Line::from(""));
    }
    for option in Choice::ALL {
        let label = truncate(&option.label(tool), label_room);
        lines.push(if option == choice {
            Line::from(vec![
                Span::styled("  › ", Style::default().fg(ACCENT)),
                Span::styled(label, Style::default().add_modifier(Modifier::BOLD)),
            ])
        } else {
            Line::from(Span::styled(
                format!("    {label}"),
                Style::default().fg(DIM),
            ))
        });
    }
    // `#2996`: the second blank goes with the first when the card is tight.
    if spaced {
        lines.push(Line::from(""));
    }
    // `#2918`: the digits are bound to the answers in the order they are drawn and `y`/`n` to the
    // two ends of them (`act()`, the Approval overlay) — the footer named neither, and the composer row below named
    // only `y / n`. The short form is the one the card has always drawn; the full one is the same
    // line with the digits and the letters that do the same job. A key the card never printed is a
    // key nobody knows about, and this card answers a call that can delete files.
    // The short form keeps `enter confirm` and `esc deny` — they are the two words a card this
    // narrow has always printed, and a test pins both — and gives up the `y/n` spelling the
    // composer row right under it prints anyway.
    let full = "↑↓ move · enter confirm · 1-4 y/n · esc deny";
    let short = "↑↓ · enter confirm · 1-4 · esc deny";
    let hint = if UnicodeWidthStr::width(full) <= inner {
        full
    } else {
        short
    };
    lines.push(Line::from(Span::styled(
        truncate(hint, inner),
        Style::default().fg(FAINT),
    )));
    let text = Text::from(lines);
    let block = Box_::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(WARN))
        .title(Span::styled(" approval ", Style::default().fg(WARN)));
    f.render_widget(
        Paragraph::new(text)
            .block(block)
            .wrap(Wrap { trim: false })
            .alignment(Alignment::Left),
        rect,
    );
    rect
}

/// `#1462`: `/new` asking before it files the conversation.
///
/// The approval panel's shape, and for the same reason: a keystroke is about to do something that
/// cannot be taken back, so it is put to the person once, with the cursor resting on the answer
/// that changes nothing. `esc` is that same answer.
fn new_session(f: &mut Frame, area: Rect, card: &NewConfirm) -> Rect {
    let w = (area.width as f32 * 0.7) as u16;
    // `#3033`: the height was a hand-counted `8` for nine rows — the comment above it enumerated
    // all nine — so the key hint footer was clipped off at every size, and `.wrap()` could push
    // it off a narrow pane even after the count was right.
    let inner = w.saturating_sub(2) as usize;
    // One line, cut to the inner width, like the approval's summary: the frame is drawn in a
    // region that cannot grow, and a wrapped sentence pushes the second answer off the bottom.
    let mut lines = vec![
        Line::from(vec![
            Span::styled(
                "Start a new session",
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            ),
            Span::styled("?", Style::default().fg(DIM)),
        ]),
        Line::from(Span::styled(
            truncate(
                "this files the conversation you are reading — /resume reaches it again",
                w.saturating_sub(2) as usize,
            ),
            Style::default(),
        )),
        Line::from(""),
    ];
    for (start, label) in [(true, "start a new session"), (false, "cancel")] {
        lines.push(if card.start == start {
            Line::from(vec![
                Span::styled("  › ", Style::default().fg(ACCENT)),
                Span::styled(label, Style::default().add_modifier(Modifier::BOLD)),
            ])
        } else {
            Line::from(Span::styled(
                format!("    {label}"),
                Style::default().fg(DIM),
            ))
        });
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        truncate(
            hint_for(
                inner,
                "↑↓ move · enter confirm · esc cancel",
                "↑↓ · enter · esc cancel",
            ),
            inner,
        ),
        Style::default().fg(FAINT),
    )));
    let rect = modal_rect(area, w, lines.len());
    f.render_widget(Clear, rect);
    let block = Box_::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(ACCENT))
        .title(Span::styled(" new session ", Style::default().fg(ACCENT)));
    f.render_widget(
        Paragraph::new(Text::from(lines))
            .block(block)
            .wrap(Wrap { trim: false })
            .alignment(Alignment::Left),
        rect,
    );
    rect
}

// ---- text helpers ---------------------------------------------------------------

/// Collapse whitespace so a value can sit on one line.
fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Where to start showing a `room`-cell-wide input line, and how many cells lie between that start
/// and the cursor: `(first char, cells before the cursor)`.
///
/// In cells, because a wide character is one `char` and two columns (`#409`). The tail is kept
/// rather than the head, so the cursor is always visible; one cell is reserved for the character
/// under it.
///
/// Walked a cluster at a time (`#1556`): `👩‍🔬` is six `char`s and two columns, so counting `char`s
/// under-filled the window and could leave `first` between the join and the glyph it joins — half a
/// glyph drawn at the left edge.
fn prompt_window(chars: &[char], cursor: usize, room: usize) -> (usize, usize) {
    let cursor = cursor.min(chars.len());
    let tail = room.saturating_sub(1);
    // Each cluster's first `char` and its cells: the window can only start on one of these.
    let text: String = chars[..cursor].iter().collect();
    let mut clusters: Vec<(usize, usize)> = Vec::new();
    let mut at = 0usize;
    for cluster in text.graphemes(true) {
        clusters.push((at, UnicodeWidthStr::width(cluster)));
        at += cluster.chars().count();
    }
    let mut cells = 0;
    let mut first = cursor;
    for &(start, w) in clusters.iter().rev() {
        if cells + w > tail {
            break;
        }
        cells += w;
        first = start;
    }
    (first, cells)
}

/// The longest prefix of `s` that fits in `width` cells, and the rest.
///
/// Cut on a cluster boundary (`#1413`): half of a `👩‍🔬` is not a glyph the terminal can draw, so a
/// cut between the join and the glyph it joins would leave a mojibake prefix under the ellipsis.
pub(crate) fn split_at_cells(s: &str, width: usize) -> (String, String) {
    let mut used = 0;
    for (at, cluster) in s.grapheme_indices(true) {
        let w = UnicodeWidthStr::width(cluster);
        if used + w > width {
            return (s[..at].to_string(), s[at..].to_string());
        }
        used += w;
    }
    (s.to_string(), String::new())
}

/// The cells a run of spans takes on the row — what a terminal draws in, so the unit every budget
/// on a one-line surface is spent in (`#1466`, `#1975`).
fn cells_of_spans(spans: &[Span<'_>]) -> usize {
    spans
        .iter()
        .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
        .sum()
}

/// Cut to `width` terminal cells with an ellipsis, on a character boundary.
fn truncate(s: &str, width: usize) -> String {
    if unicode_width::UnicodeWidthStr::width(s) <= width {
        return s.to_string();
    }
    let keep = width.saturating_sub(1);
    let (head, _) = split_at_cells(s, keep);
    head + "…"
}

/// Word-wrap to `width`, honouring existing newlines and cutting words that are longer
/// than a line rather than letting them overflow.
pub fn wrap(text: &str, width: usize) -> Vec<String> {
    wrap_spans(text, width).0
}

/// The wrapped lines of `text`, and the character offset in `text` where each one starts (`#837`).
///
/// The hand-over cut needs a *position*, not a count of characters guessed from the width — a guess
/// that is short leaves the window overflowing and one that is long prints the tail of the answer
/// before its middle. Sharing the walk with [`wrap`] is what keeps the two from disagreeing by a
/// word, which would print one line twice and drop the next.
fn wrap_spans(text: &str, width: usize) -> (Vec<String>, Vec<usize>) {
    let width = width.max(1);
    let mut out = Vec::new();
    let mut starts = Vec::new();
    // Where the paragraph being walked begins, in characters of `text`.
    let mut base = 0usize;
    for para in text.split('\n') {
        if para.is_empty() {
            out.push(String::new());
            starts.push(base);
            base += 1; // the newline that ended it
            continue;
        }
        let mut line = String::new();
        // `#870`: the paragraph's own indentation is part of its first line. Split on `' '`, the
        // empty words before an indented code line were skipped by `if !line.is_empty()`, so the
        // first real word started at column 0 and every reply's code came out flattened.
        let indent = para.len() - para.trim_start_matches(' ').len();
        let mut used = indent.min(width);
        line.push_str(&" ".repeat(used));
        // Where in `text` the current output line began, and where the word being read begins.
        let mut line_at = base;
        let mut word_at = base + indent;
        for word in para[indent..].split(' ') {
            // Cells, not chars: a paragraph of CJK wrapped by `chars().count()` came out twice as
            // wide as the pane and was clipped at the right edge (`#409`).
            let w = UnicodeWidthStr::width(word);
            // A line that is only the paragraph's indentation has no word on it yet, so the first
            // word does not get a separating space (`#870`).
            if !line.trim().is_empty() {
                if used + 1 + w <= width {
                    line.push(' ');
                    line.push_str(word);
                    used += 1 + w;
                    word_at += word.chars().count() + 1; // the space and the word
                    continue;
                }
                out.push(std::mem::take(&mut line));
                starts.push(line_at);
                used = 0;
                line_at = word_at;
            }
            // The word fits after whatever is already on the line — the indent, or nothing after
            // a wrap. Measuring `w` alone dropped the indent, so an indented line measured short
            // and overflowed its cells (`#918`).
            if used + w <= width {
                line.push_str(word);
                used += w;
                word_at += word.chars().count() + 1;
                continue;
            }
            // The line holds only the paragraph's indentation and the word does not fit after it:
            // the indent keeps its own row and the word starts fresh, rather than being measured
            // alone and overflowing the indent (`#918`). At this point `used > 0` can only be the
            // indent — a line pushed by the wrap above has `used = 0`.
            if used > 0 {
                out.push(std::mem::take(&mut line));
                starts.push(line_at);
                used = 0;
                line_at = word_at;
                if w <= width {
                    line.push_str(word);
                    used = w;
                    word_at += word.chars().count() + 1;
                    continue;
                }
            }
            // A word longer than the line — a base64 blob, a minified JSON line — is cut where the
            // cells run out, walking it once (`#777`). Measuring and re-copying the remainder on
            // every step made this quadratic, and it runs over the whole transcript every frame.
            //
            // A cluster at a time, not a `char` (`#1555`): `👩‍🔬` is billed as six `char`s and drawn
            // as two columns, so counting `char`s wrapped twice as early and could cut between the
            // join and the glyph it joins.
            let mut start = 0usize;
            let mut piece_at = word_at;
            for (at, cluster) in word.grapheme_indices(true) {
                let cw = UnicodeWidthStr::width(cluster);
                if used > 0 && used + cw > width {
                    out.push(word[start..at].to_string());
                    starts.push(piece_at);
                    piece_at += word[start..at].chars().count();
                    start = at;
                    used = 0;
                }
                used += cw;
            }
            line = word[start..].to_string();
            line_at = piece_at;
            word_at += word.chars().count() + 1;
        }
        if !line.is_empty() {
            out.push(line);
            starts.push(line_at);
        }
        // The newline that ended the paragraph: the next one starts after it.
        base += para.chars().count() + 1;
    }
    (out, starts)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `#901`: a reply is markdown here too. The frame, the language and the token colour all come
    /// from the one parse in core, so the interface and the page cannot draw two different answers.
    #[test]
    fn a_fenced_reply_is_framed_and_coloured_here_too() {
        let text = "Before **bold**.\n```rust\nfn main() {\n    let x = 1;\n}\n```\nAfter.";
        let lines = reply_lines(text, 0, text.chars().count(), 60, "  ");
        let plain: Vec<String> = lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect();
        assert_eq!(plain[0], "  Before bold.");
        assert_eq!(plain[1], "  ┌ rust");
        assert_eq!(plain[2], "  │ fn main() {");
        assert_eq!(plain[5], "  └");
        assert!(
            !plain.join("\n").contains("```"),
            "no fence marker reaches the reader: {plain:?}"
        );
        let spans: Vec<&Span> = lines.iter().flat_map(|l| l.spans.iter()).collect();
        let keyword = spans.iter().find(|s| s.content.as_ref() == "fn").unwrap();
        assert_eq!(
            keyword.style.fg,
            Some(rgb(eclipse_core::palette::CODE_KEYWORD)),
            "a keyword is a keyword, in the palette's colour"
        );
        let name = spans.iter().find(|s| s.content.as_ref() == "main").unwrap();
        assert_eq!(name.style.fg, Some(rgb(eclipse_core::palette::CODE_FUNC)));
    }

    /// The rows drawn and the rows the hand-over counts are one walk: `wrap` is what `tail_chunk`
    /// measures with, so the styled painter has to agree with it row for row — a long unbroken
    /// token and a CJK line included, because those are the two cases the walk special-cases.
    #[test]
    fn styled_rows_agree_with_the_plain_walk() {
        for (text, width) in [
            ("one two three four five six", 12usize),
            ("   indented line that has to wrap at some point", 18),
            ("averylongunbrokentoken that has to be cut", 10),
            ("日本語のテキストがここにあります", 8),
            ("plain", 40),
        ] {
            let line = md::parse(text).remove(0);
            let rows: Vec<String> = styled_rows(&line.spans, width)
                .into_iter()
                .map(|row| row.into_iter().map(|(t, _)| t).collect::<String>())
                .collect();
            assert_eq!(rows, wrap(text, width), "{text:?} at width {width}");
        }
    }

    /// `#2746`: the interface knows its width, so a table is a table — every row's cells padded to
    /// the widest cell of its column, so a column's edge lands on the same x on every row.
    #[test]
    fn a_table_in_the_transcript_aligns_its_columns_to_a_common_width() {
        let text =
            "| reply | why |\n|---|---|\n| short | a long answer here |\n| much longer | x |";
        let lines = reply_fragment(text, 0, 60);
        let rows: Vec<String> = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert_eq!(rows.len(), 3, "the delimiter row is spent: {rows:?}");
        // The indent is two spaces on every row (the margin), so the pipe's offset within the row
        // is the column width — and it must be the same on all three rows.
        let pipes: Vec<usize> = rows
            .iter()
            .map(|r| r.find('│').expect("every row carries its separator"))
            .collect();
        assert_eq!(
            pipes,
            vec![pipes[0]; 3],
            "the cells of one table are not a common width: {rows:?}"
        );
        // `much longer` is the widest first-column cell at 11 cells, so the pipe sits 3 off the
        // margin + 11 + 1: `  much longer │`.
        assert_eq!(rows[2].trim_start(), "much longer │ x", "{rows:?}");
        assert_eq!(
            rows[1].trim_start(),
            "short       │ a long answer here",
            "{rows:?}"
        );

        // A table wider than the pane keeps the row the parse wrote: padding past the width would
        // make the terminal re-wrap it wherever it liked.
        let narrow = reply_fragment(text, 0, 12);
        let row: String = narrow[1].spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(
            !row.trim_start().contains("  │"),
            "a table wider than the pane is not padded: {row:?}"
        );
    }

    /// `#918`: a fence from the "show me a code snippet" prompt — wide (two-cell) emoji and the
    /// `print(probe(ep))` / `... as r:` lines. Every row must fit its width in CELLS; if the wrap
    /// measured characters, a row of wide glyphs would overflow and the terminal would wrap the
    /// overflow itself, leaving a fragment (the lone `)` the issue saw) on its own line.
    #[test]
    fn a_fence_with_wide_characters_wraps_on_cells() {
        let text = "```python\nimport urllib.request\n\ndef probe(ep):\n    print(probe(ep))\n\nfor ep in ['a', 'b']:\n    with urllib.request.urlopen(ep, timeout=2) as r:\n        print(ep, '\u{2705}')\n    print(ep, '\u{274c}')\n```";
        for width in (12usize..=100).step_by(2) {
            let lines = reply_fragment(text, 0, width);
            for line in &lines {
                let cells: usize = line
                    .spans
                    .iter()
                    .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
                    .sum();
                let row: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
                assert!(
                    cells <= width,
                    "width {width}: row is {cells} cells (overflows, terminal re-wraps it): {row:?}"
                );
            }
        }
    }

    /// A chunk that begins inside a fence is still drawn as code: the parse starts at the top of the
    /// reply and only the reporting is sliced, which is what keeps a streamed answer identical to
    /// the same answer replayed.
    #[test]
    fn a_handed_over_chunk_inside_a_fence_is_still_code() {
        let text = "head\n```python\nx = 1\ny = 2\n```";
        let from = "head\n```python\n".chars().count();
        let lines = reply_lines(text, from, text.chars().count(), 40, "  ");
        let plain: Vec<String> = lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect();
        assert_eq!(plain[0], "  │ x = 1");
        assert_eq!(plain[2], "  └");
    }

    /// `#2353`: the final flush of a handed-over answer sliced the text at the hand-over offset and
    /// parsed the slice from `0`, so a seam inside a fence lost its `│ ` gutter, drew the closer as
    /// an opener, and painted the prose after it as code. The remainder is parsed from the top of
    /// the reply and only the reporting is sliced.
    #[test]
    fn the_final_flush_of_a_handed_over_answer_keeps_a_fence_open_across_the_seam() {
        let text = "head\n```python\nx = 1\ny = 2\n```\nafter\n";
        let from = "head\n```python\nx = 1\n".chars().count();
        let lines = reply_fragment(text, from, 40);
        let plain: Vec<String> = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert_eq!(
            plain[0], "  │ y = 2",
            "the seam keeps its gutter: {plain:?}"
        );
        assert_eq!(
            plain[1], "  └",
            "the closer stays a closer, not an opener: {plain:?}"
        );
        assert_eq!(
            plain[2].trim(),
            "after",
            "the prose after the fence is prose: {plain:?}"
        );
    }

    /// `#870`: indented code in a reply keeps its indentation. Splitting the paragraph on `' '`
    /// skipped the empty words before an indented line, so every reply's code came out flattened
    /// and copying the terminal gave broken code.
    #[test]
    fn wrapped_lines_keep_their_leading_indentation() {
        let out = wrap("fn main() {\n    return 1;\n}", 40);
        assert_eq!(out[0], "fn main() {");
        assert_eq!(
            out[1], "    return 1;",
            "the four spaces are part of the line: {out:?}"
        );
        assert_eq!(out[2], "}");
    }

    /// `#870`: a line-aligned streaming chunk ends with `\n`, and `wrap` read that as an extra empty
    /// paragraph — a blank line at every seam, double-spacing the answer as it streamed.
    #[test]
    fn a_chunk_that_ends_on_a_line_break_does_not_print_a_blank_line() {
        let lines = reply_fragment("one\ntwo\n", 0, 40);
        let text: Vec<String> = lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.to_string())
                    .collect::<String>()
            })
            .collect();
        assert_eq!(text.len(), 2, "two lines, no phantom third: {text:?}");
        assert_eq!(text[1].trim(), "two");
    }

    /// `#1462`: the modal has to *show* both answers, and the mark has to be on the one that files
    /// nothing — a confirm nobody can see the cursor on is the slip it was added to stop.
    #[test]
    fn the_new_session_modal_draws_both_answers_with_the_cursor_on_cancel() {
        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        app.session = Some("s1".into());
        app.confirm_new = Some(NewConfirm::new());
        let rows = frame_of(&app, 80, 24);
        let screen = rows.join("\n");
        assert!(screen.contains("new session"), "{screen}");
        assert!(
            screen.contains("this files"),
            "it says what it does:\n{screen}"
        );
        let row = |needle: &str| {
            rows.iter()
                .find(|r| r.contains(needle))
                .unwrap_or_else(|| panic!("no {needle:?} row:\n{screen}"))
        };
        assert!(
            row("cancel").contains('›'),
            "the cursor is not on cancel:\n{screen}"
        );
        assert!(
            !row("start a new session").contains('›'),
            "the cursor is on the answer that files the transcript:\n{screen}"
        );

        // Moved down, the mark follows — the same frame, the other answer.
        app.confirm_new = Some(NewConfirm {
            start: true,
            answered: false,
        });
        let rows = frame_of(&app, 80, 24);
        let screen = rows.join("\n");
        assert!(
            screen.contains("› start a new session"),
            "the mark did not move:\n{screen}"
        );
    }

    /// `#837`: a turn that streams taller than the window used to be cropped to its last lines for
    /// the whole run — the screen did not move, the head of the answer was unreachable, and then the
    /// finished block arrived in one jump. The front of the answer is handed to the scrollback as it
    /// grows, and the window keeps the rest.
    #[test]
    fn a_streaming_answer_hands_its_head_over_as_it_outgrows_the_window() {
        let mut a = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        a.blocks.clear();
        a.blocks.push(Block::User("write me a long one".into()));
        let text = (0..40)
            .map(|i| format!("line {i} of an answer that is longer than the window"))
            .collect::<Vec<_>>()
            .join("\n");
        a.blocks.push(Block::Reply {
            text: text.clone(),
            done: false,
        });
        a.printed = 1;

        let keep = live_keep(&a, 80, crate::tui::LIVE_HEIGHT as usize);
        let (next, chunk) = tail_chunk(&a, &text, 0, 80, keep).expect("the head has to leave");
        let chunk_text = text_of(&chunk);
        assert!(
            chunk_text.contains("eclipse"),
            "the first chunk carries the name the block would otherwise never get: {chunk_text}"
        );
        assert!(
            chunk_text.contains("line 0 "),
            "and it starts at the head: {chunk_text}"
        );
        assert!(!chunk_text.contains("line 39 "), "not the tail");

        // What the printer does with it: the count moves, the head is marked as gone.
        a.tail_chars = next;
        a.tail_header = true;
        let window = build_lines_from(&a.blocks, a.printed, &a, 80, 24);
        let shown = text_of(&window);
        assert!(
            !shown.contains("eclipse"),
            "the name is in the scrollback, not drawn again: {shown}"
        );
        assert!(
            !shown.contains("line 0 of"),
            "the head is above the window, not repeated in it: {shown}"
        );
        assert!(
            wrap(&reply_rest(&text, a.tail_chars), 78).len() <= keep,
            "what is left fits the window"
        );
    }

    /// The other half: an answer that fits is never handed over. Printing part of a short reply and
    /// then the whole block would be two copies of it.
    #[test]
    fn an_answer_that_fits_the_window_is_not_handed_over() {
        let mut a = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        a.blocks.clear();
        a.blocks.push(Block::User("q".into()));
        a.blocks.push(Block::Reply {
            text: "two\nlines".into(),
            done: false,
        });
        a.printed = 1;
        assert!(tail_chunk(
            &a,
            "two\nlines",
            0,
            80,
            live_keep(&a, 80, crate::tui::LIVE_HEIGHT as usize)
        )
        .is_none());
    }

    /// What the printer hands over, frame after frame, is the answer exactly once: the offsets only
    /// move forward, and what is left at the end is what the window shows — nothing printed twice,
    /// nothing skipped (`#837`).
    #[test]
    fn the_hand_over_walks_the_answer_once() {
        let mut a = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        a.blocks.clear();
        a.blocks.push(Block::Reply {
            text: String::new(),
            done: false,
        });
        let text = (0..200)
            .map(|i| format!("paragraph {i}: a line of an answer long enough to need handing over"))
            .collect::<Vec<_>>()
            .join("\n");
        let total = text.chars().count();
        let keep = 9;

        let mut from = 0usize;
        let mut frames = 0;
        while let Some((next, _)) = tail_chunk(&a, &text, from, 80, keep) {
            assert!(next > from, "the offset moves forward");
            assert!(next < total, "a chunk is never the whole answer");
            from = next;
            frames += 1;
            assert!(frames < 200, "it converges");
        }
        assert!(from > 0, "a long answer is handed over at all");
        assert_eq!(
            text.chars().skip(from).collect::<String>(),
            reply_rest(&text, from),
            "the window starts where the last chunk ended"
        );
        assert!(
            wrap(&reply_rest(&text, from), 78).len() <= keep,
            "and what is left fits"
        );
    }

    /// The cut lands on whitespace, so no word is split across the scrollback and the window: a
    /// terminal cannot be asked to glue the two halves back together.
    #[test]
    fn the_hand_over_cuts_at_a_word_boundary() {
        let mut a = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        a.blocks.clear();
        a.blocks.push(Block::Reply {
            text: String::new(),
            done: false,
        });
        let text = "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda".repeat(12);
        let (next, _) = tail_chunk(&a, &text, 0, 40, 4).expect("it leaves");
        let cut: Vec<char> = text.chars().collect();
        assert!(
            cut[next - 1].is_whitespace(),
            "the chunk ends after a separator, not inside a word: {:?}",
            &cut[next.saturating_sub(8)..next]
        );
        assert!(next > 0);
    }

    /// `#2909`: a streaming reply keeps its whole window of lines. `tail_chunk` counts the rows the
    /// reply's *text* wraps to, but an unfinished block also draws a `▌` cursor line and the blank
    /// line that closes it, and all of them come out of the same pane. Counting only text left the
    /// block one row taller than the pane, and `transcript()` keeps its window by dropping the
    /// *top* rows — so a line vanished from the middle of what was on screen (`LINE02` between
    /// `LINE01` and `LINE04`) until the next hand-over moved the seam past it. Every line the
    /// reply has produced is in the scrollback or on screen, and none is doubled.
    #[test]
    fn a_streaming_reply_never_drops_a_line_out_of_its_own_window() {
        let words = [
            "alpha", "beta", "gamma", "delta", "epsilon", "zeta", "eta", "theta", "iota", "kappa",
            "lambda", "mu",
        ];
        let mut text = String::new();
        for i in 1..=30 {
            let body: Vec<&str> = (0..12).map(|j| words[(i + j) % words.len()]).collect();
            text.push_str(&format!("LINE{i:02} : {}\n", body.join(" ")));
        }
        let total = text.chars().count();

        let mut a = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        a.blocks.clear();
        a.blocks.push(Block::User("write lines".into()));
        a.blocks.push(Block::Reply {
            text: String::new(),
            done: false,
        });
        a.printed = 1;

        // The terminal `transcript()` is given, worked out the way `draw` does it.
        let width = 110usize;
        let live_rows = crate::tui::LIVE_HEIGHT as usize;
        let keep = live_keep(&a, width, live_rows);
        let area_h = live_rows
            .saturating_sub(usize::from(a.update.is_some()))
            .saturating_sub(panel_lines(&a, width, panel_budget(live_rows as u16)).len())
            .saturating_sub(1) // rule
            .saturating_sub(prompt_height(&a.input, width as u16, live_rows as u16) as usize)
            .saturating_sub(1); // readout

        let rows_of = |lines: &[Line<'static>]| -> Vec<String> {
            lines
                .iter()
                .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
                .collect()
        };
        let numbers = |rows: &[String]| -> Vec<usize> {
            rows.iter()
                .filter_map(|r| {
                    r.find("LINE")
                        .and_then(|i| r.get(i + 4..i + 6))
                        .and_then(|d| d.parse::<usize>().ok())
                })
                .collect()
        };

        let mut printed: Vec<String> = Vec::new();
        for cut in 1..=total {
            let head: String = text.chars().take(cut).collect();
            if let Some(Block::Reply { text: t, .. }) = a.blocks.get_mut(1) {
                *t = head.clone();
            }
            if let Some((next, chunk)) = tail_chunk(&a, &head, a.tail_chars, width, keep) {
                a.tail_chars = next;
                a.tail_header = true;
                printed.extend(rows_of(&chunk));
            }
            // What `transcript()` does with the same `area_h`: keep the last `area_h` rows.
            let rest = build_lines_from(&a.blocks, a.printed, &a, width, area_h);
            let total_rows = rest.len();
            let shown = if total_rows > area_h {
                rows_of(&rest[total_rows - area_h..])
            } else {
                rows_of(&rest)
            };
            let mut all = printed.clone();
            all.extend(shown);
            let seen = numbers(&all);
            if seen.len() >= 3 {
                let low = *seen.iter().min().unwrap();
                let high = *seen.iter().max().unwrap();
                let missing: Vec<usize> = (low..=high).filter(|n| !seen.contains(n)).collect();
                assert!(
                    missing.is_empty(),
                    "at cut {cut}: line(s) {missing:?} are in neither the scrollback nor the \
                     window (area_h {area_h}, keep {keep}, block {total_rows} rows): {:?}",
                    all.iter()
                        .filter(|r| r.contains("LINE"))
                        .map(|r| r.chars().take(60).collect::<String>())
                        .collect::<Vec<_>>()
                );
            }
        }
        // And the whole reply did reach the page: nothing was lost, only moved.
        let tail: Vec<usize> = numbers(&printed).into_iter().collect();
        assert!(
            tail.windows(2).all(|w| w[0] < w[1]),
            "the scrollback got the lines in order, once each: {tail:?}"
        );
    }

    /// `#2905`: a streaming hand-over never cuts a table in two. A table's column widths belong to
    /// the whole table (`#2746`), so a cut inside one pads the head row against itself and the body
    /// rows against themselves: the ` │ ` lands at one x above the seam and another below it, which
    /// is the ragged table the audit measured (`7/14` over `13/20`). The cut steps past the table
    /// it would have split, and the two halves are one table again.
    #[test]
    fn a_streaming_hand_over_does_not_cut_a_table_in_two() {
        let mut a = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        a.blocks.clear();
        a.blocks.push(Block::Reply {
            text: String::new(),
            done: false,
        });
        // A table with a paragraph under it long enough that the natural cut — the row the window
        // starts at, chosen by `wrap_spans` — lands in the middle of the table.
        let filler = (0..6)
            .map(|i| format!("filler line {i} of a reply long enough to be handed over"))
            .collect::<Vec<_>>()
            .join("\n");
        let table = "| ColA | ColB | ColC |\n| --- | ---: | --- |\n| x | 1 | ok |\n| longername | 9999 | yes |";
        // One short line under it: the window is five rows and the head takes one, so the cut lands
        // `keep - 1` rows from the end, which is inside this table.
        let text = format!("{filler}\n{table}\none short tail line");

        // The natural cut, before the fix takes it past the table.
        let naive = {
            let chars: Vec<char> = text.chars().collect();
            let rest: String = chars.iter().collect();
            let (_, starts) = wrap_spans(&rest, 100usize.saturating_sub(2));
            let keep: usize = 5;
            let room = keep.saturating_sub(1).max(1);
            starts.get(starts.len() - room).copied().unwrap_or(0)
        };
        assert!(
            table_around(&text, naive).is_some(),
            "the fixture's naive cut does land inside the table (cut {naive}): {}",
            text.chars().skip(naive).take(40).collect::<String>()
        );

        // Now the real hand-over at that width: no chunk may end inside the table.
        let keep: usize = 5;
        let mut from = 0usize;
        let mut seen: Vec<String> = Vec::new();
        let mut frames = 0;
        while let Some((next, chunk)) = tail_chunk(&a, &text, from, 100, keep) {
            assert!(
                table_around(&text, next).is_none() || next == text.chars().count(),
                "a chunk ends inside the table at {next}: {}",
                text.chars().skip(next).take(40).collect::<String>()
            );
            seen.extend(text_of(&chunk).lines().map(str::to_string));
            assert!(next > from, "the offset moves forward");
            from = next;
            frames += 1;
            assert!(frames < 200, "it converges");
        }
        assert!(from > 0, "a long answer is handed over at all");

        // Every row of the table the scrollback got carries its pipes at one x: the head row and
        // the body rows are one table, not two tables that happen to be adjacent.
        let table_rows: Vec<&String> = seen
            .iter()
            .filter(|r| r.contains('│') && !r.contains("---"))
            .collect();
        assert!(
            table_rows.len() >= 3,
            "the whole table reached the scrollback: {seen:?}"
        );
        let pipes: Vec<Vec<usize>> = table_rows
            .iter()
            .map(|r| r.match_indices('│').map(|(i, _)| i).collect())
            .collect();
        assert!(
            pipes.windows(2).all(|w| w[0] == w[1]),
            "the table was cut and padded in two halves: {table_rows:?}"
        );
        assert!(
            table_rows[0].contains("ColA       │"),
            "the head is padded against the whole table: {:?}",
            table_rows[0]
        );
    }

    /// `#777`: a token longer than the pane was wrapped by measuring and re-copying the whole
    /// remainder at every step, which is quadratic — and this runs over the entire transcript on
    /// every frame, so one base64 blob stalled the UI for as long as it stayed on screen. The bound
    /// is loose enough for a loaded machine and still red on the old code, which took tens of
    /// seconds on this input.
    #[test]
    fn a_long_unbroken_token_is_wrapped_in_one_pass() {
        let token = "a".repeat(200_000);
        let started = std::time::Instant::now();
        let lines = wrap(&token, 80);
        let took = started.elapsed();
        assert!(
            took < std::time::Duration::from_secs(5),
            "wrapping took {took:?}: the tail is being measured again"
        );
        assert!(
            lines
                .iter()
                .all(|l| UnicodeWidthStr::width(l.as_str()) <= 80),
            "a line wider than the pane"
        );
        assert_eq!(lines.concat(), token, "nothing was dropped or duplicated");
        assert_eq!(lines.len(), 200_000 / 80);
    }

    /// `#409`: a CJK character or an emoji is one `char` and two terminal cells. Counting chars
    /// made the wrapper produce lines twice as wide as the pane, which were then clipped at the
    /// right edge — so the reader lost the end of every wide paragraph.
    #[test]
    fn a_wrapped_paragraph_fits_the_pane_in_cells_not_chars() {
        let para = "中文中文中文中文中文中文中文中文中文中文";
        for width in [4usize, 9, 20, 41] {
            let lines = wrap(para, width);
            for line in &lines {
                assert!(
                    UnicodeWidthStr::width(line.as_str()) <= width,
                    "a {}-cell pane got a {}-cell line: {line:?}",
                    width,
                    UnicodeWidthStr::width(line.as_str())
                );
            }
            // And nothing was dropped on the way: cells in, cells out.
            let out: usize = lines
                .iter()
                .map(|l| UnicodeWidthStr::width(l.as_str()))
                .sum();
            assert_eq!(out, UnicodeWidthStr::width(para), "width {width}");
        }
    }

    #[test]
    fn truncate_counts_cells_so_a_wide_line_stops_at_the_edge() {
        // Six wide characters are twelve cells; a five-cell field holds two of them and the ellipsis.
        assert_eq!(truncate("中文中文中文", 5), "中文…");
        assert_eq!(
            UnicodeWidthStr::width(truncate("中文中文中文", 5).as_str()),
            5
        );
        // A string that fits is returned untouched, wide or not.
        assert_eq!(truncate("中文", 4), "中文");
        assert_eq!(truncate("abc", 3), "abc");
        // Narrow text keeps the old behaviour.
        assert_eq!(truncate("abcdef", 4), "abc…");
        // An emoji is two cells as well.
        assert_eq!(UnicodeWidthStr::width(truncate("🙂🙂🙂", 3).as_str()), 3);
    }

    /// `#1412`: `truncate` cuts in cells, so the width it spent has to be counted in cells too.
    /// `中文` is two `char`s and four cells: a `char` count billed two, left three cells of room,
    /// and `abc` took all three — seven cells drawn into a five-cell pane.
    #[test]
    fn fitting_advances_by_cells_so_a_wide_pair_cannot_overflow_the_pane() {
        let style = Style::default();
        let drawn = |line: &Line| -> usize {
            line.spans
                .iter()
                .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
                .sum()
        };
        let line = fitting(
            vec![("中文".to_string(), style), ("abc".to_string(), style)],
            5,
        );
        assert!(
            drawn(&line) <= 5,
            "{} cells in a five-cell pane: {:?}",
            drawn(&line),
            line.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        );
        // The other half: `e\u{301}` is two `char`s and ONE cell, so a `char` count spent four
        // cells on a two-cell word and then dropped a span that still had a cell to fill.
        let line = fitting(
            vec![
                ("e\u{301}e\u{301}".to_string(), style),
                ("xx".to_string(), style),
            ],
            3,
        );
        assert_eq!(
            line.spans.len(),
            2,
            "the second span had a cell left to spend: {:?}",
            line.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        );
        assert!(drawn(&line) <= 3, "{} cells in three", drawn(&line));
    }

    fn panel_row(cells: &[&str]) -> eclipse_core::panel::PanelRow {
        eclipse_core::panel::PanelRow {
            cells: cells.iter().map(|c| c.to_string()).collect(),
            session: None,
            run: None,
            bad: false,
            current: false,
        }
    }

    /// Where in cells the given text starts on a drawn row.
    fn cell_of(line: &Line, needle: &str) -> usize {
        let text = text_of(std::slice::from_ref(line));
        let byte = text
            .find(needle)
            .unwrap_or_else(|| panic!("{needle:?} is not on {text:?}"));
        UnicodeWidthStr::width(&text[..byte])
    }

    fn cells_of(line: &Line) -> usize {
        line.spans
            .iter()
            .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
            .sum()
    }

    /// `#1466`: the facts table's gutter is a padding, so the widest label is measured in cells.
    #[test]
    fn a_fact_label_is_measured_in_cells_so_its_column_stays_put() {
        let facts = vec![("model", "m".to_string()), ("会话一", "x".to_string())];
        assert_eq!(
            label_width(&facts),
            8,
            "three CJK glyphs are six cells, wider than `model`, plus the two-cell gutter"
        );
    }

    /// `#1466`: `column_widths`' number is spent as a *cell* width by the padding and by
    /// `truncate`, so a `char` count sizes the column at half the room a CJK cell needs.
    #[test]
    fn a_panel_column_is_as_wide_as_its_widest_cell_in_cells() {
        let rows = vec![panel_row(&["中文", "ok"]), panel_row(&["ab", "fine"])];
        assert_eq!(
            column_widths(&rows, 80),
            vec![4, 4],
            "two CJK glyphs are four cells, and `fine` is four"
        );
    }

    /// The other half of the seam: the width is *spent* by the padding, so a `char` count there
    /// pushed the second column two cells right on the CJK row and nowhere else — which is the
    /// thing a table exists not to do.
    #[test]
    fn a_panel_rows_second_column_starts_at_the_same_cell_on_every_row() {
        let rows = vec![panel_row(&["中文", "ok"]), panel_row(&["ab", "fine"])];
        let widths = column_widths(&rows, 80);
        let lines: Vec<String> = rows
            .iter()
            .map(|r| cells_line(&r.cells, &widths, 80))
            .collect();
        let at = |line: &str, cell: &str| -> usize {
            let byte = line
                .find(cell)
                .unwrap_or_else(|| panic!("{cell:?} is not in {line:?}"));
            UnicodeWidthStr::width(&line[..byte])
        };
        assert_eq!(
            at(&lines[0], "ok"),
            at(&lines[1], "fine"),
            "the second column moves between rows: {lines:?}"
        );
        assert_eq!(at(&lines[0], "ok"), 6, "four cells of column, two of gap");
    }

    /// `#1466`: the badge is right-aligned by padding its row, so the padding is cells. The version
    /// comes from the endpoint and can say anything; four CJK glyphs are four `char`s and eight
    /// columns, which the old count billed four cells short and the tail fell past the pane.
    #[test]
    fn the_update_badge_ends_at_the_panes_last_cell_when_the_version_is_wide() {
        use ratatui::backend::TestBackend;
        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        app.update = Some(eclipse_core::update::Behind {
            installed: "0.1.0".into(),
            latest: "中文版本".into(),
        });
        let mut term = ratatui::Terminal::new(TestBackend::new(60, 1)).expect("term");
        term.draw(|f| badge(f, &app, f.area())).expect("draw");
        let row = rows_of(&term).remove(0);
        assert!(
            row.trim_end().ends_with("eclipse upgrade"),
            "the tail of the badge was pushed past the pane: {row:?}"
        );
        // The badge is `↑ 中文版本 available · eclipse upgrade`: thirty-eight cells, so the padding
        // is twenty-two. Read from the buffer, because a wide glyph's second cell holds a blank
        // symbol and a summed string is not the row's width.
        let buffer = term.backend().buffer();
        let first = (0..60)
            .find(|x| buffer[(*x, 0)].symbol() != " ")
            .expect("the badge is drawn");
        assert_eq!(
            first, 22,
            "the badge starts where twenty-two cells of padding put it: {row:?}"
        );
        assert_ne!(
            buffer[(59, 0)].symbol(),
            " ",
            "and it ends on the pane's last cell, not past it: {row:?}"
        );
    }

    /// `#3052`: the wrapped rows of a reasoning block stepped one cell left of the row above them
    /// — the head is the three-cell `💭 ` and the continuation indent was two cells — and the wrap
    /// gave the text four cells of the pane when the margin and the glyph had already spent five.
    /// The echo (`reasoning_echo`) has always indented three; the block now matches it, and a row
    /// cannot be wider than the pane it is drawn in.
    #[test]
    fn a_wrapped_reasoning_block_keeps_its_column_and_stays_inside_the_pane() {
        use crate::reasoning_cli::{Live, Mode};
        let dial: eclipse_core::reasoning::Shared =
            std::sync::Arc::new(eclipse_core::reasoning::Dial::new(None));
        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        app.blocks.push(app::Block::Reasoning {
            text:
                "one two three four five six seven eight nine ten eleven twelve thirteen fourteen"
                    .into(),
            done: true,
        });
        app.reasoning = Some(Live::new(dial, None, None, Mode::Full));

        let width = 40usize;
        let rows: Vec<String> = transcript_lines(&app, width, 24)
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .filter(|r| !r.trim().is_empty())
            .collect();
        // The rows carrying the thought itself: the head has the glyph, the rest are indented.
        let body: Vec<&String> = rows
            .iter()
            .filter(|r| {
                r.starts_with("  ") && r.chars().any(|c| c.is_alphabetic()) && !r.contains('─')
            })
            .filter(|r| {
                [
                    "one", "three", "four", "five", "six", "seven", "eight", "nine", "ten",
                    "eleven", "twelve", "thirteen", "fourteen",
                ]
                .iter()
                .any(|w| r.contains(w))
            })
            .collect();
        assert!(
            body.len() > 1,
            "the thought did not wrap at {width} cells: {rows:?}"
        );
        // Every one of them starts its text in the same cell: `  ` margin, then `💭 ` on the head
        // and three spaces under it. Two under the head is the bug this pins.
        let starts: Vec<usize> = body
            .iter()
            .map(|r| {
                UnicodeWidthStr::width(
                    r.chars()
                        .take_while(|c| !c.is_alphanumeric())
                        .collect::<String>()
                        .as_str(),
                )
            })
            .collect();
        assert!(
            starts.windows(2).all(|w| w[0] == w[1]),
            "the wrapped rows are not under one column: {starts:?} in {body:?}"
        );
        for row in &rows {
            assert!(
                UnicodeWidthStr::width(row.as_str()) <= width,
                "{} cells in a {width}-cell pane: {row:?}",
                UnicodeWidthStr::width(row.as_str())
            );
        }
    }

    /// `#3052`: the header printed `eclipse 0.41.21  ·  …` — a double space between the version and
    /// the first field, because the version span carried a trailing space *and* the separator leads
    /// with one. No other pair of fields on the row has two.
    #[test]
    fn the_header_separates_the_version_from_the_first_field_with_one_space() {
        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        app.session = Some("s".into());
        let line = header_line(&app, 80);
        let text = text_of(std::slice::from_ref(&line));
        assert!(
            !text.contains("  ·"),
            "the version and the first field are separated twice: {text:?}"
        );
        assert!(
            text.contains(&format!("eclipse {} · ", env!("CARGO_PKG_VERSION"))),
            "the header lost its shape: {text:?}"
        );
    }

    /// `#1466`: `header_line` spends its budget on the prefix and hands what is left to
    /// `short_path`. A CJK session id is two columns per `char`, so a `char` count left the
    /// workspace twelve cells of room on a row that had nine, and the header ran off the edge.
    #[test]
    fn the_headers_workspace_gets_the_room_the_row_has_left_in_cells() {
        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/mnt/sandbox/projects/eclipse",
            None,
        );
        app.session = Some("会话一".into());
        let line = header_line(&app, 40);
        assert!(
            cells_of(&line) <= 40,
            "{} cells in a forty-cell header: {:?}",
            cells_of(&line),
            text_of(std::slice::from_ref(&line))
        );
        assert!(
            line.spans
                .last()
                .is_some_and(|s| s.content.starts_with('…')),
            "the workspace is on the row, cut to what was left: {:?}",
            text_of(std::slice::from_ref(&line))
        );
    }

    /// `#1975`: the profile and the session are the two fields nothing bounds, and on a forty-cell
    /// header an untruncated one ran past the edge and took the workspace path with it. Both are
    /// cut now, and the path keeps the two cells `short_path` needs.
    #[test]
    fn a_long_session_id_is_cut_so_a_narrow_header_keeps_its_workspace() {
        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/mnt/sandbox/projects/eclipse",
            None,
        );
        app.profile = Some("a-profile-with-a-name-nobody-bounded".into());
        app.session = Some("2026-12-15-0123456789abcdef0123456789abcdef".into());
        let line = header_line(&app, 40);
        assert!(
            cells_of(&line) <= 40,
            "{} cells in a forty-cell header: {:?}",
            cells_of(&line),
            text_of(std::slice::from_ref(&line))
        );
        assert!(
            line.spans.iter().any(|s| s.content.contains('…')),
            "a field is cut with an ellipsis rather than run past the edge: {:?}",
            text_of(std::slice::from_ref(&line))
        );
        assert!(
            line.spans
                .last()
                .is_some_and(|s| s.content.contains('/') || s.content.starts_with('…')),
            "the workspace is still the last thing on the row: {:?}",
            text_of(std::slice::from_ref(&line))
        );
    }

    /// `#2081`: a ` · ` belongs to the field behind it, and the session keeps a floor of its own
    /// when a profile is set. Pushed unconditionally, the two separators outlived their fields: at
    /// twenty-five cells the row read `" ◐ eclipse 0.37.0  ·  · "` — one cell past the edge, ending
    /// in a dangling separator — and at forty cells with a profile the session was dropped whole.
    #[test]
    fn a_narrow_header_separates_only_the_fields_it_can_still_show() {
        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/mnt/sandbox/projects/eclipse",
            None,
        );
        app.profile = Some("my-long-profile".into());
        app.session = Some("2026-12-15-0123456789abcdef".into());

        // Forty cells with a profile: profile, session and workspace all still have a field.
        let line = header_line(&app, 40);
        let text = text_of(std::slice::from_ref(&line));
        assert!(
            cells_of(&line) <= 40,
            "{} cells in a forty-cell header: {text:?}",
            cells_of(&line)
        );
        assert_eq!(
            text.matches(" · ").count(),
            3,
            "the session still has a separator and a name: {text:?}"
        );

        // Narrower than that, a field with no room takes its separator with it.
        for width in [25, 20] {
            let line = header_line(&app, width);
            let text = text_of(std::slice::from_ref(&line));
            assert!(
                cells_of(&line) <= width,
                "{} cells in a {width}-cell header: {text:?}",
                cells_of(&line)
            );
            assert!(
                !text.trim_end().ends_with('·'),
                "a separator with no field behind it at {width} cells: {text:?}"
            );
        }
    }

    /// `#2080`: the approval card is a fixed-height box, so its title, labels and key hint are cut
    /// to the card's width. Drawn whole they wrapped onto extra rows and pushed `Deny` and the key
    /// hint off the bottom of the modal — a long tool name is enough to do it.
    #[test]
    fn a_long_tool_name_does_not_wrap_the_approval_card_past_its_keys() {
        use ratatui::backend::TestBackend;
        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        let (tx, _rx) = tokio::sync::oneshot::channel();
        app.approval = Some(app::Approval::new(
            "a-tool-with-a-name-nobody-bounded-and-then-some".into(),
            "rm -rf /".into(),
            tx,
        ));

        let mut term = ratatui::Terminal::new(TestBackend::new(56, 24)).expect("test terminal");
        term.draw(|f| draw(f, &app, 0, usize::MAX)).expect("draw");
        let rows = rows_of(&term);
        let screen = rows.join("\n");
        assert!(
            screen.contains("Deny"),
            "the safe answer is on the card:\n{screen}"
        );
        let bottom = rows
            .iter()
            .rposition(|r| r.contains('╰') || r.contains('╯'))
            .expect("the card's bottom border");
        assert!(
            rows[bottom - 1].contains("esc deny"),
            "the key hint is the card's last row, not wrapped off it:\n{screen}"
        );
    }

    /// `#2917`: the approval card is where a command is consented to, so the whole command has to
    /// be on it. `#609` cut the summary to one line with an ellipsis, which spent the same rows on
    /// a decision made from a command's first seventy characters — and the tail is the part that
    /// says what the command would do. The card now wraps it, as tall as the frame allows, and
    /// still keeps `Deny` and the key hint on it.
    #[test]
    fn a_long_command_in_the_approval_box_wraps_and_shows_its_tail() {
        use ratatui::backend::TestBackend;
        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        let (tx, _rx) = tokio::sync::oneshot::channel();
        let command = "rm -f /tmp/t04_nonexistent_FIRSTSEG_AAAAAAAAAAAAAAAAAAAAAAAAAAAA_SECONDSEG_BBBBBBBBBBBBBBBB_THIRDSEG_CCCCCCCCCCCCCCCCCCCCCCCCCCCC_FOURTHSEG_DDDDDDDDDDDDDDDDDDDDDDDDDD_END_MARKER_999";
        app.approval = Some(crate::tui::app::Approval::new(
            "shell".into(),
            format!("run `{command}`"),
            tx,
        ));
        // The live region, which is where this card is really drawn.
        let mut term =
            ratatui::Terminal::new(TestBackend::new(110, crate::tui::LIVE_HEIGHT)).expect("term");
        term.draw(|f| draw(f, &app, 0, usize::MAX)).expect("draw");
        let rows = rows_of(&term);
        let screen = rows.join("\n");
        for want in [
            "FIRSTSEG_",
            "SECONDSEG_",
            "THIRDSEG_",
            "FOURTHSEG_",
            "END_MARKER_999",
        ] {
            assert!(
                screen.contains(want),
                "{want} was cut out of the card:\n{screen}"
            );
        }
        // And the answer a person reaches for is still reachable.
        for want in ["Allow shell", "Allow once", "Deny", "enter confirm"] {
            assert!(screen.contains(want), "{want} was pushed off: {screen}");
        }
        // Every row of the card is inside the card: a wrapped command may not overflow the width.
        for row in &rows {
            assert!(
                !row.contains("END_MARKER_999_overflow"),
                "a wrapped row ran past the pane: {row}"
            );
        }
    }

    /// The bound still bites when the command is taller than the frame: the card says how much of
    /// it is not shown rather than dropping the tail in silence (`#2917`).
    #[test]
    fn a_command_taller_than_the_frame_says_how_much_it_hid() {
        // The live region is the smallest frame the card is ever drawn in.
        let inner = 56usize;
        // 13 rows less the chrome (7 + 3 answers) is 3 summary rows, the last of them the count.
        let cap = 3usize;
        let long = "x".repeat(inner * 12);
        let rows = approval_summary(&long, inner, cap);
        assert_eq!(rows.len(), cap, "the card takes the rows it may: {rows:?}");
        assert!(
            rows.last().expect("a last row").contains("more lines"),
            "the bound names what it hid: {rows:?}"
        );
    }

    /// `#1466`: `wrapped_group` breaks a `source: a, b, c` line when it would pass the width, and
    /// the width is cells. Three wide names fitted a twenty-three-cell budget as twelve `char`s and
    /// drew twenty-six columns instead.
    #[test]
    fn a_wrapped_group_stays_inside_the_pane_with_wide_names() {
        let names: Vec<String> = vec!["中文".into(), "中文".into(), "中文".into()];
        let mut out = Vec::new();
        wrapped_group(&mut out, "skills", &names, 24);
        for line in &out {
            assert!(
                cells_of(line) < 24,
                "{} cells in a twenty-four-cell pane: {:?}",
                cells_of(line),
                text_of(std::slice::from_ref(line))
            );
        }
        assert_eq!(
            text_of(&out).matches("中文").count(),
            3,
            "every name is still on the rows: {:?}",
            text_of(&out)
        );
    }

    /// `#1972`: a name longer than the pane starts its continuation line cut to the pane, not
    /// spilling past it. A qualified MCP tool name is longer than any welcome pane is wide, and a
    /// line running off the right edge is the one way this pane can look broken.
    #[test]
    fn a_continuation_line_is_cut_when_one_name_is_wider_than_the_pane() {
        let names: Vec<String> = vec![
            "a".into(),
            format!("mcp__{}", "very-long-tool-name-".repeat(6)),
        ];
        let mut out = Vec::new();
        wrapped_group(&mut out, "tools", &names, 20);
        for line in &out {
            assert!(
                cells_of(line) < 20,
                "{} cells in a twenty-cell pane: {:?}",
                cells_of(line),
                text_of(std::slice::from_ref(line))
            );
        }
    }

    /// `#1466`: the help column starts after the widest label, padded by the difference —
    /// `{:<width$}` pads by `char`s, so a CJK label made its own row two columns longer than the
    /// rest and the help column stepped sideways on exactly that row.
    #[test]
    fn the_menus_help_column_starts_at_the_same_cell_on_every_row() {
        use eclipse_core::commands::{Args, Command, Front};
        let wide: &'static Command = Box::leak(Box::new(Command {
            name: "/中文命令",
            aliases: &[],
            args: Args::None,
            help: "a wide label",
            fronts: &[Front::Tui],
        }));
        let narrow: &'static Command = Box::leak(Box::new(Command {
            name: "/bg",
            aliases: &[],
            args: Args::None,
            help: "the work that outlives the turn",
            fronts: &[Front::Tui],
        }));
        let menu = Menu {
            items: vec![wide, narrow],
            cursor: 0,
        };
        let lines = menu_lines(&menu, 8, 60);
        assert_eq!(lines.len(), 2, "{:?}", text_of(&lines));
        let cols = [
            cell_of(&lines[0], "a wide label"),
            cell_of(&lines[1], "the work"),
        ];
        assert_eq!(
            cols[0],
            cols[1],
            "the help column stepped between rows: {:?}",
            text_of(&lines)
        );
        assert_eq!(cols[0], 13, "two cells of mark, nine of label, two of gap");
    }

    /// `#1411`: the status bar's two ends are held apart by a measured gap, so the gap is measured
    /// in cells. `電40%` is four `char`s and five cells: two cells of padding instead of three put
    /// the bar one cell past the pane, and the terminal wrapped the status line onto a second row.
    ///
    /// `#2559`: the cache field's `⚡` became `↺`, which is one cell — so this test's wide glyph is
    /// now a CJK one. The rule it proves did not move with the glyph: whatever wide character a
    /// read-out carries (`█` and `│` in the context bar are *not* wide — both measure one cell), a
    /// `char` count under-bills it.
    #[test]
    fn the_readout_pads_by_cells_so_a_wide_glyph_does_not_wrap_the_bar() {
        let (left, right) = ("電40%", "x");
        assert_eq!(
            left.chars().count(),
            4,
            "four chars — the count that used to be taken for the width"
        );
        let pad = readout_pad(left, right, 12);
        assert_eq!(
            UnicodeWidthStr::width(left) + pad + UnicodeWidthStr::width(right),
            12,
            "the bar is exactly the pane wide"
        );
        assert_eq!(pad, 6, "five cells of text and one, in a twelve-cell bar");
        // `#2559`: the glyph the read-out actually prints now is one cell, so it costs the bar
        // nothing: `↺40%` is four chars and four cells, and the padding is the ordinary one.
        assert_eq!(readout_pad("↺40%", "x", 12), 7);
        // Narrow text is unchanged, and a bar already filled has no gap to spend (`#1974`): the
        // one-cell floor here used to put the line past the pane.
        assert_eq!(readout_pad("ab", "cd", 10), 6);
        assert_eq!(readout_pad("aaaa", "bbbb", 4), 0);
        assert_eq!(readout_pad("", "", 0), 0);
    }

    /// `#1413`: `👩\u{200d}🔬` is three `char`s drawn as one glyph — the crate measures the joined
    /// sequence at two cells where the sum of its `char`s is four. A per-`char` walk both overcounted
    /// the cells and put a row boundary between the join and the glyph it joins, so the composer drew
    /// half an emoji at the end of one row and the other half at the start of the next.
    #[test]
    fn the_prompt_wraps_on_clusters_and_never_splits_a_joined_glyph() {
        let text = "👩\u{200d}🔬x👩\u{200d}🔬";
        // Two cells of room: the glyph, then the `x` and the second glyph. The second row starts at
        // char 3 — the `x` — never at char 2, which is the microscope half of the first glyph.
        assert_eq!(prompt_rows(text, 2), vec![0, 3, 4]);
        // Room for the `x` beside the first glyph: it rides with it, and the second glyph takes the
        // second row. Counting `char`s had already spent four cells on one two-cell glyph.
        assert_eq!(prompt_rows(text, 3), vec![0, 4]);
        // Every row boundary is a cluster boundary, whatever the room.
        let boundaries: Vec<usize> = text
            .grapheme_indices(true)
            .map(|(at, _)| text[..at].chars().count())
            .collect();
        for room in 1..=8 {
            for start in prompt_rows(text, room) {
                assert!(
                    boundaries.contains(&start),
                    "room {room}: a row starts at char {start}, inside a glyph ({boundaries:?})"
                );
            }
        }
        // A combining mark rides with its base character, and the offsets stay in characters.
        assert_eq!(prompt_rows("e\u{301}f", 1), vec![0, 2]);
        assert_eq!(prompt_rows("", 4), vec![0]);
    }

    /// The cut `truncate` makes is the same walk (`#1413`): a head that ends mid-glyph leaves a lone
    /// join under the ellipsis, which some terminals draw as a box.
    #[test]
    fn a_cut_never_lands_inside_a_joined_glyph() {
        let text = "ab👩\u{200d}🔬cd";
        // Four cells hold `ab` and the whole glyph; the `c` is the character that does not fit.
        let (head, rest) = split_at_cells(text, 4);
        assert_eq!(head, "ab👩\u{200d}🔬");
        assert_eq!(rest, "cd");
        // Three cells do not hold the glyph at all, so the head stops before it rather than leaving
        // the join dangling under the ellipsis.
        let (head, rest) = split_at_cells(text, 3);
        assert_eq!(head, "ab");
        assert_eq!(rest, "👩\u{200d}🔬cd");
    }

    /// The cursor is placed from this, so it is the bug in `#409` in its purest form: with the
    /// cursor after two wide characters the cell offset is 4, not 2.
    #[test]
    fn the_prompt_window_measures_the_cursor_in_cells() {
        let wide: Vec<char> = "中文中文".chars().collect();
        // Everything visible: the window starts at 0 and the cursor is 4 cells in.
        assert_eq!(prompt_window(&wide, 2, 20), (0, 4));
        // A five-cell field keeps the tail: two wide characters (4 cells) fit in the 4 cells left
        // after reserving one, so the window starts at char 2 and the cursor is 4 cells from it.
        assert_eq!(prompt_window(&wide, 4, 5), (2, 4));
        // Narrow text is unaffected.
        let narrow: Vec<char> = "abcdef".chars().collect();
        assert_eq!(prompt_window(&narrow, 6, 20), (0, 6));
        assert_eq!(prompt_window(&narrow, 6, 4), (3, 3));
        // A cursor past the end is clamped, not trusted.
        assert_eq!(prompt_window(&narrow, 99, 20), (0, 6));
    }

    /// `#1556`: the window starts on a cluster boundary and counts cells. `👩‍🔬` is three `char`s
    /// and two columns, so a `char` walk both under-filled the window and could leave `first`
    /// between the join and the glyph it joins — half a glyph drawn at the left edge.
    #[test]
    fn the_prompt_window_starts_on_a_cluster_boundary() {
        let glyph = "👩\u{200d}🔬";
        let text = glyph.repeat(2);
        let chars: Vec<char> = text.chars().collect();
        // Four cells, one reserved for the character under the cursor: three hold one glyph and not
        // two, so the window starts at the boundary before the second one.
        let (first, cells) = prompt_window(&chars, chars.len(), 4);
        assert_eq!((first, cells), (3, 2));
        assert_eq!(
            chars[..first].iter().collect::<String>(),
            glyph,
            "the prefix is a whole glyph, not a join without its base"
        );
    }

    /// `#1555`: a word longer than the line is cut between glyphs, never inside one, and each piece
    /// is measured in cells — `👩‍🔬` is three `char`s and two columns, so a `char` walk wrapped twice
    /// as early as the terminal needed.
    #[test]
    fn an_overlong_word_is_cut_between_glyphs_not_inside_one() {
        let glyph = "👩\u{200d}🔬";
        let text = glyph.repeat(4);
        // Three cells a row: one glyph fits, two do not, and no row starts with a lone join.
        let rows = wrap(&text, 3);
        assert_eq!(rows, vec![glyph.to_string(); 4]);
        assert_eq!(rows.concat(), text, "nothing is dropped at a cut");
    }

    /// `#1302`: the prompt soft-wraps. A sentence three panes wide draws on three rows, the whole
    /// sentence is on screen — its first word too — and the composer's height is those three rows.
    #[test]
    fn a_long_prompt_wraps_onto_three_rows_and_keeps_its_first_word() {
        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        app.input = "alpha bravo charlie delta echo foxtrot golf".into();
        app.cursor = app.input.chars().count();
        // Twenty columns, two of them the `❯ ` gutter: eighteen cells a row, forty-three
        // characters — three rows, and no newline inserted anywhere.
        let rows = frame_of(&app, 20, 24);
        let at = rows
            .iter()
            .position(|r| r.contains('❯'))
            .unwrap_or_else(|| panic!("the composer is off screen: {rows:#?}"));
        assert!(
            rows[at].contains("alpha bravo"),
            "the head of the line is on screen, not just its tail: {:?}",
            rows[at]
        );
        assert!(
            rows[at + 1].contains("e delta echo"),
            "the second row continues the sentence: {:?}",
            rows[at + 1]
        );
        assert!(
            rows[at + 2].contains("ot golf"),
            "and the third finishes it: {:?}",
            rows[at + 2]
        );
        assert_eq!(
            rows.len() - 1 - at,
            3,
            "three drawn rows, then the readout: {:#?}",
            &rows[at..]
        );
    }

    /// `#409` and `#1302`: the wrap is counted in cells. Nine wide characters are eighteen
    /// cells, so on a ten-column frame — eight cells after the gutter — they draw four, four and
    /// one; counting `char`s would have put eight on one row and overflowed the pane.
    #[test]
    fn the_prompt_wraps_at_cells_not_characters() {
        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        app.input = "日本語日本語日本語".into();
        app.cursor = app.input.chars().count();
        let rows = frame_of(&app, 10, 24);
        let at = rows
            .iter()
            .position(|r| r.contains('❯'))
            .unwrap_or_else(|| panic!("the composer is off screen: {rows:#?}"));
        // A wide glyph is drawn as its cell plus the cell it covers, so the wrap is counted by
        // glyphs: four is eight cells, which is the whole room; eight would be a `char` count.
        let wide = |row: &str| {
            row.chars()
                .filter(|c| ('\u{4e00}'..='\u{9fff}').contains(c))
                .count()
        };
        assert_eq!(wide(&rows[at]), 4, "{:?}", rows[at]);
        assert_eq!(wide(&rows[at + 1]), 4, "{:?}", rows[at + 1]);
        assert_eq!(wide(&rows[at + 2]), 1, "{:?}", rows[at + 2]);
        assert_eq!(
            rows.len() - 1 - at,
            3,
            "three rows of cells: {:#?}",
            &rows[at..]
        );
    }

    /// `#1302`: forty rows of prompt draw ten. Forty rows of frame make the cap ten, the composer
    /// scrolls inside itself with the cursor's row — the last — on screen, and the transcript
    /// above keeps the rest of the pane.
    #[test]
    fn a_forty_row_prompt_draws_ten_rows_scrolls_and_leaves_the_transcript_the_rest() {
        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        // Eighty tokens of eighteen characters: exactly eighty rows at eighteen cells.
        app.input = (0..80)
            .map(|i| format!("{i:02}abcdefghijklmnop"))
            .collect::<String>();
        app.cursor = app.input.chars().count();
        let rows = frame_of(&app, 20, 40);
        // The glyph is on the line's first row, and that row has scrolled inside the composer;
        // the band is what sits between the transcript and the rule.
        let rule_at = rows
            .iter()
            .rposition(|r| r.starts_with('─'))
            .unwrap_or_else(|| panic!("the rule is off screen: {rows:#?}"));
        assert_eq!(
            rule_at, 28,
            "the transcript keeps the other twenty-eight rows: {rows:#?}"
        );
        let band = &rows[rule_at + 1..rule_at + 11];
        assert_eq!(band.len(), 10, "ten rows and no more: {band:#?}");
        assert!(
            band[0].contains("70abcdefghijklmnop"),
            "the window follows the cursor to its own row: {:?}",
            band[0]
        );
        assert!(
            band[9].contains("79abcdefghijklmnop"),
            "and ends on the row the cursor is on: {:?}",
            band[9]
        );
        assert!(
            !rows[..rule_at].join("\n").contains("00abcdefghijklmnop"),
            "the head of a forty-row prompt has scrolled inside the composer, not into the pane"
        );
    }

    /// `#1302`: on a pane too short for ten rows the cap is its third. Twenty-four rows is eight,
    /// so a twenty-row prompt draws eight and the transcript keeps the rest.
    #[test]
    fn a_short_pane_caps_the_prompt_at_its_third() {
        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        app.input = (0..20)
            .map(|i| format!("{i:02}abcdefghijklmnop"))
            .collect::<String>();
        app.cursor = app.input.chars().count();
        let rows = frame_of(&app, 20, 24);
        let rule_at = rows
            .iter()
            .rposition(|r| r.starts_with('─'))
            .unwrap_or_else(|| panic!("the rule is off screen: {rows:#?}"));
        assert_eq!(rule_at, 14, "eight rows: a third of twenty-four: {rows:#?}");
        let band = &rows[rule_at + 1..rule_at + 9];
        assert_eq!(band.len(), 8, "eight drawn rows: {band:#?}");
        assert!(
            band[0].contains("12abcdefghijklmnop"),
            "the window follows the cursor: {:?}",
            band[0]
        );
    }

    /// The launch hints are the only place `!command` is ever advertised, so they have to name it
    /// — and keep naming it when the terminal is too narrow for the full sentence (#217).
    #[test]
    fn the_launch_hints_name_the_bang_command() {
        let row = |width: usize| -> String {
            hints(width)
                .into_iter()
                .map(|(text, _)| text)
                .collect::<String>()
        };

        let widest = row(100);
        assert!(
            widest.contains("!command runs a shell command"),
            "the widest row must name it in full: {widest:?}"
        );
        assert!(widest.contains("/ commands") && widest.contains("^D quits"));

        // Each tier is one item shorter, and each fits the width that selected it.
        assert!(row(61).contains("!command runs a shell command"));
        assert!(
            row(53).contains("!command runs a shell"),
            "a tighter row says less about it, not nothing: {:?}",
            row(53)
        );
        assert!(
            row(52).contains("! shell"),
            "the floor still says `!` exists: {:?}",
            row(52)
        );
        assert!(
            row(20).contains("! shell"),
            "and it is the floor, never a gap"
        );
        for width in [61usize, 53, 39] {
            assert!(
                row(width).chars().count() <= width,
                "at {width} columns the hint row overflows: {:?}",
                row(width)
            );
        }

        // And it reaches the pane, which is the only place anyone reads it.
        let w = sample_welcome();
        let pane = text_of(&welcome_fitted(&w, None, 100, 60));
        assert!(
            pane.lines()
                .any(|l| l.contains("!command runs a shell command")),
            "the launch pane must carry the row: {pane}"
        );
    }

    /// `^T` on a block that is already in the scrollback cannot open it in place (#219), so it
    /// prints the reasoning again below. The tail must not promise the version that cannot happen.
    #[test]
    fn a_printed_folded_block_promises_the_echo_not_an_opening() {
        let mut a = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        a.blocks.clear();
        a.blocks.push(Block::Reasoning {
            text: (1..=30).map(|i| format!("thought {i}\n")).collect(),
            done: true,
        });
        a.freeze_printed(finished_blocks(&a));

        let on_screen = text_of(&transcript_lines(&a, 80, 24));
        // `#3101`: the count is in characters now — the same unit the page and the phone use —
        // so the row reads `thought · 321 chars`, and the promise beside it is unchanged.
        assert!(
            on_screen.contains("chars · ^T prints it below"),
            "the count and the promise survive: {on_screen}"
        );
        assert!(
            on_screen.contains("^T prints it below"),
            "and the promise changes with the block: {on_screen}"
        );
        assert!(!on_screen.contains("^T shows it all"));

        // The echo is the whole block, ruled off, and it names itself as a copy.
        let echo = text_of(&reasoning_echo(&a, 0, 80));
        assert!(echo.contains("reasoning, printed again"));
        for i in [1usize, 17, 30] {
            assert!(
                echo.contains(&format!("thought {i}")),
                "line {i} missing from the echo"
            );
        }
        assert_eq!(last_folded_printed_reasoning(&a), Some(0));
    }

    #[test]
    fn wrapping_respects_words_and_newlines() {
        assert_eq!(wrap("a b c", 10), ["a b c"]);
        assert_eq!(wrap("aaa bbb", 3), ["aaa", "bbb"]);
        assert_eq!(wrap("one\ntwo", 10), ["one", "two"]);
        assert_eq!(wrap("", 5), [""]);
    }

    #[test]
    fn a_word_longer_than_the_line_is_cut_not_overflowed() {
        assert_eq!(wrap("abcdefgh", 3), ["abc", "def", "gh"]);
        for line in wrap("abcdefgh", 3) {
            assert!(line.chars().count() <= 3);
        }
    }

    #[test]
    fn truncation_keeps_character_boundaries() {
        assert_eq!(truncate("héllo", 10), "héllo");
        assert_eq!(truncate("héllo", 4), "hél…");
        assert_eq!(truncate("héllo", 1), "…");
    }

    #[test]
    fn tool_output_is_summarised_to_one_line_for_the_head() {
        assert_eq!(one_line("a\n  b\tc"), "a b c");
    }

    fn sample_welcome() -> Welcome {
        Welcome {
            approvals: false,
            judged: false,
            version: "0.1.0".into(),
            model: "basalt-inkling2".into(),
            endpoint: "127.0.0.1:18045".into(),
            profile: None,
            workspace: "/home/max/projects".into(),
            groups: vec![
                (
                    "builtin".to_string(),
                    vec!["fetch".to_string(), "shell".to_string()],
                ),
                ("plugin:notes".to_string(), vec!["note_write".to_string()]),
            ],
            skills: vec![
                ("shared".to_string(), vec!["backup".to_string()]),
                (
                    "workspace".to_string(),
                    vec!["deploy".to_string(), "release-notes".to_string()],
                ),
            ],
        }
    }

    fn text_of(lines: &[Line]) -> String {
        lines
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
    fn the_pane_draws_the_wordmark_when_there_is_room_and_spells_it_out_when_there_is_not() {
        // The letters are the mark now that the ring is gone, so they are what a wide terminal
        // gets; a narrow one gets the name in words rather than a wrapped block drawing.
        let wide = text_of(&welcome_lines(&sample_welcome(), None, 100));
        let art_rows = wide.lines().filter(|l| l.contains('█')).count();
        assert_eq!(art_rows, 5, "five rows of letters:\n{wide}");
        assert!(
            !wide.contains('\u{2800}'),
            "and no braille ring beside them:\n{wide}"
        );
        assert!(
            !wide.lines().next().unwrap().contains("ECLIPSE"),
            "the name is not spelled out as well:\n{wide}"
        );

        let narrow = text_of(&welcome_lines(&sample_welcome(), None, 40));
        assert!(narrow.contains("ECLIPSE"), "{narrow}");
        assert!(!narrow.contains('█'), "no half-drawn wordmark:\n{narrow}");
        assert!(narrow.contains("workspace"), "the facts stay:\n{narrow}");
    }

    #[test]
    fn the_facts_sit_under_the_name() {
        // The name is the header, then one blank line, then the facts: the version is a fact, not
        // a suffix on the drawing, and nothing shares a line with a block glyph.
        let lines = welcome_lines(&sample_welcome(), None, 100);
        let shown: Vec<String> = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        let last_art = shown
            .iter()
            .rposition(|l| l.contains('█'))
            .expect("the wordmark is drawn");
        assert!(
            shown[last_art + 1].trim().is_empty() && shown[last_art + 2].trim().is_empty(),
            "two blank rows under the letters, so they do not crowd `version`: {shown:?}"
        );
        assert!(
            shown[last_art + 3].contains("version"),
            "the facts start under that: {shown:?}"
        );
        for (i, line) in shown.iter().enumerate() {
            assert!(
                !(line.contains('█') && line.contains("workspace")),
                "line {i} draws a fact over the art: {line:?}"
            );
        }
    }

    /// `#948`/`#1005`: the two cells of margin are the frame's, so a pane too narrow to hold them
    /// keeps its text instead — the same rule in every writer, not just the one that had it.
    #[test]
    fn a_pane_too_narrow_for_the_margin_keeps_its_text() {
        for width in 1..=2 {
            let lines = reply_fragment("abc def ghi", 0, width);
            assert!(!lines.is_empty(), "width {width}: something is drawn");
            for line in &lines {
                let drawn: usize = line.spans.iter().map(|s| s.content.chars().count()).sum();
                assert!(
                    drawn <= width,
                    "width {width}: drew {drawn} cells: {line:?}"
                );
            }
        }
    }

    #[test]
    fn the_pane_never_draws_past_the_width() {
        // The one way this pane can look broken is a line running off the right edge, so sweep
        // the widths rather than trusting the one terminal it was built against.
        for width in (20..140).step_by(3) {
            for line in welcome_lines(&sample_welcome(), Some("1795875858162-956151-0"), width) {
                let drawn: usize = line.spans.iter().map(|s| s.content.chars().count()).sum();
                assert!(drawn <= width, "{drawn} chars at width {width}: {line:?}");
            }
        }
    }

    #[test]
    fn a_wrapped_tool_list_does_not_start_its_continuation_with_a_comma() {
        let mut welcome = sample_welcome();
        welcome.groups = vec![(
            "builtin".to_string(),
            (0..40).map(|i| format!("tool{i}")).collect(),
        )];
        let shown = text_of(&welcome_lines(&welcome, None, 60));
        for line in shown.lines().skip(1) {
            assert!(
                !line.trim_start().starts_with(','),
                "a line opens with a comma:\n{shown}"
            );
        }
        assert!(shown.contains("tool0"), "{shown}");
        assert!(shown.contains("tool39"), "the last one is still listed");
    }

    #[test]
    fn the_pane_never_asks_for_more_lines_than_the_terminal_has() {
        // A pane taller than its area is scrolled, and what scrolls off the top of a splash is
        // its first line — which is how the wordmark lost a row and read as nonsense.
        for width in [40usize, 64, 80, 96, 140] {
            for height in 12usize..=44 {
                let lines = welcome_fitted(&sample_welcome(), None, width, height);
                assert!(
                    lines.len() <= height,
                    "{width}x{height}: the pane asks for {} lines",
                    lines.len()
                );
            }
        }
    }

    /// `#226`: the launch panel says it for a `--yes` run, and `ask` is drawn plainly — this is the
    /// only warning a person gets before the first tool call answers itself.
    #[test]
    fn the_pane_says_approvals_and_ambers_the_automatic_one() {
        let mut welcome = sample_welcome();
        welcome.approvals = false;
        let said = text_of(&welcome_lines(&welcome, None, 96));
        assert!(said.contains("approvals"), "{said}");
        assert!(
            said.lines()
                .any(|l| l.contains("approvals") && l.contains("ask")),
            "{said}"
        );
        assert_eq!(colour_for("approvals", "ask"), DIM);
        assert_eq!(colour_for("approvals", "auto"), ACCENT, "amber while on");

        // `#3045`: a `smart` box drew as `ask` here — the one word on the pane that was actively
        // wrong, because `smart` settles calls without asking. It says the mode's own word, in
        // the accent colour `auto` gets.
        welcome.judged = true;
        let said = text_of(&welcome_lines(&welcome, None, 96));
        assert!(
            said.lines()
                .any(|l| l.contains("approvals") && l.contains("smart")),
            "the pane says what the mode is: {said}"
        );
        assert_eq!(colour_for("approvals", "smart"), ACCENT, "amber while on");
        welcome.approvals = true;
        let said = text_of(&welcome_lines(&welcome, None, 96));
        assert!(
            said.lines()
                .any(|l| l.contains("approvals") && l.contains("auto")),
            "{said}"
        );
    }

    #[test]
    fn a_short_terminal_gives_up_the_lists_then_the_letters() {
        // The wordmark and the facts are what the pane is for; the lists are an aside. Then, when
        // even the letters do not fit, the name goes back to one line rather than a scrolled pane.
        let roomy = welcome_fitted(&sample_welcome(), None, 96, 30);
        assert!(text_of(&roomy).contains("skills"));
        // 17 rows, not 16: the pane gained a fact (`approvals`) and the rung where the lists go
        // and the letters stay is one row lower for it.
        let tight = welcome_fitted(&sample_welcome(), None, 96, 17);
        let shown = text_of(&tight);
        assert!(shown.contains('█'), "the letters stay:\n{shown}");
        assert!(shown.contains("workspace"), "the facts stay:\n{shown}");
        assert!(!shown.contains("skills"), "the lists go first:\n{shown}");
        assert!(shown.contains("!command"), "the keys stay");
        let cramped = text_of(&welcome_fitted(&sample_welcome(), None, 96, 10));
        assert!(
            cramped.contains("ECLIPSE"),
            "one line when nothing else fits:\n{cramped}"
        );
    }

    #[test]
    fn the_pane_fits_the_eighty_columns_a_default_terminal_gives() {
        // The narrowest terminal that still gets the designed pane, and the widest — the same
        // arrangement at both, because there is nothing left that needs room to be drawn in.
        for width in [80usize, 120] {
            let shown = text_of(&welcome_lines(&sample_welcome(), None, width));
            assert!(
                shown.contains('█') || shown.contains("ECLIPSE"),
                "the name is drawn one way or the other: {shown}"
            );
            assert!(shown.contains("workspace"), "{shown}");
            let widest = welcome_lines(&sample_welcome(), None, width)
                .iter()
                .map(|l| {
                    l.spans
                        .iter()
                        .map(|s| s.content.chars().count())
                        .sum::<usize>()
                })
                .max()
                .unwrap();
            assert!(widest <= width, "nothing overflows at {width}: {widest}");
        }
    }

    #[test]
    fn the_pane_counts_the_tools_that_are_offered() {
        assert_eq!(sample_welcome().tool_count(), 3);
        let shown = text_of(&welcome_lines(&sample_welcome(), None, 100));
        assert!(shown.contains("3 offered"), "{shown}");
    }

    #[test]
    fn the_pane_lists_skills_by_source_without_counting_them_as_tools() {
        let shown = text_of(&welcome_lines(&sample_welcome(), None, 100));
        assert!(shown.contains("skills  3 available"), "{shown}");
        assert!(shown.contains("shared: backup"), "{shown}");
        assert!(
            shown.contains("workspace: deploy, release-notes"),
            "{shown}"
        );
        assert!(
            shown.contains("3 offered"),
            "tools are counted apart: {shown}"
        );
        assert_eq!(sample_welcome().skill_count(), 3);
    }

    #[test]
    fn the_pane_has_no_skills_section_when_there_are_no_skills() {
        let bare = Welcome {
            skills: Vec::new(),
            ..sample_welcome()
        };
        let shown = text_of(&welcome_lines(&bare, None, 100));
        assert!(!shown.contains("skills"), "{shown}");
    }

    #[test]
    fn the_session_column_follows_the_app_not_the_snapshot() {
        // The pane is built before a session exists; it must not keep saying "new" afterwards.
        let before = text_of(&welcome_lines(&sample_welcome(), None, 100));
        assert!(before.contains("new"), "{before}");
        let after = text_of(&welcome_lines(
            &sample_welcome(),
            Some("1795875858162-956151-0"),
            100,
        ));
        assert!(!after.contains(" session   new"), "{after}");
        assert!(
            after.contains("956151-0"),
            "the tail of the id shows: {after}"
        );
    }

    fn menu_of(n: usize, cursor: usize) -> Menu {
        let all = eclipse_core::commands::COMMANDS;
        Menu {
            items: all.iter().take(n).collect(),
            cursor,
        }
    }

    #[test]
    fn the_menu_shows_the_command_its_arguments_and_its_help_with_the_cursor_marked() {
        // A seven-row window cannot hold both ends of a table this long, so the two rows this test
        // is about are read from two windows: the ceiling, the arguments column and the help — then
        // the window following the cursor onto `/model`, which `#1166` pushed one row further down
        // by putting `/cancel` between it and `/activity`, and `/notices` one more (`#2701`).
        let head = menu_lines(&menu_of(2, 1), 8, 100);
        assert_eq!(
            head.len(),
            2,
            "the list is its rows, and the cursor is on the second"
        );
        let text = text_of(&head);
        assert!(
            text.contains("/resume") && text.contains("open a stored session"),
            "{text}"
        );

        let lines = menu_lines(&menu_of(10, 9), 8, 100);
        let text = text_of(&lines);
        assert_eq!(
            lines.len(),
            LIST_ROWS,
            "the menu's ceiling, and the cursor is on the last row"
        );
        // `/model` takes an argument but the menu does not spell it: the way in is the picker, and
        // `[number|name]` was the first thing a reader learned instead of the thing to press.
        assert!(
            text.contains("/model") && !text.contains("[number|name]"),
            "{text}"
        );
        assert!(
            text.contains("pick a model (↑↓, enter)"),
            "the row says what happens, in the shape /resume already had: {text}"
        );
        let marked: Vec<&Line> = lines
            .iter()
            .filter(|l| l.spans.iter().any(|s| s.content.starts_with("› ")))
            .collect();
        assert_eq!(marked.len(), 1);
        assert!(
            marked[0].spans[0].content.contains("/model"),
            "the window follows the cursor, which is on /model: {:?}",
            marked[0].spans[0].content
        );
    }

    /// `#726`: the ceiling is seven rows, and what did not fit is counted on the line under them
    /// — the same line the picker gives its filter and keys, which is why both boxes are
    /// `LIST_CHROME + rows` tall.
    #[test]
    fn a_long_list_shows_seven_rows_and_counts_the_rest_on_the_line_under_them() {
        let mut long = menu_of(8, 0);
        let extra = eclipse_core::commands::COMMANDS.iter().cycle().take(11);
        long.items.extend(extra);
        let lines = menu_lines(&long, 99, 100);
        assert_eq!(lines.len(), 7, "seven rows, never eight");
        let footer = text_of(&[menu_footer(long.items.len() - lines.len(), false, 100)]);
        assert!(footer.contains("… 12 more"), "{footer}");
        assert!(
            footer.contains("↑↓ choose"),
            "the keys ride the same line: {footer}"
        );
        // The window follows the cursor instead of hiding it.
        long.cursor = 15;
        let text = text_of(&menu_lines(&long, 99, 100));
        assert_eq!(text.matches("› ").count(), 1, "{text}");
    }

    /// A line that is still growing must not be printed: the terminal cannot take it back. So the
    /// last block is held out of the count until it stops changing, and everything before it is
    /// final the moment it is drawn.
    pub(super) fn rendered(app: &App) -> Vec<String> {
        transcript_lines(app, 60, usize::MAX)
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    /// `#2981` AC-4: a folded edit's row carries the diff counts in colour — `+N` in the ok colour
    /// and `−M` in the bad one — the same two numbers the dashboard draws as badges.
    #[test]
    fn a_folded_edit_row_carries_the_diff_counts_in_colour() {
        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        app.tool_display = eclipse_core::config::ToolDisplay::Folded;
        app.blocks.clear();
        app.blocks.push(Block::Tool {
            call_id: "c1".into(),
            name: "patch".into(),
            args: r#"{"path":"a.rs"}"#.into(),
            state: ToolState::Ok,
            output: "exit code: 0\n".into(),
            diff: eclipse_core::diff::parse("@@ -1,2 +1,3 @@\n context\n+added\n-removed\n"),
        });
        let lines = transcript_lines(&app, 60, usize::MAX);
        let row = &lines[0];
        let text: String = row.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(text.contains("+1"), "the added count: {text}");
        assert!(text.contains('\u{2212}'), "the removed count: {text}");
        // The colours are the palette's two, not the row's own dim.
        assert!(
            row.spans
                .iter()
                .any(|s| s.content.contains("+1") && s.style.fg == Some(OK)),
            "the added count is drawn in the ok colour: {row:#?}"
        );
        assert!(
            row.spans
                .iter()
                .any(|s| s.content.contains('\u{2212}') && s.style.fg == Some(BAD)),
            "the removed count is drawn in the bad colour: {row:#?}"
        );
    }

    /// `#2981` AC-5: an unfolded tool body is drawn in its own tokens — a shell command's flags
    /// and keywords come out of the core table, not out of one flat `DIM` run.
    #[test]
    fn an_unfolded_tool_body_is_drawn_in_its_own_tokens() {
        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        app.tool_display = eclipse_core::config::ToolDisplay::Full;
        app.blocks.clear();
        app.blocks.push(Block::Tool {
            call_id: "c1".into(),
            name: "shell".into(),
            args: r#"{"command":"ls -la | grep x"}"#.into(),
            state: ToolState::Ok,
            output: "exit code: 0\n".into(),
            diff: Vec::new(),
        });
        let lines = transcript_lines(&app, 60, usize::MAX);
        let body = lines
            .iter()
            .find(|l| l.spans.iter().any(|s| s.content.contains("ls")))
            .expect("the command's block is drawn");
        // A flag and an operator each carry a colour of their own, past the frame's own faint.
        let coloured = body
            .spans
            .iter()
            .filter(|s| {
                s.style.fg.is_some() && s.style.fg != Some(FAINT) && s.style.fg != Some(DIM)
            })
            .count();
        assert!(
            coloured >= 2,
            "the block is tokenized, not one flat run: {body:#?}"
        );
    }

    /// `#1626`: the transcript's three ways of drawing a call. `folded` is the row this screen has
    /// always drawn, `full` puts the arguments under it, and `hidden` draws no row at all — the
    /// calls are in the session store either way, which is `eclipse sessions show`. Nothing is
    /// deleted by a display choice, and the default stays the display people said they wanted.
    #[test]
    fn the_tool_call_display_has_three_words_and_folded_is_the_default() {
        let with = |display| {
            let mut app = App::new(
                status::Status::new("m", "h:1", 1000, "/w".into()),
                "m",
                "/w",
                None,
            );
            app.tool_display = display;
            app.blocks.clear();
            app.blocks.push(Block::Tool {
                call_id: "c1".into(),
                name: "read_file".into(),
                args: "{\"path\":\"/w/notes.txt\"}".into(),
                state: ToolState::Ok,
                output: "one\ntwo".into(),
                diff: Vec::new(),
            });
            rendered(&app).join("\n")
        };

        // The phrase row names the file — `Read /w/notes.txt`, because the call is `Ok` and so
        // it is over (`#2919`); a call still in flight keeps `Reading`. What it never carries is
        // the *arguments*: the JSON the model wrote.
        let folded = with(eclipse_core::config::ToolDisplay::Folded);
        assert!(
            folded.contains("Read /w/notes.txt"),
            "the phrase row: {folded}"
        );
        assert!(!folded.contains("Reading"), "a settled call: {folded}");
        assert!(
            !folded.contains("\"path\""),
            "folded is a row, not the arguments: {folded}"
        );

        let full = with(eclipse_core::config::ToolDisplay::Full);
        assert!(
            full.contains("\"path\""),
            "full puts the arguments under the call: {full}"
        );

        let hidden = with(eclipse_core::config::ToolDisplay::Hidden);
        assert!(
            !hidden.contains("Reading"),
            "hidden draws no call row: {hidden}"
        );
        assert!(!hidden.contains("notes.txt"), "{hidden}");
        assert_eq!(
            with(Default::default()),
            folded,
            "folded is the default, and it is what shipped before the key"
        );
    }

    /// A turn is framed: a rule above the question and below it, and the answer carries its own
    /// name between rules. One rule, not two — a doubled seam is what makes a transcript look
    /// assembled rather than written.
    #[test]
    fn a_turn_is_framed_by_rules_and_the_answer_has_a_name() {
        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        app.blocks.clear();
        app.blocks.push(Block::User("why is the sky blue".into()));
        app.blocks.push(Block::Reply {
            text: "Rayleigh scattering.".into(),
            done: true,
        });
        let lines = rendered(&app);
        let rules: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter(|(_, l)| l.starts_with('─') && l.chars().all(|c| c == '─'))
            .map(|(i, _)| i)
            .collect();
        assert_eq!(
            rules.len(),
            3,
            "above the question, below it, and after the answer: {lines:#?}"
        );
        assert!(
            lines[rules[0] + 1].starts_with("❯ "),
            "the question is inside its frame"
        );
        assert_eq!(
            lines[rules[1] + 2],
            "◐ eclipse",
            "the answer is named: {lines:#?}"
        );
        for pair in rules.windows(2) {
            assert!(
                pair[1] - pair[0] > 1,
                "never two rules in a row: {lines:#?}"
            );
        }
        // And the closing rule of a turn is followed by nothing but a blank line.
        assert_eq!(lines[rules[2] + 1], "");
    }

    /// `#1124`: the row wears the same face the dashboard and the lane wear, so a reader who
    /// learned `💻` in one place reads it in the next — and a tool the map does not know says
    /// nothing rather than drawing a placeholder in front of its name.
    #[test]
    fn a_tool_row_wears_the_faces_the_other_surfaces_use() {
        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        let draw = |app: &mut App, name: &str| {
            app.blocks.clear();
            app.blocks.push(Block::Tool {
                call_id: "c1".into(),
                name: name.into(),
                args: r#"{"command":"date"}"#.into(),
                state: ToolState::Ok,
                output: "exit code: 0\nstdout:\n2026-11-30\n".into(),
                diff: Vec::new(),
            });
            rendered(app).remove(0)
        };
        for (name, want) in [
            ("shell", "💻"),
            ("execute_code", "🐍"),
            ("read_file", "📄"),
            ("search_files", "🔍"),
            ("plan", "🗺"),
            ("skill_view", "📚"),
        ] {
            let line = draw(&mut app, name);
            assert!(line.contains(want), "{name} wants {want}: {line}");
            assert!(
                line.trim_start().starts_with('✓'),
                "the tick still leads: {line}"
            );
            // `#1179`: the row says what the call is doing, in `present`'s words — never the
            // arguments, which is the dump the three surfaces drifted apart over.
            assert!(
                !line.contains("\"command\""),
                "the arguments stay out of the row: {line}"
            );
        }
        // `#1129`: the shell face must be a glyph whose advance everybody agrees on. `🖥` is
        // East_Asian_Width *Neutral*, so a terminal may advance it one cell while the space after
        // it disappears. A terminal cannot be asked here, but the glyph's own advance can.
        assert_eq!(
            UnicodeWidthStr::width(eclipse_core::tools::icon("shell")),
            2,
            "the shell face has to be a wide glyph, or the gap after it goes missing"
        );

        // A tool this build has never heard of keeps its name and wears no placeholder.
        let line = draw(&mut app, "nonesuch_tool");
        assert!(line.contains("nonesuch_tool"), "{line}");
        assert!(
            !line.contains(eclipse_core::tools::UNKNOWN_TOOL_ICON),
            "no placeholder in front of an unfamiliar tool: {line}"
        );
    }

    /// A tool call is one line: what it printed is in the log, not in the conversation.
    #[test]
    fn a_shell_call_says_its_phrase_its_command_and_its_verdict() {
        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        app.blocks.clear();
        for (state, output, want, verdict) in [
            (
                ToolState::Ok,
                "exit code: 0\nstdout:\n2026-11-30\n",
                "✓",
                "exit 0 · 1 line",
            ),
            (
                ToolState::Failed,
                "exit code: 1\nstdout:\n",
                "✗",
                "exit code: 1",
            ),
            (
                ToolState::Failed,
                "declined: not mine to write",
                "⊘",
                "declined",
            ),
        ] {
            app.blocks.clear();
            app.blocks.push(Block::Tool {
                call_id: "c1".into(),
                name: "shell".into(),
                args: r#"{"command":"date"}"#.into(),
                state,
                output: output.into(),
                diff: Vec::new(),
            });
            let lines = rendered(&app);
            assert_eq!(
                lines.len(),
                1,
                "`folded` is the row alone — no command block under it: {lines:#?}"
            );
            assert!(
                lines[0].contains(want),
                "{state:?} wants {want}: {}",
                lines[0]
            );
            // `#1179`: the words are `present`'s, and a command is the one argument drawn whole.
            // `#2919`: every state in this table is settled, so the phrase is the past one — a row
            // that stays in the transcript is a call that is over.
            assert!(
                lines[0].contains("Ran"),
                "the phrase, not the arguments: {}",
                lines[0]
            );
            assert!(
                !lines[0].contains("Running"),
                "a settled call still says it is running: {}",
                lines[0]
            );
            assert!(
                lines[0].contains(verdict),
                "{verdict:?} is the verdict: {}",
                lines[0]
            );
            // `#2569`: the block is folded away, but one clipped line of the command stays on the
            // row so the row still says what ran.
            assert!(
                lines[0].contains("date"),
                "the command rides the row, clipped: {}",
                lines[0]
            );
            assert!(
                !lines.iter().any(|l| l.contains("2026-11-30")),
                "the output stays in the log: {lines:#?}"
            );
        }
        // `#2569`: `full` — or `^T` while the block is still on screen — draws the command under
        // the row, whole, in its own block.
        app.tool_display = eclipse_core::config::ToolDisplay::Full;
        app.blocks.clear();
        app.blocks.push(Block::Tool {
            call_id: "c1".into(),
            name: "shell".into(),
            args: r#"{"command":"date"}"#.into(),
            state: ToolState::Ok,
            output: "exit code: 0\nstdout:\n".into(),
            diff: Vec::new(),
        });
        let lines = rendered(&app);
        assert_eq!(lines.len(), 2, "the row and the block under it: {lines:#?}");
        assert_eq!(lines[1].trim(), "│ date", "the command, as a block");
        // `^T` opens the same block with the default display.
        app.tool_display = eclipse_core::config::ToolDisplay::Folded;
        app.toggle_thinking();
        let opened = rendered(&app);
        assert_eq!(
            opened.len(),
            2,
            "^T opens a folded call's block in place: {opened:#?}"
        );
        assert_eq!(opened[1].trim(), "│ date", "the command, as a block");
    }

    /// `#2569`: folded reasoning is one summary row — the word, a line count and how to open it —
    /// and no line of the block itself, the way the page's folded block is a summary only. `^T`
    /// opens it in place while it is still on screen.
    #[test]
    fn folded_reasoning_is_one_summary_row_until_control_t_opens_it() {
        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        app.blocks.clear();
        app.blocks.push(Block::Reasoning {
            text: (0..12)
                .map(|i| format!("thought line {i}"))
                .collect::<Vec<_>>()
                .join("\n"),
            done: true,
        });
        let folded = rendered(&app);
        assert_eq!(
            folded.len(),
            2,
            "the summary row and the blank line under it: {folded:#?}"
        );
        // `#3101`: `12 line(s)` is gone. The row counts characters and says `thought` for a block
        // that has finished — the same sentence the page and the phone draw.
        assert!(
            folded[0].contains("thought · ")
                && folded[0].contains(" chars")
                && folded[0].contains("^T shows it all")
                && !folded[0].contains("line(s)"),
            "the summary says how long, in chars, and how to open it: {}",
            folded[0]
        );
        assert!(
            !folded.join("\n").contains("thought line"),
            "folded draws no body line: {folded:#?}"
        );

        app.toggle_thinking();
        let opened = rendered(&app);
        assert!(
            opened.join("\n").contains("thought line 11"),
            "`^T` opens the block in place: {opened:#?}"
        );
    }

    /// `#1179`: the same call twice in a row is one row with a count, the collapse the chat lane
    /// draws — and only while the first copy is still on screen, because a terminal cannot rewrite
    /// a row it has already printed. Skipping the second one there would drop a call nobody would
    /// ever see, which is worse than a repeated row.
    #[test]
    fn a_repeated_call_is_one_row_with_a_count_until_it_is_printed() {
        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        let twice = |app: &mut App| {
            app.blocks.clear();
            for _ in 0..2 {
                app.blocks.push(Block::Tool {
                    call_id: "c1".into(),
                    name: "read_file".into(),
                    args: r#"{"path":"plan.md"}"#.into(),
                    state: ToolState::Ok,
                    output: "one line".into(),
                    diff: Vec::new(),
                });
            }
        };
        twice(&mut app);
        let lines = rendered(&app);
        assert_eq!(lines.len(), 1, "one row, not two: {lines:#?}");
        assert!(lines[0].contains("×2"), "the count is said: {}", lines[0]);

        twice(&mut app);
        app.printed = 1;
        let lines = rendered(&app);
        assert_eq!(lines.len(), 2, "printed means both rows: {lines:#?}");
        assert!(!lines[0].contains("×2"), "and no count on a printed row");
    }

    /// `#1207`: a repeat is the same call *and* the same outcome. A failed call right after an
    /// identical successful one was absorbed into the leader and drawn `✓ … ×2`.
    #[test]
    fn a_failed_repeat_is_its_own_row() {
        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        app.blocks.clear();
        for (id, state, output) in [
            ("c1", ToolState::Ok, "one line"),
            ("c2", ToolState::Failed, "boom"),
        ] {
            app.blocks.push(Block::Tool {
                call_id: id.into(),
                name: "read_file".into(),
                args: r#"{"path":"plan.md"}"#.into(),
                state,
                output: output.into(),
                diff: Vec::new(),
            });
        }
        let lines = rendered(&app);
        assert!(
            lines.iter().any(|l| l.contains('✗') && l.contains("boom")),
            "the failure is on screen: {lines:#?}"
        );
        assert!(
            !lines.iter().any(|l| l.contains("×2")),
            "and it is not a count: {lines:#?}"
        );
    }

    /// `#2212`: a refusal and a real failure are both `Failed`, and only the output tells them
    /// apart. Collapsing on the state alone drew the pair as `⊘ … ×2`, so the error never reached
    /// the screen — the same call, the same outcome, and the same `declined` word are a repeat.
    #[test]
    fn a_declined_call_and_a_failed_call_are_two_rows() {
        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        app.blocks.clear();
        for (id, output) in [
            ("c1", "declined: not mine to write"),
            ("c2", "exit code: 1\nstdout:\n"),
        ] {
            app.blocks.push(Block::Tool {
                call_id: id.into(),
                name: "shell".into(),
                args: r#"{"command":"date"}"#.into(),
                state: ToolState::Failed,
                output: output.into(),
                diff: Vec::new(),
            });
        }
        let lines = rendered(&app);
        assert!(
            lines
                .iter()
                .any(|l| l.contains('⊘') && l.contains("declined")),
            "the refusal keeps its own mark: {lines:#?}"
        );
        assert!(
            lines.iter().any(|l| l.contains('✗')),
            "and the failure is not hidden behind it: {lines:#?}"
        );
        assert!(
            !lines.iter().any(|l| l.contains("×2")),
            "two outcomes are not one call: {lines:#?}"
        );
    }

    /// `#1208`: the leader is in the scrollback, so it cannot be collapsed around — but the two
    /// members still on screen can collapse among themselves.
    #[test]
    fn a_repeat_whose_leader_is_printed_still_collapses_on_screen() {
        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        app.blocks.clear();
        for _ in 0..3 {
            app.blocks.push(Block::Tool {
                call_id: "c1".into(),
                name: "read_file".into(),
                args: r#"{"path":"plan.md"}"#.into(),
                state: ToolState::Ok,
                output: "one line".into(),
                diff: Vec::new(),
            });
        }
        app.printed = 1;
        let lines = rendered(&app);
        assert_eq!(
            lines.len(),
            2,
            "one printed row and one counted: {lines:#?}"
        );
        assert!(
            lines.iter().any(|l| l.contains("×2")),
            "the on-screen pair is a count: {lines:#?}"
        );
    }

    /// An edit is the one call that draws more than its row (`#656`). The diff is the deliverable
    /// of the turn, so the live frame gives it a capped run of tinted rows and a count for the
    /// rest; the glyph and the call line stay where every other tool puts them.
    #[test]
    fn an_edit_draws_its_rows_under_the_call_line() {
        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        app.blocks.clear();
        let output = "@@ -1,10 +1,10 @@\n one\n-two\n+2\n three\n four\n five\n six\n seven\n eight\n nine\n";
        app.blocks.push(Block::Tool {
            call_id: "c1".into(),
            name: "patch".into(),
            args: r#"{"path":"src/x.rs"}"#.into(),
            state: ToolState::Ok,
            output: output.into(),
            diff: eclipse_core::diff::of_tool("patch", output),
        });
        let lines = lines_for_test(&app, 60, usize::MAX);
        assert_eq!(
            lines.len(),
            1 + app::DIFF_ROWS + 1,
            "the call, its capped rows and the count: {:#?}",
            text_of(&lines)
        );
        // `#3102`: a row that carries a result is settled, so its verb is the past one — `Edited`.
        assert!(
            lines[0].spans[1].content.contains("Edited src/x.rs"),
            "the call is still one line, in `present`'s settled words: {:?}",
            lines[0].spans[1].content
        );
        // The row under the call is the hunk header, kept as it was written.
        assert_eq!(lines[1].spans[1].content, "@@ -1,10 +1,10 @@");
        assert_eq!(lines[1].spans[1].style.fg, Some(FAINT));
        // Colour is the signal; the `+`/`-` column stays out of the drawing.
        let added = lines
            .iter()
            .position(|l| l.spans[1].content == "2")
            .expect("the added row is drawn");
        assert_eq!(added, 4, "the row keeps its place in the hunk");
        assert_eq!(lines[added].spans[1].style.fg, Some(OK), "green adds");
        let removed = lines
            .iter()
            .position(|l| l.spans[1].content == "two")
            .expect("the removed row is drawn");
        assert_eq!(lines[removed].spans[1].style.fg, Some(BAD), "red removes");
        assert!(
            text_of(&lines).contains("… 3 more lines"),
            "the cap is said out loud: {:#?}",
            text_of(&lines)
        );
    }

    /// A turn that only called tools has no answer of its own: it must not leave an empty card with
    /// a name on it, which is what the tool-calling message would otherwise render as.
    #[test]
    fn a_turn_with_no_text_draws_no_card() {
        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        app.blocks.clear();
        app.blocks.push(Block::User("date".into()));
        app.blocks.push(Block::Tool {
            call_id: "c1".into(),
            name: "shell".into(),
            args: "{}".into(),
            state: ToolState::Ok,
            output: String::new(),
            diff: Vec::new(),
        });
        app.blocks.push(Block::Reply {
            text: String::new(),
            done: true,
        });
        let lines = rendered(&app);
        assert!(
            !lines.iter().any(|l| l == "◐ eclipse"),
            "no name without an answer: {lines:#?}"
        );
    }

    #[test]
    fn a_block_is_only_finished_once_it_stops_changing() {
        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        app.blocks.clear();
        app.blocks.push(Block::User("hi".into()));
        app.blocks.push(Block::Reply {
            text: "one\ntwo".into(),
            done: false,
        });

        let everything = lines_for_test(&app, 40, 12).len();
        let stable = stable_line_count(&app, 40, 12);
        assert!(
            stable < everything,
            "an unfinished reply is held back: {stable} of {everything}"
        );
        // The finished user line is part of the stable prefix: it is printed while the reply runs.
        assert!(
            stable >= 2,
            "the prompt above it is already final: {stable}"
        );

        if let Some(Block::Reply { done, .. }) = app.blocks.last_mut() {
            *done = true;
        }
        assert_eq!(
            stable_line_count(&app, 40, 12),
            lines_for_test(&app, 40, 12).len(),
            "once it stops changing, all of it may be printed"
        );
    }

    #[test]
    fn no_menu_line_is_wider_than_the_width_it_was_given() {
        for width in [4, 12, 30, 80] {
            for line in menu_lines(&menu_of(8, 1), 8, width) {
                let w: usize = line.spans.iter().map(|s| s.content.chars().count()).sum();
                assert!(w <= width, "{w} > {width}");
            }
        }
    }

    /// `#227`: `/reasoning hide|full|clamp <n>` is the screen's dial, and it is tested where the
    /// screen draws — a preview of five lines, the whole block, nothing at all, and a character cap
    /// with one ellipsis.
    #[test]
    fn the_reasoning_dial_changes_what_the_transcript_draws() {
        use crate::reasoning_cli::{Live, Mode};
        let long: String = (0..12)
            .map(|i| format!("thought line {i}\n"))
            .collect::<String>();
        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        app.blocks.push(app::Block::Reasoning {
            text: long,
            done: true,
        });
        let dial: eclipse_core::reasoning::Shared =
            std::sync::Arc::new(eclipse_core::reasoning::Dial::new(None));

        // Folded by default: one summary row and a count, and no line of the block itself.
        let folded = text_of(&transcript_lines(&app, 80, 24));
        assert!(
            !folded.contains("thought line 0"),
            "folded draws no body line: {folded}"
        );
        assert!(
            folded.contains("thought · ")
                && folded.contains(" chars")
                && !folded.contains("line(s)"),
            "the summary names its count in chars, and not in lines: {folded}"
        );
        assert!(
            folded.contains("^T shows it all"),
            "and says how to open it: {folded}"
        );

        // Whole: every line, no count to open.
        app.reasoning = Some(Live::bare(std::sync::Arc::clone(&dial)));
        if let Some(live) = app.reasoning.as_mut() {
            live.display = Mode::Full;
        }
        let full = text_of(&transcript_lines(&app, 80, 24));
        assert!(
            full.contains("thought line 11"),
            "the tail is drawn: {full}"
        );

        // Hidden: nothing at all, and the block contributes no lines.
        if let Some(live) = app.reasoning.as_mut() {
            live.display = Mode::Hidden;
        }
        let hidden = text_of(&transcript_lines(&app, 80, 24));
        assert!(!hidden.contains("thought line"), "{hidden}");

        // Clamped: a character budget, and one ellipsis where it was cut.
        if let Some(live) = app.reasoning.as_mut() {
            live.display = Mode::Clamp(40);
        }
        let clamped = text_of(&transcript_lines(&app, 80, 24));
        assert!(clamped.contains("thought line 0"), "{clamped}");
        assert!(clamped.contains("…"), "the cut is marked once: {clamped}");
        assert_eq!(
            clamped.matches('…').count(),
            1,
            "one ellipsis, not one per line: {clamped}"
        );
    }

    /// `#647`: the file's own `[cli] reasoning_display` is the default a process starts with. A
    /// session that never touched the display draws what the file says, and `/reasoning` is what
    /// moves it — the keypress is never what the file says, and the report says which is in force.
    #[test]
    fn the_file_default_is_what_a_fresh_session_draws() {
        use crate::reasoning_cli::{Live, Mode};
        let long: String = (0..6).map(|i| format!("thought line {i}\n")).collect();
        let dial: eclipse_core::reasoning::Shared =
            std::sync::Arc::new(eclipse_core::reasoning::Dial::new(None));

        // Folded (the default): one summary row with the count — no line of the block itself.
        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        app.blocks.push(app::Block::Reasoning {
            text: long.clone(),
            done: true,
        });
        app.reasoning = Some(Live::new(dial.clone(), None, None, Mode::Folded));
        let folded = text_of(&transcript_lines(&app, 80, 24));
        assert!(
            !folded.contains("thought line 0"),
            "folded is a summary row, not a preview: {folded}"
        );
        assert!(
            folded.contains("thought · ")
                && folded.contains(" chars")
                && !folded.contains("line(s)"),
            "and it names its count in chars: {folded}"
        );

        // Hidden: no block at all, and nothing the transcript holds changes.
        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        app.blocks.push(app::Block::Reasoning {
            text: long.clone(),
            done: true,
        });
        app.reasoning = Some(Live::new(dial.clone(), None, None, Mode::Hidden));
        let hidden = text_of(&transcript_lines(&app, 80, 24));
        assert!(!hidden.contains("thought line"), "{hidden}");

        // Full: every line, no preview.
        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        app.blocks.push(app::Block::Reasoning {
            text: long.clone(),
            done: true,
        });
        app.reasoning = Some(Live::new(dial.clone(), None, None, Mode::Full));
        let full = text_of(&transcript_lines(&app, 80, 24));
        assert!(full.contains("thought line 5"), "{full}");
    }

    /// `#647`: the report separates the file's value from the session's override, the way the
    /// effort report separates the file's level from the session's. The file is what is in force
    /// until a keypress moves it.
    #[test]
    fn the_report_names_the_file_as_the_source_until_the_session_moves_it() {
        use crate::reasoning_cli::{Live, Mode};
        let dial: eclipse_core::reasoning::Shared =
            std::sync::Arc::new(eclipse_core::reasoning::Dial::new(None));
        let mut live = Live::new(dial.clone(), None, None, Mode::Hidden);
        let in_force = eclipse_core::reasoning::InForce::default();
        let said = live
            .apply("", &|_| "sends medium".to_string(), &|| in_force.clone())
            .unwrap();
        assert!(
            said.contains("display          hidden (from [cli] reasoning_display: hidden)"),
            "{said}"
        );

        // A keypress overrides for the session, and the report says so and what the file says.
        live.apply("show", &|_| "sends medium".to_string(), &|| {
            in_force.clone()
        })
        .unwrap();
        let said = live
            .apply("", &|_| "sends medium".to_string(), &|| in_force.clone())
            .unwrap();
        assert!(
            said.contains("display          full (this session; [cli] reasoning_display: hidden)"),
            "{said}"
        );
    }

    /// `#253`: a command word with nothing matching keeps the box, and the box says why. An empty
    /// menu would have drawn a bare border with no explanation, which is why the row exists.
    #[test]
    fn a_menu_with_nothing_matching_says_so_in_one_row() {
        let menu = Menu {
            items: Vec::new(),
            cursor: 0,
        };
        let lines = menu_lines(&menu, 8, 60);
        assert_eq!(lines.len(), 1, "one row, not none");
        let text = text_of(&lines);
        assert!(text.contains("no command matches"), "{text}");
        // `#3058`: the way out is the footer's, not this row's — `esc closes this` here and
        // `esc close` on the very next row said it twice, so this row states the fact only.
        assert!(!text.contains("esc"), "the way out is the footer's: {text}");
        assert!(!text.contains("›"), "nothing is highlighted: {text}");
        // A narrow frame truncates it rather than spilling.
        let narrow = text_of(&menu_lines(&menu, 8, 12));
        assert!(narrow.chars().count() <= 12, "{narrow:?}");
    }

    #[test]
    fn the_menu_draws_inside_any_frame_without_overflowing_it() {
        use ratatui::backend::TestBackend;
        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        app.input = "/".into();
        app.cursor = 1;
        app.refilter_menu();
        assert!(app.menu.is_some());
        for (w, h) in [(80, 24), (30, 12), (20, 6), (8, 5), (80, 4), (3, 3)] {
            let mut term = ratatui::Terminal::new(TestBackend::new(w, h)).expect("test terminal");
            term.draw(|f| draw(f, &app, 0, usize::MAX))
                .expect("the draw must not panic");
        }
        let mut term = ratatui::Terminal::new(TestBackend::new(80, 24)).expect("test terminal");
        term.draw(|f| draw(f, &app, 0, usize::MAX)).expect("draw");
        let screen: String = term
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        // The rows are capped and overrun is counted, so the last commands are not on this
        // frame: what this asserts is a frame that draws the title, a row near the top, and the
        // count of what did not fit.
        assert!(
            screen.contains("commands") && screen.contains("/bg") && screen.contains("more"),
            "{screen}"
        );
    }

    /// The provider step: the routes, each with the endpoint it points at, drawn as a real frame
    /// so that "it looks like a list of places" is checked and not assumed.
    #[test]
    fn the_provider_picker_draws_each_route_with_the_endpoint_it_points_at() {
        use ratatui::backend::TestBackend;
        let mut app = App::new(
            status::Status::new("inkling-2-mini", "h:1", 1000, "/w".into()),
            "inkling-2-mini",
            "/w",
            None,
        );
        let routes = vec![
            eclipse_core::router::RouteInfo {
                name: "local".into(),
                label: "local".into(),
                model: "inkling-2-mini".into(),
                endpoint: "http://127.0.0.1:18045/v1".into(),
            },
            eclipse_core::router::RouteInfo {
                name: "cloud".into(),
                label: "cloud".into(),
                model: "big".into(),
                endpoint: "https://ollama.example/v1".into(),
            },
        ];
        app.open_providers(&eclipse_core::router::providers(&routes), Some("local"));
        let mut term = ratatui::Terminal::new(TestBackend::new(80, 22)).expect("test terminal");
        term.draw(|f| draw(f, &app, 0, usize::MAX)).expect("draw");
        let screen: String = term
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(screen.contains(" ask "), "{screen}");
        assert!(screen.contains("provider"), "{screen}");
        assert!(screen.contains("2 configured"), "{screen}");
        assert!(screen.contains("local"), "{screen}");
        assert!(screen.contains("cloud"), "{screen}");
        // The endpoint is the row's detail line: two routes can be the same box, and the name
        // alone does not tell you which one you are moving to.
        assert!(screen.contains("127.0.0.1:18045"), "{screen}");
        assert!(screen.contains("ollama.example"), "{screen}");
        assert!(screen.contains("current"), "{screen}");
        // It is not a model list or a session list.
        assert!(!screen.contains("served"), "{screen}");
        assert!(!screen.contains("stored"), "{screen}");

        // `#689`: the same fact in the same shape as the model list — `current` two spaces after
        // the name it describes, on that row, not the only thing on a line below it.
        let route_line = rows_of(&term)
            .into_iter()
            .find(|l| l.contains("local"))
            .expect("the current route's row is on screen");
        assert!(
            route_line.contains("local  current"),
            "the current mark is on the route's own row: {route_line:?}"
        );
    }

    /// `#726`, the settlement: twenty-five commands in a thirteen-row region. The box is three
    /// lines of chrome plus seven rows, so it ends exactly where the rule begins and the composer
    /// band keeps its three rows. Before the fix it drew three command rows and seven of chrome.
    #[test]
    fn the_command_list_on_a_thirteen_row_region_draws_seven_rows_and_counts_the_rest() {
        use ratatui::backend::TestBackend;
        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        app.input = "/".into();
        app.cursor = 1;
        app.refilter_menu();
        let total = app.menu.as_ref().expect("the menu is up").items.len();
        assert_eq!(
            total, 30,
            "the command list, /activity, /cancel, /restart, /upgrade and /notices included"
        );

        let mut term =
            ratatui::Terminal::new(TestBackend::new(100, crate::tui::LIVE_HEIGHT)).expect("term");
        term.draw(|f| draw(f, &app, 0, usize::MAX)).expect("draw");
        let rows = rows_of(&term);
        let screen = rows.join("\n");
        let command_rows = rows
            .iter()
            .filter(|l| l.trim_start_matches([' ', '│', '›']).starts_with('/'))
            .count();
        assert_eq!(
            command_rows, 7,
            "seven command rows, not three and seven of chrome:\n{screen}"
        );
        assert!(
            screen.contains("… 23 more"),
            "the twenty-three that did not fit are counted:\n{screen}"
        );
        // The band under the box is untouched: the rule, the composer and the readout.
        assert!(
            screen.contains("❯"),
            "the composer is still on screen:\n{screen}"
        );
        let top = rows
            .iter()
            .position(|l| l.contains("commands ·"))
            .expect("the box's top border");
        let bottom = rows
            .iter()
            .rposition(|l| l.contains('╰') || l.contains('╯'))
            .expect("the box's bottom border");
        assert_eq!(
            bottom - top + 1,
            LIST_CHROME as usize + 7,
            "the box is chrome + rows, and never taller:\n{screen}"
        );
        assert_eq!(
            bottom,
            crate::tui::LIVE_HEIGHT as usize - 4,
            "it ends where the rule begins, so the composer band keeps its three rows"
        );
    }

    /// `#726`: five served models in the same region. Before the fix the arithmetic asked for
    /// seventeen rows, got ten, and drew three models; now every name is drawn and no row is
    /// hidden behind a scroll nobody can see.
    #[test]
    fn five_served_models_on_a_thirteen_row_region_draw_all_five() {
        use ratatui::backend::TestBackend;
        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        app.open_models_from(None, (0..5).map(|i| format!("model-{i}")).collect());
        let mut term =
            ratatui::Terminal::new(TestBackend::new(100, crate::tui::LIVE_HEIGHT)).expect("term");
        term.draw(|f| draw(f, &app, 0, usize::MAX)).expect("draw");
        let screen = rows_of(&term).join("\n");
        for i in 0..5 {
            assert!(
                screen.contains(&format!("model-{i}")),
                "model-{i} is missing from:\n{screen}"
            );
        }
        assert!(
            !screen.contains('…'),
            "nothing is hidden, so nothing is counted:\n{screen}"
        );
        // And the box is `chrome + five rows`, not the whole frame: it asks for what it draws, so
        // a five-model list leaves the region's other rows to the interface behind it.
        let rows = rows_of(&term);
        let top = rows
            .iter()
            .position(|l| l.contains("switch model"))
            .expect("the box's top border");
        let bottom = rows
            .iter()
            .rposition(|l| l.contains('╰') || l.contains('╯'))
            .expect("the box's bottom border");
        assert_eq!(
            bottom - top + 1,
            3 + 5,
            "chrome and five names, not the frame:\n{screen}"
        );
    }

    /// `#726`: the rows are names first, and every row left over buys one detail line, top-down.
    /// A thirteen-row region leaves three for a seven-route list, a fourteen-row region four —
    /// the same seven names in both.
    #[test]
    fn the_names_come_first_and_each_spare_row_buys_one_detail_line() {
        use ratatui::backend::TestBackend;
        let routes: Vec<eclipse_core::router::RouteInfo> = (0..7)
            .map(|i| eclipse_core::router::RouteInfo {
                name: format!("route-{i}"),
                label: format!("route-{i}"),
                model: "m".into(),
                endpoint: format!("http://box{i}/v1"),
            })
            .collect();
        let providers = eclipse_core::router::providers(&routes);
        let details = |height: u16| {
            let mut app = App::new(
                status::Status::new("m", "h:1", 1000, "/w".into()),
                "m",
                "/w",
                None,
            );
            app.open_providers(&providers, Some("route-0"));
            let mut term = ratatui::Terminal::new(TestBackend::new(100, height)).expect("term");
            term.draw(|f| draw(f, &app, 0, usize::MAX)).expect("draw");
            let screen = rows_of(&term).join("\n");
            for i in 0..7 {
                assert!(
                    screen.contains(&format!("route-{i}")),
                    "every name is drawn at {height} rows:\n{screen}"
                );
            }
            let shown: Vec<usize> = (0..7)
                .filter(|i| screen.contains(&format!("http://box{i}/v1")))
                .collect();
            (shown, screen)
        };
        let (at_thirteen, screen) = details(crate::tui::LIVE_HEIGHT);
        assert_eq!(
            at_thirteen,
            vec![0, 1, 2],
            "three spare rows buy the first three endpoints:\n{screen}"
        );
        let (at_fourteen, screen) = details(crate::tui::LIVE_HEIGHT + 1);
        assert_eq!(
            at_fourteen,
            vec![0, 1, 2, 3],
            "the fourth row buys the fourth, and the names do not move:\n{screen}"
        );
    }

    /// `#726`: below thirteen rows both lists give up rows rather than clipping, keep the keys
    /// line, and keep the count honest.
    #[test]
    fn a_twelve_row_region_draws_fewer_rows_in_both_lists_and_keeps_the_keys() {
        use ratatui::backend::TestBackend;
        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        app.input = "/".into();
        app.cursor = 1;
        app.refilter_menu();
        let mut term = ratatui::Terminal::new(TestBackend::new(100, 12)).expect("term");
        term.draw(|f| draw(f, &app, 0, usize::MAX)).expect("draw");
        let rows = rows_of(&term);
        let screen = rows.join("\n");
        let command_rows = rows
            .iter()
            .filter(|l| l.trim_start_matches([' ', '│', '›']).starts_with('/'))
            .count();
        assert_eq!(command_rows, 6, "one row fewer than at thirteen:\n{screen}");
        assert!(
            screen.contains("… 24 more"),
            "the count stays true:\n{screen}"
        );
        assert!(screen.contains("↑↓ choose"), "the keys survive:\n{screen}");
        assert!(screen.contains("❯"), "and so does the composer:\n{screen}");

        // The picker owns the keyboard and may cover the band, so it gets the frame less the
        // chrome: nine rows at twelve.
        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        app.open_models_from(None, (0..12).map(|i| format!("model-{i}")).collect());
        let mut term = ratatui::Terminal::new(TestBackend::new(100, 12)).expect("term");
        term.draw(|f| draw(f, &app, 0, usize::MAX)).expect("draw");
        let rows = rows_of(&term);
        let screen = rows.join("\n");
        let names = rows.iter().filter(|l| l.contains("model-")).count();
        assert_eq!(names, 9, "twelve minus the three chrome lines:\n{screen}");
        // `#3058`: the keys name `tab` as well now — it fills the word the cursor is on, and the
        // line never said so. The keys still survive the twelve-row region.
        assert!(
            screen.contains("↑↓/tab choose"),
            "the keys survive:\n{screen}"
        );
        assert!(screen.contains("esc close"), "and the way out:\n{screen}");
    }

    /// `#1973`: the box's height charges one row per name and one per detail line, so a label wider
    /// than the box used to wrap onto a second terminal row and push the last entries — and the key
    /// line under them — out of the box. Cut to the inner width, every name keeps its own row.
    #[test]
    fn a_picker_row_wider_than_its_box_wraps_nowhere() {
        use ratatui::backend::TestBackend;
        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        let long = "a-model-name-that-is-wider-than-the-box-is".repeat(3);
        app.open_models_from(None, (0..10).map(|i| format!("{i}-{long}")).collect());
        let mut term = ratatui::Terminal::new(TestBackend::new(80, 16)).expect("term");
        term.draw(|f| draw(f, &app, 0, usize::MAX)).expect("draw");
        let rows = rows_of(&term);
        let screen = rows.join("\n");
        assert!(
            screen.contains("↑↓ choose"),
            "the key line is still inside the box:\n{screen}"
        );
        let names = rows.iter().filter(|l| l.contains("a-model-name")).count();
        assert_eq!(
            names, 10,
            "a name wrapped onto a second row and hid another:\n{screen}"
        );
    }

    /// `#726`: a list is drawn inside the live region and printed nowhere. Opening it, closing it
    /// or scrolling it must leave every row above it — the transcript the region sits under —
    /// exactly as it was: a menu that wrote itself into the scrollback would append a copy of
    /// itself on every keystroke, and the scrollback cannot take it back.
    #[test]
    fn opening_and_scrolling_a_list_writes_nothing_above_it() {
        use ratatui::backend::TestBackend;
        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        app.blocks
            .push(Block::User("a line the reader is still reading".into()));
        let mut term = ratatui::Terminal::new(TestBackend::new(100, 24)).expect("term");
        term.draw(|f| draw(f, &app, 0, usize::MAX)).expect("draw");
        let closed = rows_of(&term);

        app.input = "/".into();
        app.cursor = 1;
        app.refilter_menu();
        term.draw(|f| draw(f, &app, 0, usize::MAX)).expect("draw");
        let opened = rows_of(&term);
        let top = opened
            .iter()
            .position(|l| l.contains("commands ·"))
            .expect("the box is drawn");
        assert!(top > 0, "there is a transcript above it to protect");
        assert_eq!(
            &closed[..top],
            &opened[..top],
            "opening the menu wrote into the rows above it"
        );

        // Scrolling it moves the window, not the scrollback.
        app.menu.as_mut().expect("up").cursor = 20;
        term.draw(|f| draw(f, &app, 0, usize::MAX)).expect("draw");
        let scrolled = rows_of(&term);
        assert_eq!(
            &closed[..top],
            &scrolled[..top],
            "scrolling the menu wrote into the rows above it"
        );
        assert_eq!(closed.len(), scrolled.len(), "the region's height is fixed");
    }

    /// `#689`: in a frame too short to afford a detail line per route, a route is one line — the
    /// count of rows and the count of lines are the same number again, so the key line survives.
    #[test]
    fn a_short_provider_picker_draws_one_line_per_route_and_keeps_its_key_line() {
        use ratatui::backend::TestBackend;
        let mut app = App::new(
            status::Status::new("inkling-2-mini", "h:1", 1000, "/w".into()),
            "inkling-2-mini",
            "/w",
            None,
        );
        let routes = vec![
            eclipse_core::router::RouteInfo {
                name: "local".into(),
                label: "local".into(),
                model: "inkling-2-mini".into(),
                endpoint: "http://127.0.0.1:18045/v1".into(),
            },
            eclipse_core::router::RouteInfo {
                name: "cloud".into(),
                label: "cloud".into(),
                model: "big".into(),
                endpoint: "https://ollama.example/v1".into(),
            },
        ];
        app.open_providers(&eclipse_core::router::providers(&routes), Some("local"));
        // Five rows of frame: three are the box's own chrome, so the list gets two lines — one per
        // route, and no line left for an endpoint. `#726` spends details after the names, so a
        // frame that cannot afford both shows the names.
        let mut term = ratatui::Terminal::new(TestBackend::new(80, 5)).expect("test terminal");
        term.draw(|f| draw(f, &app, 0, usize::MAX)).expect("draw");
        let rows = rows_of(&term);
        let screen = rows.join("\n");
        assert!(
            screen.contains("choose"),
            "the key line is clipped: {screen}"
        );
        for want in ["local", "cloud", "current"] {
            assert!(screen.contains(want), "{want:?} is missing: {screen}");
        }
        assert!(
            !screen.contains("127.0.0.1:18045"),
            "the endpoint needs a line the frame does not have: {screen}"
        );
    }

    /// The `/model` menu: the endpoint's list, arrow keys, the model in use marked, and the
    /// cursor already on it so Enter does not switch anything by accident.
    #[test]
    fn the_model_picker_lists_what_the_endpoint_serves_and_marks_the_one_in_use() {
        use ratatui::backend::TestBackend;
        let mut app = App::new(
            status::Status::new("inkling-2-mini", "h:1", 1000, "/w".into()),
            "inkling-2-mini",
            "/w",
            None,
        );
        app.set_models_from(
            None,
            vec![
                "gemma-4-12b".into(),
                "inkling-2-mini".into(),
                "qwen-3.8-27b".into(),
            ],
        );
        let picker = app.picker.as_ref().expect("the list is up");
        assert_eq!(picker.kind, crate::tui::app::PickerKind::Model);
        assert_eq!(picker.items.len(), 3);
        assert_eq!(
            picker.cursor, 1,
            "the cursor starts on the model in use, not on the first row"
        );
        assert_eq!(picker.items[1].note, "current");
        assert_eq!(picker.items[0].note, "");

        let mut term = ratatui::Terminal::new(TestBackend::new(72, 20)).expect("test terminal");
        term.draw(|f| draw(f, &app, 0, usize::MAX)).expect("draw");
        let screen: String = term
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(screen.contains("switch"), "{screen}");
        assert!(screen.contains("model"), "{screen}");
        assert!(screen.contains("3 served"), "{screen}");
        assert!(screen.contains("gemma-4-12b"), "{screen}");
        assert!(screen.contains("qwen-3.8-27b"), "{screen}");
        assert!(screen.contains("current"), "{screen}");
        // No session furniture in a model list.
        assert!(!screen.contains("stored"), "{screen}");
        assert!(!screen.contains("messages"), "{screen}");
        assert!(screen.contains("↑↓ choose"), "{screen}");

        // The `current` mark sits on the row of the model it marks, not a line below it.
        let buffer = term.backend().buffer();
        let area = buffer.area;
        let mut lines: Vec<String> = Vec::new();
        for y in area.y..area.y + area.height {
            let mut line = String::new();
            for x in area.x..area.x + area.width {
                line.push_str(buffer[(x, y)].symbol());
            }
            lines.push(line.trim_end().to_string());
        }
        let model_line = lines
            .iter()
            .find(|l| l.contains("inkling-2-mini"))
            .expect("the model row is on screen");
        assert!(
            model_line.contains("current"),
            "the current mark is on the model's own row: {model_line:?}"
        );
    }

    /// `#2995`: a turn that spent its iteration budget says what got done and offers nothing to
    /// press. The readout is where the terminal can offer one, and it draws `▶ continue (c)` for
    /// exactly that ending — an answer, a cancel or a finished job draws no such word.
    #[test]
    fn the_readout_offers_continue_only_after_a_budget_ended_turn() {
        use ratatui::backend::TestBackend;

        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        let readout_only = |app: &App| {
            let mut term = ratatui::Terminal::new(TestBackend::new(110, 1)).expect("test terminal");
            term.draw(|f| readout(f, app, f.area())).expect("draw");
            rows_of(&term).join("\n")
        };

        // An ordinary frame carries no offer, which is the ordinary case.
        assert!(
            !readout_only(&app).contains("continue"),
            "nothing to continue: {}",
            readout_only(&app)
        );

        app.budget_ended = true;
        let offered = readout_only(&app);
        assert!(
            offered.contains("▶ continue (c)"),
            "the offer and its key are on the bar: {offered:?}"
        );

        // The offer belongs to a settled turn: while a run is working there is nothing to press.
        app.running = true;
        assert!(
            !readout_only(&app).contains("continue"),
            "a run in flight draws no offer: {}",
            readout_only(&app)
        );
    }

    /// `#2995`: the press is `c`, it sends the same constant Telegram's button sends, and it is
    /// only a press while the offer is up — with a draft in the composer, `c` is a letter.
    #[test]
    fn c_sends_the_continue_prompt_and_is_a_letter_when_the_offer_is_not_up() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        let press = || KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE);

        // No offer: `c` is the first letter of a word.
        app.budget_ended = false;
        assert!(
            matches!(crate::tui::act(&mut app, press()), crate::tui::Action::None),
            "a plain `c` is not a press"
        );
        assert_eq!(app.input, "c", "it went into the line, where a letter goes");

        // The offer is up and the line is empty: the press sends the constant.
        app.input.clear();
        app.budget_ended = true;
        match crate::tui::act(&mut app, press()) {
            crate::tui::Action::Submit { text, bang } => {
                assert_eq!(
                    text,
                    eclipse_core::BUDGET_CONTINUE_PROMPT,
                    "the same prompt Telegram's ▶ Continue sends"
                );
                assert!(!bang, "a continuation is prose, not a shell line");
            }
            other => panic!("the press did not send: {other:?}"),
        }

        // A draft in the composer outranks the offer: `c` is a letter there too, and it lands at
        // the cursor like every other keystroke.
        app.budget_ended = true;
        app.input = "write ".to_string();
        app.cursor = app.input.chars().count();
        assert!(matches!(
            crate::tui::act(&mut app, press()),
            crate::tui::Action::None
        ));
        assert_eq!(app.input, "write c", "the letter went into the draft");
    }

    /// The screen, row by row, as a reader would see it.
    pub(super) fn rows_of(term: &ratatui::Terminal<ratatui::backend::TestBackend>) -> Vec<String> {
        let buffer = term.backend().buffer();
        let area = buffer.area;
        (area.y..area.y + area.height)
            .map(|y| {
                (area.x..area.x + area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect()
    }

    /// The badge is a standing row, not a note in the scrollback: it takes the top row of the
    /// live region, right-aligned, and the composer and the readout keep the rows they had.
    /// The row is only there while the install is behind — a current install pays nothing.
    #[test]
    fn the_update_badge_takes_one_row_and_never_displaces_the_readout() {
        use ratatui::backend::TestBackend;

        let mut app = App::new(
            status::Status::new("inkling-2-mini", "h:1", 327_680, "/w".into()),
            "inkling-2-mini",
            "/w",
            None,
        );
        app.update = Some(eclipse_core::update::Behind {
            installed: "0.7.0".into(),
            latest: "v0.8.0".into(),
        });
        let mut term = ratatui::Terminal::new(TestBackend::new(80, 24)).expect("test terminal");
        term.draw(|f| draw(f, &app, 0, usize::MAX)).expect("draw");

        let rows = rows_of(&term);
        assert!(
            rows[0].contains("↑ 0.8.0 available"),
            "the badge is on the first row, without the tag's v: {:?}",
            rows[0]
        );
        assert!(
            rows[0].trim_end().ends_with("eclipse upgrade"),
            "and it is right-aligned to the edge: {:?}",
            rows[0]
        );
        assert!(
            rows[0].chars().count() <= 80,
            "one row at eighty columns: {:?}",
            rows[0]
        );
        assert!(
            rows[23].contains("inkling-2-mini"),
            "the readout still names the model on the last row: {:?}",
            rows[23]
        );

        // A current install pays nothing: the row is gone, and nothing else moved with it.
        app.update = None;
        term.draw(|f| draw(f, &app, 0, usize::MAX)).expect("draw");
        let rows = rows_of(&term);
        assert!(
            !rows.iter().any(|r| r.contains("available")),
            "no badge, no row: {rows:?}"
        );
        assert!(
            rows[23].contains("inkling-2-mini"),
            "the readout is where it was: {:?}",
            rows[23]
        );
    }

    /// `#608`: a turn announces every call of a batch before it runs any of them, so the last
    /// block is not the only running one. The print boundary is the *first* unfinished block:
    /// everything before it is final, everything from it on may still change. Reading only the
    /// last one printed the batch's first two as permanent amber `⏺` and dropped their verdicts.
    #[test]
    fn a_batch_of_running_tool_calls_holds_the_boundary_at_the_first_unfinished_one() {
        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        fn call(n: u8, state: ToolState) -> Block {
            Block::Tool {
                call_id: format!("c{n}"),
                name: "read".into(),
                args: "{}".into(),
                state,
                output: String::new(),
                diff: Vec::new(),
            }
        }
        app.blocks.push(Block::User("three reads".into()));
        app.blocks.push(call(1, ToolState::Running));
        app.blocks.push(call(2, ToolState::Running));
        app.blocks.push(call(3, ToolState::Running));
        assert_eq!(
            finished_blocks(&app),
            1,
            "only the question is final while the batch runs"
        );

        // The first verdict arrives while the second is still running: the boundary stays put.
        app.blocks[1] = call(1, ToolState::Ok);
        app.blocks[3] = call(3, ToolState::Running);
        assert_eq!(
            finished_blocks(&app),
            2,
            "the second call is the boundary now"
        );

        // The last verdict arrives and the whole batch may be printed.
        app.blocks[2] = call(2, ToolState::Failed);
        app.blocks[3] = call(3, ToolState::Ok);
        assert_eq!(finished_blocks(&app), app.blocks.len());
    }

    /// `#609`: the approval box is drawn inside the ten-row live region, so its content has to
    /// fit eight inner lines. A `shell` command that wrapped to two lines pushed `Deny` — the
    /// only safe answer, and the one the cursor rests on — off the bottom, and the key hint too.
    #[test]
    fn a_long_command_in_the_approval_box_still_shows_every_answer_and_the_keys() {
        use ratatui::backend::TestBackend;
        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        let (tx, _rx) = tokio::sync::oneshot::channel();
        app.approval = Some(crate::tui::app::Approval::new(
            "shell".into(),
            format!(
                "git commit {} --message \"a summary nobody would cut\"",
                "-a".repeat(12)
            ),
            tx,
        ));
        let mut term =
            ratatui::Terminal::new(TestBackend::new(60, crate::tui::LIVE_HEIGHT)).expect("term");
        term.draw(|f| draw(f, &app, 0, usize::MAX)).expect("draw");
        let screen = rows_of(&term).join("\n");
        for want in ["Allow shell", "Allow once", "Deny", "enter confirm"] {
            assert!(
                screen.contains(want),
                "{want:?} is clipped out of: {screen}"
            );
        }
    }

    /// `#714`: the panel draws the question, its numbered rows and the decline, and escape answers
    /// it as declined — the key that means "no" everywhere else in this interface.
    #[test]
    fn the_question_panel_draws_its_rows_and_escape_declines() {
        use ratatui::backend::TestBackend;
        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        let asked = eclipse_core::question::Asked::parse(&serde_json::json!({
            "question": "Which crate owns the retry?",
            "options": [
                { "label": "eclipse-core", "description": "the loop's own retries" },
                { "label": "eclipse-gateway" },
            ],
        }))
        .unwrap();
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        app.asking = Some(crate::tui::app::Asking::new(asked, tx));
        let mut term =
            ratatui::Terminal::new(TestBackend::new(70, crate::tui::LIVE_HEIGHT)).expect("term");
        term.draw(|f| draw(f, &app, 0, usize::MAX)).expect("draw");
        let screen = rows_of(&term).join("\n");
        for want in [
            "Which crate owns the retry?",
            "1. eclipse-core",
            "2. eclipse-gateway",
            "decline",
            "enter answer",
            "esc",
        ] {
            assert!(screen.contains(want), "{want:?} is missing from:\n{screen}");
        }
        assert!(
            !screen.contains(" › 1."),
            "the cursor does not rest on option 1:\n{screen}"
        );

        // Escape answers it, and the answer is a decline with a reason.
        crate::tui::act(
            &mut app,
            ratatui::crossterm::event::KeyEvent::from(ratatui::crossterm::event::KeyCode::Esc),
        );
        assert!(app.asking.is_none(), "the panel closed");
        assert_eq!(
            rx.try_recv().expect("an answer"),
            eclipse_core::question::Answer::Declined("escape was pressed in the panel".to_string())
        );
    }

    /// `#609`, the picker half: the frame is seven lines, not six, and the row count now spends
    /// only what is left. A full list used to claim one row more than it had and cut the key line.
    #[test]
    fn a_full_model_picker_still_shows_its_key_line() {
        use ratatui::backend::TestBackend;
        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        app.open_models_from(None, (0..12).map(|i| format!("model-{i}")).collect());
        let mut term =
            ratatui::Terminal::new(TestBackend::new(80, crate::tui::LIVE_HEIGHT)).expect("term");
        term.draw(|f| draw(f, &app, 0, usize::MAX)).expect("draw");
        let screen = rows_of(&term).join("\n");
        assert!(
            screen.contains("choose"),
            "the key line is clipped: {screen}"
        );
        assert!(
            screen.contains("model-0"),
            "and the rows are still there: {screen}"
        );
    }

    /// `#713`: the background panel is nothing at zero, one line when collapsed, and one row per
    /// run when opened — drawn from the same rows the REPL's table and the dashboard's table print.
    #[test]
    fn the_background_panel_is_nothing_at_zero_and_one_line_collapsed() {
        use ratatui::backend::TestBackend;
        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        let mut term =
            ratatui::Terminal::new(TestBackend::new(80, crate::tui::LIVE_HEIGHT)).expect("term");
        term.draw(|f| draw(f, &app, 0, usize::MAX)).expect("draw");
        assert!(
            !rows_of(&term).join("\n").contains("background"),
            "an install that never used /bg gains no line"
        );

        app.set_task_rows(vec![
            eclipse_core::tasks::Row {
                session: "111-1-0".into(),
                state: "running",
                alive: true,
                pid: 42,
                age: "2m".into(),
                last: "tool shell".into(),
                prompt: "watch the build".into(),
                detail: String::new(),
            },
            eclipse_core::tasks::Row {
                session: "222-2-0".into(),
                state: "running",
                alive: true,
                pid: 43,
                age: "1h".into(),
                last: "replied".into(),
                prompt: "an old run".into(),
                detail: String::new(),
            },
        ]);
        term.draw(|f| draw(f, &app, 0, usize::MAX)).expect("draw");
        let screen = rows_of(&term).join("\n");
        assert!(
            screen.contains("background · 2 · 2 running"),
            "the collapsed line counts what it holds: {screen}"
        );
        assert!(
            !screen.contains("111-1-0"),
            "collapsed is one line, not the rows: {screen}"
        );

        app.set_section_open(eclipse_core::panel::Kind::Background, true);
        term.draw(|f| draw(f, &app, 0, usize::MAX)).expect("draw");
        let screen = rows_of(&term).join("\n");
        assert!(
            screen.contains("111-1-0"),
            "opened, the row is there: {screen}"
        );
        assert!(
            screen.contains("running") && screen.contains("2 running"),
            "{screen}"
        );
        assert!(
            screen.contains("tool shell"),
            "and what it last did: {screen}"
        );
    }

    /// `#657`: the plan is a panel above the prompt — the summary line every surface prints, then
    /// the steps still to do — and the call that wrote it stays the one line every tool call gets.
    /// The list is never drawn into the transcript: a `plan` call there would scroll away and grow
    /// a second copy of itself on the next read.
    #[test]
    fn the_plan_panel_says_where_the_job_is_and_the_call_stays_one_line() {
        use eclipse_core::plans::{Item, Plan, Status as Step};

        let mut a = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        a.blocks.clear();
        assert!(panel_lines(&a, 80, 8).is_empty(), "no plan, no panel");

        // The call row: one line, and its prose output is kept for the log, not the pane.
        a.blocks.push(Block::Tool {
            call_id: "c1".into(),
            name: "plan".into(),
            args: r##"{"items":[{"id":"550","content":"#550 the header"}]}"##.into(),
            state: ToolState::Ok,
            output:
                "plan 1/4 · next #551\n[~] 551 #551 the writer\n[ ] 552 #552 the panel\nrevision \
                     4"
                .into(),
            diff: Vec::new(),
        });
        a.set_plan(Some(Plan {
            revision: 4,
            items: vec![
                Item::new("550", "#550 the header", Step::Done),
                Item::new("551", "#551 the writer", Step::InProgress),
                Item::new("552", "#552 the panel", Step::Pending),
                Item::new("553", "#553 the docs", Step::Pending),
                Item::new("554", "#554 the release", Step::Pending),
            ],
        }));

        let panel = text_of(&panel_lines(&a, 80, 8));
        assert!(
            panel.contains("plan 1/5 \u{00b7} next #551"),
            "the same words the status line prints: {panel}"
        );
        assert!(panel.contains("#551 the writer"), "{panel}");
        assert!(panel.contains("#552 the panel"), "{panel}");
        assert!(
            !panel.contains("#550 the header"),
            "a finished step is not in the panel: {panel}"
        );
        // Five steps with one finished: three of the four left are shown and the fourth is
        // counted, so the panel cannot pretend the list is shorter than it is.
        assert!(panel.contains("+1 more step(s)"), "{panel}");

        let transcript = text_of(&transcript_lines(&a, 80, 24));
        assert!(
            transcript.contains("Planning, 1 step"),
            "the call is one line, in `present`'s words: {transcript}"
        );
        assert!(
            !transcript.contains("#551 the writer"),
            "the output is not drawn into the transcript: {transcript}"
        );
    }

    /// A cleared plan takes the panel away with it: the region above the prompt is the list, and an
    /// empty region is what "no list" has to look like on a surface reprinted every frame.
    #[test]
    fn a_cleared_plan_draws_no_panel() {
        let mut a = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        a.set_plan(Some(eclipse_core::plans::Plan::default()));
        assert!(
            panel_lines(&a, 80, 8).is_empty(),
            "an empty plan is no panel"
        );
    }

    // ---- `#723`: the panel above the composer ------------------------------------------------

    fn panel_task(session: &str, state: &'static str, alive: bool) -> eclipse_core::tasks::Row {
        eclipse_core::tasks::Row {
            session: session.into(),
            state,
            alive,
            pid: 42,
            age: "2m".into(),
            last: "tool shell".into(),
            prompt: "watch the build".into(),
            detail: String::new(),
        }
    }

    fn panel_child(
        route: &str,
        session: &str,
        failed: bool,
    ) -> eclipse_core::tools_delegate::ChildRun {
        eclipse_core::tools_delegate::ChildRun {
            route: route.into(),
            session_id: session.into(),
            prompt_tokens: Some(100),
            completion_tokens: Some(10),
            iterations: 2,
            failed,
            partial: false,
        }
    }

    /// Eight steps, `done` of them finished — the shape the geometry is specified at.
    fn panel_plan(steps: usize, done: usize) -> eclipse_core::plans::Plan {
        use eclipse_core::plans::Status as Step;
        eclipse_core::plans::Plan {
            revision: 1,
            items: (0..steps)
                .map(|i| {
                    eclipse_core::plans::Item::new(
                        &format!("{}", 550 + i),
                        &format!("#{} the step", 550 + i),
                        if i < done { Step::Done } else { Step::Pending },
                    )
                })
                .collect(),
        }
    }

    /// A flare run as the ledger keeps it, for the panel's third section (`#1166`).
    fn panel_flare(id: &str, state: &'static str) -> eclipse_core::session::FlareRunRow {
        eclipse_core::session::FlareRunRow {
            id: id.into(),
            task: "audit the docs".into(),
            state: state.into(),
            routes: vec!["fast".into(), "slow".into()],
            jobs: 2,
            parent: Some("111-1-0".into()),
            started_ms: 1,
            finished_ms: (state != "running").then_some(2),
            prompt_tokens: Some(400),
            completion_tokens: Some(40),
            iterations: 3,
        }
    }

    /// A session with one of everything: a plan, background runs, flare runs, two waiting messages
    /// and two children, one of which failed.
    fn panel_app() -> App {
        let mut app = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        app.set_plan(Some(panel_plan(8, 1)));
        app.set_task_rows(vec![
            panel_task("111-1-0", "running", true),
            panel_task("222-2-0", "died", false),
        ]);
        app.set_flare_rows(vec![
            panel_flare("run-1", "running"),
            panel_flare("run-2", "failed"),
        ]);
        // `#1183`: the panel is drawn on one session's screen, and the rows are that session's
        // runs — the one `panel_flare` fires them from (its `parent`).
        app.session = Some("111-1-0".into());
        app.queued = vec![
            "check the tests first".into(),
            "and then the changelog".into(),
        ];
        app.children = vec![
            panel_child("fast", "333-3-0", false),
            panel_child("big", "444-4-0", true),
        ];
        app
    }

    fn frame_of(app: &App, width: u16, height: u16) -> Vec<String> {
        use ratatui::backend::TestBackend;
        let mut term = ratatui::Terminal::new(TestBackend::new(width, height)).expect("term");
        term.draw(|f| draw(f, app, 0, usize::MAX)).expect("draw");
        rows_of(&term)
    }

    /// `#723`: five headers, in the fixed order, for a session that has one of everything — and a
    /// session with one section draws one header and no empty ones. `#1166`: the flare runs are the
    /// third of them.
    #[test]
    fn the_panel_draws_five_headers_in_the_fixed_order_and_only_the_ones_with_content() {
        let app = panel_app();
        let rows = frame_of(&app, 110, 30);
        let screen = rows.join("\n");
        let at = |needle: &str| {
            rows.iter()
                .position(|r| r.contains(needle))
                .unwrap_or_else(|| panic!("no {needle:?} header:\n{screen}"))
        };
        assert!(
            at("plan 1/8") < at("background ·")
                && at("background ·") < at("flares ·")
                && at("flares ·") < at("queued ·")
                && at("queued ·") < at("delegates ·"),
            "the fixed order is plan, background, flares, queued, delegates:\n{screen}"
        );
        // The five counts, in the words the surfaces already use.
        for want in [
            "plan 1/8 · next #551",
            "background · 2 · 1 running · 1 died",
            "flares · 2 · 1 running · 1 failed",
            "queued · 2",
            "delegates · 2 · 1 failed",
        ] {
            assert!(screen.contains(want), "{want:?} is missing:\n{screen}");
        }

        // One section, one header: the other three draw nothing at all.
        let mut one = App::new(
            status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        one.set_plan(Some(panel_plan(3, 0)));
        let screen = frame_of(&one, 110, crate::tui::LIVE_HEIGHT).join("\n");
        assert!(screen.contains("plan 0/3"), "{screen}");
        for empty in ["background", "flares", "queued", "delegates"] {
            assert!(
                !screen.contains(empty),
                "an empty {empty} section drew a header:\n{screen}"
            );
        }
    }

    /// `#1166`: a flare run is drawn in the panel above the prompt — the run id and its state, on
    /// the row, with no tab opened and no command typed — and a failed run opens the section by
    /// itself. The id on the row is what a front stops it by.
    #[test]
    fn the_panel_draws_a_flare_run_and_a_failed_one_opens_the_section() {
        let mut app = panel_app();
        app.panel_open = [false; 5];
        let screen = frame_of(&app, 110, 30).join("\n");
        // A tight frame spends the flare section's one row on the news: the failed run.
        let failed = screen
            .lines()
            .find(|l| l.contains("run-2"))
            .unwrap_or_else(|| panic!("the failed flare is not named:\n{screen}"));
        assert!(failed.contains("failed"), "{failed}");
        assert!(
            screen.lines().any(|l| l.contains("▾ flares")),
            "a failed run is news: the section opens itself\n{screen}"
        );

        // Whole, both rows are drawn, in the ledger's order, with the state the run wrote down.
        let whole = text_of(&panel_lines(&app, 120, 20));
        for want in [
            "flares · 2 · 1 running · 1 failed",
            "run-1",
            "run-2",
            "2 flare(s)",
            "fast, slow",
            "440 tok",
        ] {
            assert!(whole.contains(want), "{want:?} is missing:\n{whole}");
        }
        let running = whole
            .lines()
            .find(|l| l.contains("run-1"))
            .unwrap_or_else(|| panic!("the running flare is not named:\n{whole}"));
        assert!(running.contains("running"), "{running}");

        // The row a person would stop carries the id, and only the running one does: a finished
        // run has nothing left to stop.
        let sections = eclipse_core::panel::sections(
            app.plan.as_ref(),
            &app.tasks,
            &app.queued,
            &app.children,
            &app.flares,
            eclipse_core::panel::Scope::Session(app.session.as_deref()),
        );
        let flares = sections
            .iter()
            .find(|s| s.kind == eclipse_core::panel::Kind::Flare)
            .expect("a flare section");
        assert_eq!(flares.stop_of(&flares.rows[0]), Some("run-1"));
        assert_eq!(flares.stop_of(&flares.rows[1]), None);
    }

    /// `#723`: the geometry the issue names — thirty rows, an eight-step plan, five background
    /// runs, three children and two queued messages — asserted on the frame, not by eyeballing.
    /// The composer, the rule and the readout are on screen and the transcript keeps a third.
    #[test]
    fn thirty_rows_keep_the_composer_the_rule_the_readout_and_a_third_for_the_transcript() {
        let mut app = panel_app();
        app.set_plan(Some(panel_plan(8, 0)));
        app.set_task_rows(
            (0..5)
                .map(|i| panel_task(&format!("{i}11-1-0"), "running", true))
                .collect(),
        );
        app.children = (0..3)
            .map(|i| panel_child("fast", &format!("{i}33-3-0"), i == 2))
            .collect();
        // Everything asked for: the whole stack, at its tallest.
        app.panel_open = [true; 5];

        let rows = frame_of(&app, 120, 30);
        let screen = rows.join("\n");
        let composer = rows
            .iter()
            .position(|r| r.contains("❯"))
            .unwrap_or_else(|| panic!("the composer is off screen:\n{screen}"));
        let rule_at = rows[..composer]
            .iter()
            .rposition(|r| r.trim_start().starts_with('─'))
            .unwrap_or_else(|| panic!("the rule is off screen:\n{screen}"));
        assert!(
            rows.iter().skip(composer + 1).any(|r| r.contains("ctx ")),
            "the readout is off screen:\n{screen}"
        );
        let panel_top = rows
            .iter()
            .position(|r| r.contains("plan 0/8"))
            .unwrap_or_else(|| panic!("the panel is off screen:\n{screen}"));
        assert!(
            panel_top >= 10,
            "the transcript keeps at least a third of thirty rows, and got {panel_top}:\n{screen}"
        );
        assert!(
            rule_at - panel_top <= 10,
            "the panel is one budget: {} rows is more than its share:\n{screen}",
            rule_at - panel_top
        );
        assert_eq!(
            rule_at + 3,
            rows.len(),
            "the rule, the composer and the readout take the last three rows"
        );
    }

    /// `#723`: a section with news opens itself and names the row — a `died` task and a `failed`
    /// child — with no keystroke at all.
    #[test]
    fn a_died_task_and_a_failed_child_open_their_section_and_name_the_row() {
        let mut app = panel_app();
        app.panel_open = [false; 5];
        let screen = frame_of(&app, 110, 30).join("\n");
        let died = screen
            .lines()
            .find(|l| l.contains("222-2-0"))
            .unwrap_or_else(|| panic!("the died task is not named:\n{screen}"));
        assert!(died.contains("died"), "{died}");
        let failed = screen
            .lines()
            .find(|l| l.contains("444-4-0"))
            .unwrap_or_else(|| panic!("the failed child is not named:\n{screen}"));
        assert!(failed.contains("failed"), "{failed}");
        // Both sections opened themselves: a fold mark with rows behind it.
        assert!(
            screen.lines().any(|l| l.contains("▾ background")),
            "the background section stayed shut:\n{screen}"
        );
        assert!(
            screen.lines().any(|l| l.contains("▾ delegates")),
            "the delegates section stayed shut:\n{screen}"
        );
    }

    /// `#723`: the queued section lists the words of each waiting message, and a message leaves the
    /// list at the moment the run reads it.
    #[test]
    fn the_queued_section_lists_the_words_and_a_read_message_leaves_it() {
        let mut app = panel_app();
        app.children.clear();
        app.set_task_rows(Vec::new());
        let screen = frame_of(&app, 110, 30).join("\n");
        assert!(screen.contains("check the tests first"), "{screen}");
        assert!(screen.contains("and then the changelog"), "{screen}");

        // The run reads the first one: its `Steered` event carries the words, and the list is what
        // it says is left.
        app.on_event(crate::tui::AgentEvent::Steered {
            text: "check the tests first".into(),
            pending: 1,
        });
        let screen = frame_of(&app, 110, 30).join("\n");
        assert!(
            !screen.contains("check the tests first"),
            "the message the run read is still listed:\n{screen}"
        );
        assert!(screen.contains("and then the changelog"), "{screen}");
        assert!(screen.contains("queued · 1"), "{screen}");
    }

    /// `#723`: a section folds to one line, opens, and folds again — the same section, the same
    /// header, and its rows come back.
    #[test]
    fn a_section_folds_to_one_line_opens_and_folds_again() {
        let mut app = panel_app();
        app.set_plan(None);
        app.queued.clear();
        app.children.clear();
        app.set_task_rows(vec![
            panel_task("111-1-0", "running", true),
            panel_task("222-2-0", "running", true),
        ]);
        app.set_section_open(eclipse_core::panel::Kind::Background, true);
        let open = frame_of(&app, 110, crate::tui::LIVE_HEIGHT).join("\n");
        assert!(
            open.contains("111-1-0") && open.contains("222-2-0"),
            "{open}"
        );

        app.set_section_open(eclipse_core::panel::Kind::Background, false);
        let folded = frame_of(&app, 110, crate::tui::LIVE_HEIGHT).join("\n");
        assert!(folded.contains("background · 2 · 2 running"), "{folded}");
        assert!(
            !folded.contains("111-1-0"),
            "a folded section still draws its rows:\n{folded}"
        );

        app.set_section_open(eclipse_core::panel::Kind::Background, true);
        let again = frame_of(&app, 110, crate::tui::LIVE_HEIGHT).join("\n");
        assert!(again.contains("111-1-0"), "{again}");
    }

    /// `#723`: the region never takes a key. With an approval up, `enter` answers the approval and
    /// the panel does not move; on a collapsed header with nothing up, `enter` does nothing at all.
    #[test]
    fn the_panel_takes_no_key_with_an_approval_up_or_on_a_collapsed_header() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent};
        let mut app = panel_app();
        app.panel_open = [false; 5];

        // A collapsed header, no approval: `enter` has nothing to act on. The line is empty, so it
        // is not a turn either, and the panel's state is exactly where it was.
        let before = app.panel_open;
        let action = crate::tui::act(&mut app, KeyEvent::from(KeyCode::Enter));
        assert!(
            matches!(action, crate::tui::Action::None),
            "enter reached past the composer"
        );
        assert_eq!(app.panel_open, before, "the panel took a key");

        // An approval is up: `enter` confirms it — the approval owns the keyboard, and the panel
        // stays a read-out in the same frame.
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        app.approval = Some(crate::tui::app::Approval::new(
            "shell".into(),
            "rm -rf build".into(),
            tx,
        ));
        let before = app.panel_open;
        let action = crate::tui::act(&mut app, KeyEvent::from(KeyCode::Enter));
        assert!(matches!(action, crate::tui::Action::None));
        assert!(app.approval.is_none(), "the approval took the key");
        assert!(rx.try_recv().is_ok(), "and was answered by it");
        assert_eq!(app.panel_open, before, "the panel moved under an approval");
    }
}

#[cfg(test)]
mod run_clock_tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn app_running_since(launch_ago: Duration, run_ago: Option<Duration>) -> App {
        let mut app = App::new(
            crate::status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        // The process has been up for a while: exactly the state the old code mistook for a run
        // clock.
        app.status.started = Instant::now() - launch_ago;
        match run_ago {
            Some(ago) => {
                app.running = true;
                app.run_started = Some(Instant::now() - ago);
            }
            None => {
                app.running = false;
                app.run_started = None;
            }
        }
        app
    }

    /// `#759`: the bar said ` · 312.4s` the instant a run began, because it timed the process, not
    /// the run. The two numbers have to be different numbers.
    #[test]
    fn the_run_clock_measures_the_run_and_not_the_launch() {
        let app = app_running_since(Duration::from_secs(312), Some(Duration::from_secs(2)));
        let shown = run_seconds(&app).expect("a run in flight has a clock");
        assert!(
            (1.5..4.0).contains(&shown),
            "the run is two seconds old, the bar said {shown}s"
        );
        assert!(
            shown < app.status.started.elapsed().as_secs_f64(),
            "the bar is timing the process again"
        );
    }

    #[test]
    fn an_idle_pane_has_no_run_clock() {
        let mut app = app_running_since(Duration::from_secs(90), None);
        assert_eq!(run_seconds(&app), None);
        // A finished run clears its clock rather than leaving the last one on the bar.
        app.running = true;
        app.run_started = Some(Instant::now());
        app.on_done(Ok(Default::default()));
        assert_eq!(run_seconds(&app), None);
        assert!(app.run_started.is_none());
    }
}

/// `#758`: what a frame draws, and what it costs.
#[cfg(test)]
mod layout_tests {
    use super::*;

    /// `#758`: the window used to lay the whole transcript out and then throw away everything
    /// above `printed`. What it draws must not change; only the amount of work may.
    #[test]
    fn the_tail_of_the_transcript_is_the_same_lines_as_the_whole_laid_out() {
        let mut a = App::new(
            crate::status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        a.blocks.push(Block::User("first question".into()));
        a.blocks.push(Block::Reply {
            text: "an answer".into(),
            done: true,
        });
        a.blocks.push(Block::User("second question".into()));
        a.blocks.push(Block::Reply {
            text: "the answer in flight".into(),
            done: false,
        });
        a.blocks.push(Block::User("third".into()));
        a.blocks.push(Block::Tool {
            call_id: "c1".into(),
            name: "read_file".into(),
            args: "{}".into(),
            state: crate::tui::app::ToolState::Ok,
            output: "fn main() {}".into(),
            diff: Vec::new(),
        });

        for (from, to) in [(0, 6), (2, 6), (3, 6), (4, 5), (5, 6), (6, 6)] {
            let whole = transcript_lines(&a, 40, 20);
            let want: Vec<_> = whole
                .into_iter()
                .skip(line_offset_of(&a, from, 40, 20))
                .take(
                    line_offset_of(&a, to, 40, 20).saturating_sub(line_offset_of(&a, from, 40, 20)),
                )
                .collect();
            let got = transcript_lines_between(&a, from, to, 40, 20);
            assert_eq!(
                got.len(),
                want.len(),
                "a window {from}..{to} drew {} lines where the whole transcript has {}",
                got.len(),
                want.len()
            );
            for (i, (g, w)) in got.iter().zip(want.iter()).enumerate() {
                assert_eq!(g, w, "line {i} of the window {from}..{to} differs");
            }
        }
    }

    /// The other half of `#758`: a frame in a long session must not cost more than a frame in a
    /// short one. Measured as a ratio, because a single frame is too fast to time reliably — two
    /// thousand blocks of history against one block is a difference no scheduler noise can hide.
    #[test]
    fn a_frame_does_not_get_more_expensive_as_the_session_grows() {
        let mut a = App::new(
            crate::status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        for i in 0..2000 {
            a.blocks.push(Block::User(format!("question {i}")));
            a.blocks.push(Block::Reply {
                text: format!("answer {i}"),
                done: true,
            });
        }
        let last = a.blocks.len();

        let time = |from: usize| {
            let started = std::time::Instant::now();
            for _ in 0..20 {
                let _ = transcript_lines_between(&a, from, last, 80, 24);
            }
            started.elapsed()
        };
        let tail_first = time(last - 2);
        let tail_last = time(0);
        assert!(
            tail_first * 10 < tail_last,
            "drawing the last turn ({tail_first:?}) is not an order of magnitude cheaper than \
                 laying out 4000 blocks ({tail_last:?}): the window is still layouting history"
        );
    }

    /// `#948`: at every width the frame is given, no drawn row is wider than it. The bar used to be
    /// drawn at widths of one and two cells, where it is itself wider than the pane, and the indent
    /// alone overflowed there too — both are now dropped rather than drawn past the edge.
    #[test]
    fn a_code_fence_never_draws_a_row_wider_than_the_pane() {
        let text = "before\n```\nlet long_name = 1;\n```\nafter";
        for width in 1..=8usize {
            let lines = reply_fragment(text, 0, width);
            assert!(!lines.is_empty(), "width {width} drew nothing");
            for line in &lines {
                let cells: usize = line
                    .spans
                    .iter()
                    .map(|span| span.content.chars().count())
                    .sum();
                assert!(
                    cells <= width,
                    "width {width}: {cells} cells in {:?}",
                    line.spans
                        .iter()
                        .map(|span| span.content.as_ref())
                        .collect::<String>()
                );
            }
        }
    }

    /// The bar is still on every row of a wrapped code block at a normal width (`#918`).
    #[test]
    fn the_gutter_survives_the_narrow_width_guard() {
        let text = "```\nlet long_name_here = 1;\n```";
        let lines = reply_fragment(text, 0, 20);
        let code_rows: Vec<String> = lines
            .iter()
            .skip(1)
            .take_while(|line| {
                line.spans.iter().any(|span| span.content.contains('│'))
                    || line.spans.iter().all(|span| span.content.trim().is_empty())
            })
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect();
        assert!(code_rows.len() > 1, "the line should wrap: {code_rows:?}");
        assert!(
            code_rows.iter().all(|row| row.contains('│')),
            "every wrapped row keeps the bar: {code_rows:?}"
        );
    }
}

/// `#2912`, `#2918`, `#2921`, `#2930`: what the two rows under a card say, and the row the card
/// lands on. A frame, not a string, because every one of these is a claim about what is drawn on
/// screen — a card spliced into the rule, a hint that names keys the card does not take, a
/// composer row that contradicts the box above it.
#[cfg(test)]
mod under_a_card_tests {
    use super::*;

    fn app_with_model() -> App {
        App::new(
            crate::status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        )
    }

    fn approval_app() -> App {
        let mut app = app_with_model();
        let (tx, _rx) = tokio::sync::oneshot::channel();
        app.approval = Some(app::Approval::new(
            "shell".into(),
            "rm -f /tmp/some_thing".into(),
            tx,
        ));
        app
    }

    fn asking_app() -> App {
        let mut app = app_with_model();
        let asked = eclipse_core::question::Asked::parse(&serde_json::json!({
            "question": "Which crate owns the retry?",
            "options": [{ "label": "eclipse-core" }, { "label": "eclipse-web" }],
        }))
        .unwrap();
        let (tx, _rx) = tokio::sync::oneshot::channel();
        app.asking = Some(app::Asking::new(asked, tx));
        // A question card is a run stopped on a call, so the run is in flight: that is the state
        // in which the composer row has a hint of its own to be wrong about.
        app.running = true;
        app
    }

    fn frame(app: &App, w: u16, h: u16) -> Vec<String> {
        use ratatui::backend::TestBackend;
        let mut term = ratatui::Terminal::new(TestBackend::new(w, h)).expect("test terminal");
        term.draw(|f| draw(f, app, 0, usize::MAX)).expect("draw");
        crate::tui::view::tests::rows_of(&term)
    }

    /// `#2912`: at the thirteen rows the live region is, an approval card's bottom border lands on
    /// the row the separator rule is drawn on, and the rounded `╰───╯` came out in the middle of a
    /// `─────` rule running past both ends of it. The card's own border is the only thing on that
    /// stretch of the row now.
    #[test]
    fn a_card_that_lands_on_the_rule_row_does_not_draw_the_rule_through_itself() {
        let app = approval_app();
        let rows = frame(&app, 110, crate::tui::LIVE_HEIGHT);
        // The rule row this card lands on: nothing but the card's own border is drawn on it, so
        // the row opens with the card's corner and ends with the other one. The old frame read
        // `─────╰─────╯─────` here — a rule running out past both corners of the card.
        let bottom = rows
            .iter()
            .find(|r| r.contains('╰'))
            .unwrap_or_else(|| panic!("the card's bottom edge is gone: {rows:?}"));
        assert!(
            bottom.trim_start().starts_with('╰') && bottom.trim_end().ends_with('╯'),
            "something else is drawn on the card's own bottom row: {bottom:?}"
        );
        // The card is still whole, with the safe answer and its keys on it.
        let screen = rows.join("\n");
        assert!(
            screen.contains("Deny"),
            "the safe answer is gone:\n{screen}"
        );
        assert!(
            screen.contains("1-4 y/n"),
            "the keys row is gone with it:\n{screen}"
        );

        // No card, no giving way: the rule is still full width when the frame has room for it to
        // sit below the box instead of through it.
        let rows = frame(&app, 110, 30);
        let rules: Vec<&String> = rows
            .iter()
            .filter(|r| r.trim().chars().all(|c| c == '─') && r.trim().len() > 10)
            .collect();
        assert_eq!(rules.len(), 1, "the full-width rule is gone: {rows:?}");
    }

    /// `#2918`: `1`, `2` and `3` answer the card and `y`/`n` do the two ends of that — the footer
    /// named neither. `act()` is where the binding lives, so the card is what has to print it.
    #[test]
    fn the_approval_card_names_the_number_keys_and_the_letters_that_answer_it() {
        let app = approval_app();
        let rows = frame(&app, 110, crate::tui::LIVE_HEIGHT);
        let screen = rows.join("\n");
        for want in ["1-4", "y/n", "esc deny"] {
            assert!(
                screen.contains(want),
                "the card never says {want:?}, so nobody knows the key exists:\n{screen}"
            );
        }
        // The composer row under it says the same thing in the same words.
        let composer_row = rows
            .iter()
            .find(|r| r.contains("waiting for a decision"))
            .unwrap_or_else(|| panic!("the composer row is gone:\n{screen}"));
        assert!(
            composer_row.contains("y / n"),
            "the composer row still answers to the old key set: {composer_row:?}"
        );
    }

    /// `#3051`: the composer row named half the keys that answer a call which can delete files —
    /// `1-4`, `enter` and `esc` were on the card and missing here. The row is what a person reads at
    /// the line they are typing on, so it has to name the same set.
    #[test]
    fn the_composer_row_under_an_approval_names_every_key_the_card_offers() {
        let app = approval_app();
        let rows = frame(&app, 110, crate::tui::LIVE_HEIGHT);
        let composer_row = rows
            .iter()
            .find(|r| r.contains("waiting for a decision"))
            .unwrap_or_else(|| panic!("the composer row is gone: {rows:?}"));
        for want in ["1-4", "y", "n", "enter", "esc"] {
            assert!(
                composer_row.contains(want),
                "the composer row never says {want:?}, a key the card above it takes: \
                 {composer_row:?}"
            );
        }
    }

    /// `#3051`: a masked secret prompt is raised while the call it belongs to is running, so the
    /// composer row underneath was busy — and said `esc stops the run` under a card whose `esc`
    /// declines the password instead. Two answers on one screen, and the wrong one at the line.
    #[test]
    fn the_composer_row_under_a_secret_prompt_says_what_esc_does_there() {
        let mut app = app_with_model();
        let (tx, _rx) = tokio::sync::oneshot::channel();
        app.secret = Some(app::SecretPrompt::new(
            eclipse_core::question::SecretAsked::new("the API token for the registry", "shell"),
            tx,
        ));
        // A secret prompt only ever appears mid-call: that is why the old row fell through to the
        // running hint rather than to the placeholder.
        app.running = true;
        let rows = frame(&app, 110, crate::tui::LIVE_HEIGHT);
        let screen = rows.join("\n");
        assert!(
            !screen.contains("esc stops the run"),
            "the composer row still claims esc stops the run:\n{screen}"
        );
        // The composer's own row, not the card's footer: the card has said `esc decline` all along.
        let composer_row = rows
            .iter()
            .find(|r| r.contains('❯'))
            .unwrap_or_else(|| panic!("the composer row is gone:\n{screen}"));
        assert!(
            composer_row.contains("esc declines"),
            "the composer row says nothing about what esc does here: {composer_row:?}"
        );
    }

    /// `#3051`: the hardware cursor was hidden under an approval and a run and nowhere else, so it
    /// stayed blinking in the composer behind `/new`, a picker or the help page — over a line whose
    /// keys go to the modal. The `/` menu is not one of those: the line under it still takes text.
    #[test]
    fn the_hardware_cursor_is_hidden_behind_every_modal_and_shown_at_the_plain_line() {
        use ratatui::backend::TestBackend;

        let cursor_shown = |app: &App| -> bool {
            let mut term = ratatui::Terminal::new(TestBackend::new(100, crate::tui::LIVE_HEIGHT))
                .expect("test terminal");
            term.draw(|f| draw(f, app, 0, usize::MAX)).expect("draw");
            term.backend().cursor_visible()
        };

        // No modal: the cursor sits in the line a person is typing on.
        let idle = app_with_model();
        assert!(
            cursor_shown(&idle),
            "the cursor is gone from the bare composer"
        );

        // The `/` command menu is drawn beside the line, not over it — the line still takes text.
        let mut menu = app_with_model();
        menu.input = "/he".into();
        menu.cursor = 3;
        menu.refilter_menu();
        assert!(menu.menu.is_some(), "the menu did not open");
        assert!(
            cursor_shown(&menu),
            "the command menu is not a modal: the line under it still has the cursor"
        );

        // Each modal owns the keyboard, so the cursor does not blink in the composer behind it.
        let mut with_confirm = app_with_model();
        with_confirm.confirm_new = Some(app::NewConfirm::new());
        let mut with_picker = app_with_model();
        with_picker.set_sessions(vec![app::Picked {
            id: "s1".into(),
            title: Some("a session".into()),
            note: String::new(),
            ago: "1m".into(),
            messages: 2,
            preview: "hello".into(),
        }]);
        let mut with_help = app_with_model();
        with_help.help = Some(app::Help::new("a page of keys", 60, 10));
        for (name, app) in [
            ("the /new confirmation", &with_confirm),
            ("a picker", &with_picker),
            ("the help page", &with_help),
        ] {
            assert!(
                !cursor_shown(app),
                "the hardware cursor is still blinking behind {name}"
            );
        }
    }

    /// `#2921`: under a `question` card the composer row read `esc stops the run` while the card
    /// itself said `esc decline` — and `esc` declines the question, the run goes on. Two answers
    /// on one screen, and the wrong one was at the line the person is typing on.
    #[test]
    fn the_composer_row_under_a_question_card_says_what_esc_does_there() {
        let app = asking_app();
        let rows = frame(&app, 110, crate::tui::LIVE_HEIGHT);
        let screen = rows.join("\n");
        assert!(
            !screen.contains("esc stops the run"),
            "the composer row still claims esc stops the run:\n{screen}"
        );
        // The composer's own row, not the card's footer: the card has said `esc decline` all
        // along, and the bug was that the row a person types on said something else.
        let composer_row = rows
            .iter()
            .find(|r| r.contains('❯'))
            .unwrap_or_else(|| panic!("the composer row is gone:\n{screen}"));
        assert!(
            composer_row.contains("esc declines"),
            "the composer row says nothing about what esc does here: {composer_row:?}"
        );
    }

    /// `#2930`: a draft typed while the run works was drawn straight against the hint —
    /// `❯ second message test  esc stops the run` — so the words a person typed and the hint the
    /// interface printed read as one run of text. The hint is marked off with the `·` every other
    /// hint on this bar uses.
    #[test]
    fn a_draft_typed_during_a_run_is_separated_from_the_hint_after_it() {
        let mut app = app_with_model();
        app.running = true;
        app.input = "second message test".into();
        app.cursor = app.input.chars().count();
        let rows = frame(&app, 100, crate::tui::LIVE_HEIGHT);
        let row = rows
            .iter()
            .find(|r| r.contains("second message test"))
            .unwrap_or_else(|| panic!("the draft is not on screen: {rows:?}"));
        assert!(
            row.contains("·esc stops the run"),
            "the hint still runs straight on from the draft: {row:?}"
        );
        // An empty line keeps the placeholder exactly as it was — it is not a draft, so there is
        // nothing to separate it from.
        app.input.clear();
        app.cursor = 0;
        let rows = frame(&app, 100, crate::tui::LIVE_HEIGHT);
        let row = rows
            .iter()
            .find(|r| r.contains("esc stops the run"))
            .expect("the hint is on the empty line");
        assert!(
            row.contains("  esc stops the run"),
            "the placeholder lost its indent: {row:?}"
        );
    }
}

/// `#2913`, `#2914`: the two popup footers — what they offer a person when there is nothing in the
/// box to choose.
#[cfg(test)]
mod empty_list_tests {
    use super::*;

    fn app() -> App {
        App::new(
            crate::status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        )
    }

    fn frame(app: &App, w: u16, h: u16) -> Vec<String> {
        use ratatui::backend::TestBackend;
        let mut term = ratatui::Terminal::new(TestBackend::new(w, h)).expect("test terminal");
        term.draw(|f| draw(f, app, 0, usize::MAX)).expect("draw");
        crate::tui::view::tests::rows_of(&term)
    }

    /// `#3033`: the `/new` confirmation asked the frame for eight rows and drew nine, so the
    /// `↑↓ move · enter confirm · esc cancel` footer was clipped at every size — the one line that
    /// says how to back out of a prompt about filing your conversation.
    #[test]
    fn the_new_session_modal_shows_its_key_hint() {
        let mut app = app();
        app.confirm_new = Some(app::NewConfirm::new());
        let screen = frame(&app, 110, crate::tui::LIVE_HEIGHT).join("\n");
        assert!(
            screen.contains("esc cancel"),
            "the way out of the prompt was clipped off:\n{screen}"
        );
        assert!(screen.contains("enter confirm"), "{screen}");
        // The two answers are above it, so the footer did not push them off either.
        assert!(screen.contains("start a new session"), "{screen}");
        // A narrow pane shortens the hint rather than wrapping it onto a second row.
        let narrow = frame(&app, 44, crate::tui::LIVE_HEIGHT).join("\n");
        assert!(narrow.contains("esc cancel"), "{narrow}");
        assert!(
            narrow.contains("↑↓ · enter · esc cancel"),
            "the narrow footer is the short one:\n{narrow}"
        );
    }

    /// `#3032`: the masked secret prompt asked for six rows and drew five content lines under two
    /// borders, so the key hint — the line that says the secret is never saved — was clipped
    /// every time; and the dot cap ignored the ten-cell label, so a long password ran past the box.
    #[test]
    fn the_secret_prompt_shows_its_key_hint_and_keeps_the_cursor_inside_the_box() {
        let mut app = app();
        let (tx, _rx) = tokio::sync::oneshot::channel();
        let asked = eclipse_core::question::SecretAsked::new("sudo needs your password", "shell");
        let mut prompt = app::SecretPrompt::new(asked, tx);
        // Longer than the box: the dots must stop where the cursor still fits.
        prompt.text = "x".repeat(400);
        app.secret = Some(prompt);
        let screen = frame(&app, 110, crate::tui::LIVE_HEIGHT).join("\n");
        assert!(
            screen.contains("never saved"),
            "the line saying the secret is not stored was clipped:\n{screen}"
        );
        assert!(screen.contains("esc decline"), "{screen}");
        // Every box row is inside the frame: no row wider than the pane, and the cursor is on one.
        let rows = frame(&app, 110, crate::tui::LIVE_HEIGHT);
        assert!(
            rows.iter().any(|r| r.contains('\u{258f}')),
            "the cursor is off the box:\n{screen}"
        );
        for row in &rows {
            assert!(
                row.chars().count() <= 110,
                "a row ran past the pane: {row:?}"
            );
        }
    }

    /// `#3034`: a typed answer drawn above the decline row costs one row, and the height never
    /// charged for it — so the question box overflowed by exactly that line and the key hint went
    /// off the bottom. Both the answer and the hint have to be on screen together.
    #[test]
    fn a_typed_answer_above_the_decline_row_keeps_the_key_hint_on_screen() {
        let mut app = app();
        let asked = eclipse_core::question::Asked::parse(&serde_json::json!({
            "question": "Which crate owns the retry?",
            "options": [{ "label": "eclipse-core" }, { "label": "eclipse-web" }],
        }))
        .unwrap();
        let (tx, _rx) = tokio::sync::oneshot::channel();
        let mut asking = app::Asking::new(asked, tx);
        asking.at = 0;
        asking.text = Some("custom".into());
        app.asking = Some(asking);
        let screen = frame(&app, 110, crate::tui::LIVE_HEIGHT).join("\n");
        assert!(
            screen.contains("type your answer: custom"),
            "the typed answer is not on screen:\n{screen}"
        );
        // The box's own hint line, not the composer's — the composer row under the card says
        // `esc declines` too, and matching that is how the first version of this test passed
        // against the bug.
        //
        // `#3058`: while a typed answer is open the card is in typing mode — `esc` goes back to
        // the options rather than declining, and `↑↓` does nothing — so the hint names those two
        // keys and no movement. It is still the box's own line, and it is still on screen.
        assert!(
            screen.contains("enter send · esc back"),
            "the question's key hint was clipped off the bottom:\n{screen}"
        );
        // `#3034`'s own promise: the answer and the key line are on screen together.
        assert!(
            screen.contains("type your answer: custom"),
            "the typed answer is not on screen:\n{screen}"
        );
    }

    /// `#3028`: a footer promising `esc clear/close` on a key that steps back to the provider
    /// list is a hint that lies. The second `/model` step says `back`.
    #[test]
    fn the_model_list_footer_says_esc_goes_back() {
        let mut app = app();
        let infos = vec![
            eclipse_core::router::RouteInfo {
                name: "local".into(),
                label: "local".into(),
                model: "m".into(),
                endpoint: "http://127.0.0.1:1/v1".into(),
            },
            eclipse_core::router::RouteInfo {
                name: "cloud".into(),
                label: "cloud".into(),
                model: "m".into(),
                endpoint: "https://ollama.example/v1".into(),
            },
        ];
        let providers = eclipse_core::router::providers(&infos);
        assert!(app.open_provider_step(&providers, Some("local")));
        // The provider step has nowhere to go back to, so it says `close`. `#3058`: the word is
        // the key's own now — one verb, in the mood the rest of the line uses — and what it says
        // depends on the state the box is in, not on a slash with two words in it.
        let first = frame(&app, 110, crate::tui::LIVE_HEIGHT).join("\n");
        assert!(first.contains("esc close"), "{first}");
        assert!(
            !first.contains("esc clear"),
            "an empty filter has nothing to clear: {first}"
        );
        // Take a provider, then let the model list arrive.
        app.pending_provider_picker = app.picker.take();
        app.pending_provider_picker.as_mut().expect("held").back = None;
        app.set_models_from(Some("cloud".into()), vec!["m1".into()]);
        let second = frame(&app, 110, crate::tui::LIVE_HEIGHT).join("\n");
        assert!(
            second.contains("esc back"),
            "the model list does not say esc goes back:\n{second}"
        );
        // `#3058`: and `enter` says `switch` on a model list, not `open`.
        assert!(
            second.contains("enter switch"),
            "the model list does not name what enter does there:\n{second}"
        );
    }

    /// `#2913`: `/model` filtered to nothing drew a box with a title, an empty middle and a footer
    /// still offering `↑↓ choose · enter open` — and `enter` on it did nothing at all. The body
    /// says what happened and the footer offers only the key that works.
    #[test]
    fn a_picker_with_no_match_says_so_and_stops_offering_choose_and_open() {
        let mut app = app();
        app.open_models_from(None, vec!["muse-glimmer".to_string()]);
        for c in "zzzznomatch".chars() {
            app.picker.as_mut().expect("picker").type_char(c);
        }
        let screen = frame(&app, 110, crate::tui::LIVE_HEIGHT).join("\n");
        assert!(
            screen.contains("no match"),
            "the empty body says nothing about why it is empty:\n{screen}"
        );
        assert!(
            !screen.contains("enter switch"),
            "the footer still offers a key that does nothing:\n{screen}"
        );
        assert!(
            screen.contains("esc"),
            "the way out is not on the box:\n{screen}"
        );
        // With a row in it the footer is the one it always was.
        app.picker.as_mut().expect("picker").clear_query();
        let screen = frame(&app, 110, crate::tui::LIVE_HEIGHT).join("\n");
        // `#3058`: a model list switches rather than opens — the verb is the list's own.
        assert!(
            screen.contains("enter switch"),
            "a list with rows in it lost its keys:\n{screen}"
        );
    }

    /// `#3031`: the empty-filter picker asked the frame for three rows (the chrome) and then drew
    /// two into its one inner row, so the footer — the filter the reader is typing into and the
    /// key that clears it — was clipped off every time. The old test passed only because the body
    /// row itself contains the word `esc`.
    #[test]
    fn an_empty_filter_picker_still_shows_its_filter_line_and_keys() {
        let mut app = app();
        app.open_models_from(None, vec!["muse-glimmer".to_string()]);
        for c in "zzzz".chars() {
            app.picker.as_mut().expect("picker").type_char(c);
        }
        let screen = frame(&app, 110, crate::tui::LIVE_HEIGHT).join("\n");
        assert!(screen.contains("no match"), "{screen}");
        // The footer, which is the part that was cut: the word `filter` and what was typed into it.
        assert!(
            screen.contains("filter"),
            "the filter line was clipped off the box:\n{screen}"
        );
        assert!(
            screen.contains("zzzz"),
            "the query the reader typed is not on screen:\n{screen}"
        );
        // `#3058`: the verb is the key's own and the state's: a filter holding `zzzz` is cleared
        // by `esc`, not "clears/closes".
        assert!(
            screen.contains("esc clear"),
            "the key that clears the filter is off the box:\n{screen}"
        );
        assert!(
            !screen.contains("esc clears/closes"),
            "the two-tense slash is back:
{screen}"
        );
    }

    /// `#2914`: the command list at `commands · 0` printed `no command matches — esc closes this`
    /// and then, on the very next row, `↑↓ choose · enter open · esc close`.
    #[test]
    fn an_unmatched_slash_query_offers_only_the_key_that_closes_it() {
        let mut app = app();
        app.input = "/effortx".into();
        app.cursor = app.input.chars().count();
        app.refilter_menu();
        assert!(
            app.menu.as_ref().is_some_and(|m| m.items.is_empty()),
            "the fixture needs a query that matches no command"
        );
        let screen = frame(&app, 110, crate::tui::LIVE_HEIGHT).join("\n");
        assert!(screen.contains("no command matches"), "{screen}");
        assert!(
            !screen.contains("↑↓ choose"),
            "the footer contradicts the row above it:\n{screen}"
        );
        assert!(screen.contains("esc close"), "{screen}");
    }
}

/// `#2911`, `#2926`, `#2903`: the bottom bar — the gap between its two ends, which of the two
/// gives way, and the running-total chip when the provider reported nothing to total.
#[cfg(test)]
mod readout_bar_tests {
    use super::*;

    fn app() -> App {
        App::new(
            crate::status::Status::new("muse-glimmer-1.5-30b", "h:1", 1000, "/w".into()),
            "muse-glimmer-1.5-30b",
            "/w",
            None,
        )
    }

    /// The readout's own row, which is the last one the frame draws.
    fn bar(app: &App, w: u16) -> String {
        use ratatui::backend::TestBackend;
        let mut term = ratatui::Terminal::new(TestBackend::new(w, crate::tui::LIVE_HEIGHT))
            .expect("test terminal");
        term.draw(|f| draw(f, app, 0, usize::MAX)).expect("draw");
        crate::tui::view::tests::rows_of(&term)
            .pop()
            .expect("the bar is the last row")
    }

    /// `#2911`: the two ends of the bar were right-aligned against each other with no gap, so a
    /// left end that had been cut ran straight into `ctx` — `effort lowctx 9.1K/524K`, two fields
    /// reading as one word — and at eighty columns the model name and the effort level were gone
    /// entirely while `/help · ⌃D quit` stayed.
    #[test]
    fn the_bar_keeps_a_gap_and_gives_up_the_keys_before_the_model_name() {
        let mut app = app();
        app.status.effort = Some(eclipse_core::reasoning::InForce {
            label: "medium".into(),
            in_force: "medium".into(),
            session: false,
            by_default: false,
            resolved: String::new(),
        });
        for w in [80u16, 100, 110] {
            let row = bar(&app, w);
            assert!(
                row.contains("muse-glimmer-1.5-30b"),
                "at {w} cols the model name is gone from the bar: {row:?}"
            );
            assert!(
                row.contains("effort medium"),
                "at {w} cols the effort level is gone from the bar: {row:?}"
            );
            // Never `…ctx`: whatever the left end was cut to, a cell of space stands between the
            // two ends.
            assert!(
                !row.contains("ctx") || row.contains(" ctx") || row.contains("  ctx"),
                "at {w} cols the left end runs into ctx with no gap: {row:?}"
            );
        }
        // And no row is wider than the pane — a saturated bar used to wrap onto a second row.
        for w in [40u16, 56, 66, 80, 96, 110] {
            let row = bar(&app, w);
            let cells: usize = row.chars().count();
            assert!(
                cells <= w as usize,
                "at {w} cols the bar is {cells} cells: {row:?}"
            );
        }
    }

    /// `#2926`: at eighty columns `/yolo` truncated its own chip to `· approvals:…`, so the one
    /// state the accent colour exists to shout about read as a cut-off word. The chip says `auto`.
    #[test]
    fn the_yolo_chip_stays_readable_on_a_narrow_bar() {
        let app = app();
        app.yolo.set(true);
        // The audit's own width: eighty columns, the chip was cut to `· approvals:…` and so was
        // the state it exists to announce.
        let narrow = bar(&app, 80);
        assert!(
            !narrow.contains('…'),
            "the bar is cut, so the chip is a truncated word again: {narrow:?}"
        );
        assert!(
            narrow.contains(" · auto"),
            "the auto-approval state is not readable on the narrow bar: {narrow:?}"
        );
        // A wide bar keeps the full label, because there is room to say what it is.
        let wide = bar(&app, 110);
        assert!(
            wide.contains("approvals: auto"),
            "the wide bar lost its long label: {wide:?}"
        );
    }

    /// `#3045`: `[cli] approval = "smart"` read as `judged` in this bar while `Status::line` and
    /// the startup panel called it `smart` — one mode with two names. The bar says the mode's own
    /// word, in the accent colour `auto` gets, and keeps a short form on a narrow bar (`#2926`).
    #[test]
    fn a_smart_approval_mode_reads_smart_in_the_readout() {
        let mut app = app();
        app.status.judged = true;
        let wide = bar(&app, 110);
        assert!(wide.contains("approvals: smart"), "{wide:?}");
        assert!(
            !wide.contains("judged"),
            "no second word for the mode: {wide:?}"
        );
        let narrow = bar(&app, 80);
        assert!(narrow.contains(" · smart"), "{narrow:?}");
        assert!(!narrow.contains('…'), "the chip is not cut: {narrow:?}");
    }

    /// `#3027`: the readout row before the first turn carries no gauge — an idle TUI read
    /// `ctx --/328K ░░░░░░░░│░`, an empty bar plus a red tripwire against a count nobody had
    /// measured, while the dashboard has always printed `ctx --`. Measured on the drawn row, not
    /// on `context_text`, because that is what a person sees.
    #[test]
    fn the_idle_readout_draws_no_gauge_and_no_tripwire() {
        let mut app = app();
        app.status.window = 327_680;
        assert_eq!(app.status.context_tokens, None, "the fixture is idle");
        let idle = bar(&app, 110);
        assert!(
            idle.contains("ctx --"),
            "the idle readout says `ctx --`: {idle:?}"
        );
        assert!(
            !idle.contains('░') && !idle.contains('█'),
            "no gauge against a count nobody measured: {idle:?}"
        );
        assert!(
            !idle.contains(status::MARKER),
            "no red tripwire either: {idle:?}"
        );
        assert!(
            !idle.contains("328K"),
            "and no denominator on this one line: {idle:?}"
        );
        // A measured turn still draws the gauge, the window and the share.
        app.status.context_tokens = Some(12_300);
        let live = bar(&app, 110);
        assert!(live.contains("ctx 12.3K/328K "), "{live:?}");
        assert!(
            live.contains('░') && live.contains(status::MARKER),
            "the gauge and its tripwire are back once a turn was measured: {live:?}"
        );
        assert!(live.contains(" 4%"), "{live:?}");
        // And a full-ish window fills it — past the tripwire the fill is `PAST_MARKER`, which is
        // the mark that says the prompt has gone over the rail.
        app.status.context_tokens = Some(286_294);
        let full = bar(&app, 110);
        assert!(
            full.contains(eclipse_core::contextbar::PAST_MARKER),
            "the fill is drawn: {full:?}"
        );
        assert!(full.contains(" 87%"), "{full:?}");
    }

    /// `#3059`: while the memory bank was taking its copy of the turn the bar said
    /// `retaining` — the compaction module's verb, not a word a person reads on a status line.
    #[test]
    fn a_memory_write_says_what_it_is_doing_on_the_bar() {
        let mut app = app();
        app.activity = Activity::Retaining;
        let bar = bar(&app, 110);
        assert!(bar.contains("saving memory"), "{bar:?}");
        assert!(
            !bar.contains("retaining"),
            "the module's own verb is not user-facing copy: {bar:?}"
        );
    }

    /// `#3054`: the interface had grown a `⋯` beside its `…`, a `⌃D` beside its `^D`, and Title
    /// Case modal titles beside lowercase ones. None is a bug on its own; together they are two
    /// glyphs for two things. This pins what the surfaces actually draw, not the source text.
    #[test]
    fn the_readout_bar_writes_control_keys_the_way_the_rest_of_the_ui_does() {
        let mut app = app();
        let idle = bar(&app, 110);
        assert!(
            !idle.contains('⌃'),
            "`⌃D` beside the `^D` the other key hints write: {idle:?}"
        );
        assert!(
            idle.contains("^D quit"),
            "the quit hint is still there: {idle:?}"
        );
        // While a run is in flight the bar says what esc does and names no control key at all.
        app.running = true;
        let busy = bar(&app, 110);
        assert!(busy.contains("esc stop"), "{busy:?}");
        assert!(!busy.contains('⌃'), "{busy:?}");
    }

    /// `#2903`: a provider that sends no `usage` object used to print `Σ 0/0` right after a reply
    /// it had plainly streamed — a zero the interface cannot vouch for, next to `ctx 1.2K tokens`
    /// saying the prompt was measured. Nothing reported is nothing to total, so no chip.
    #[test]
    fn the_running_total_chip_is_absent_when_the_provider_reported_no_usage() {
        let mut app = app();
        // The stand-in provider reports a `usage` object with nothing counted in it — the shape
        // the audit saw. `UsageTotals::add` counts that as a turn (`#2792` only skips a turn that
        // reported *nothing at all*), so `turns == 2` with both totals zero, which is exactly the
        // state the old bar printed `Σ 0/0` for.
        for _ in 0..2 {
            app.status.record(eclipse_core::usage::TurnUsage {
                prompt_tokens: Some(0),
                completion_tokens: Some(0),
                ..Default::default()
            });
        }
        assert_eq!(
            app.status.totals.turns, 2,
            "the fixture needs the chip's own gate open"
        );
        let silent = bar(&app, 110);
        assert!(
            !silent.contains('Σ'),
            "the bar claims a total for turns that reported nothing: {silent:?}"
        );
        // Turns that DID report usage still total up.
        app.status.record(eclipse_core::usage::TurnUsage {
            prompt_tokens: Some(500),
            completion_tokens: Some(50),
            ..Default::default()
        });
        app.status.record(eclipse_core::usage::TurnUsage {
            prompt_tokens: Some(700),
            completion_tokens: Some(70),
            ..Default::default()
        });
        let total = bar(&app, 110);
        assert!(
            total.contains("Σ 1.2K/120"),
            "the chip is gone from a bar that has a real total: {total:?}"
        );
    }
}

/// `#2834` and `#2919`: what a tool row's mark and its verb say — the word `declined` somewhere in
/// a failed call's output is not a refusal, and a call that has settled is not still running.
#[cfg(test)]
mod tool_row_tests {
    use super::*;

    fn app_with(blocks: Vec<Block>) -> App {
        let mut app = App::new(
            crate::status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        app.blocks = blocks;
        app
    }

    fn shell(output: &str, state: ToolState) -> Block {
        Block::Tool {
            call_id: "c1".into(),
            name: "shell".into(),
            args: r#"{"command":"echo hi"}"#.into(),
            state,
            output: output.into(),
            diff: Vec::new(),
        }
    }

    /// `#3087`: a call a person stopped draws `■` — its own state and its own mark, never the
    /// `✗` a break gets. Proven on the rendered row, not on the match arm: the arm is what the
    /// test would be quoting back.
    #[test]
    fn a_cancelled_call_draws_the_square_and_not_the_break() {
        let said = eclipse_core::cancel::cancelled_sentence(
            eclipse_core::cancel::Who::User,
            eclipse_core::cancel::Phase::InFlight,
        );
        let app = app_with(vec![shell(&said, ToolState::Cancelled)]);
        let lines = super::tests::rendered(&app);
        let row = lines
            .iter()
            .find(|l| l.contains("Ran"))
            .unwrap_or_else(|| panic!("no call row drawn: {lines:#?}"));
        assert!(
            row.contains('\u{25a0}'),
            "the cancelled glyph is U+25A0: {row}"
        );
        assert!(!row.contains('\u{2717}'), "a stop is not a break: {row}");
        assert!(!row.contains('\u{2298}'), "and not a refusal either: {row}");
    }

    /// `#3038`: a folded row with a diff badge appended the badge *after* the head had already
    /// been cut to the full width, so the row ran past `room` by the badge's cells and wrapped —
    /// and the command and verdict budgets counted chars while the row is cut in cells, so a
    /// two-cell tool icon undercharged the row by a cell.
    #[test]
    fn a_tool_row_with_a_diff_badge_stays_inside_the_width() {
        let diff: Vec<eclipse_core::diff::Row> = (0..12)
            .map(|n| eclipse_core::diff::Row {
                kind: eclipse_core::diff::Kind::Add,
                old: None,
                new: Some(n),
                text: format!("added line {n}"),
            })
            .collect();
        let mut app = app_with(vec![Block::Tool {
            call_id: "c1".into(),
            name: "write_file".into(),
            args: r#"{"path":"/w/a.rs","content":"x"}"#.into(),
            state: ToolState::Ok,
            output: "wrote 12 lines".into(),
            diff,
        }]);
        app.tool_display = eclipse_core::config::ToolDisplay::Folded;
        for w in [40usize, 60, 80, 110] {
            for line in transcript_lines(&app, w, usize::MAX) {
                let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
                let cells = UnicodeWidthStr::width(text.as_str());
                assert!(cells <= w, "at {w} cols the row is {cells} cells: {text:?}");
            }
        }
        // The badge is still on the row, not clipped away to make room for itself.
        let row: String = transcript_lines(&app, 110, usize::MAX)[0]
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert!(row.contains("+12"), "the diff badge is gone: {row:?}");
    }

    /// `#3053`: the pane drew a diff row with no marker column — only colour said which side it
    /// was on. That is nothing at all with `NO_COLOR`, on a monochrome theme, to a reader who
    /// cannot tell red from green, and gone the moment the line is copied out of the scrollback.
    /// `ui.rs::print_diff` already carries `+`/`-` when colour is off; the pane carries them always.
    #[test]
    fn an_added_and_a_removed_line_are_told_apart_without_colour() {
        let diff = vec![
            eclipse_core::diff::Row {
                kind: eclipse_core::diff::Kind::Add,
                old: None,
                new: Some(1),
                text: "let added = true;".into(),
            },
            eclipse_core::diff::Row {
                kind: eclipse_core::diff::Kind::Remove,
                old: Some(2),
                new: None,
                text: "let removed = true;".into(),
            },
            eclipse_core::diff::Row {
                kind: eclipse_core::diff::Kind::Context,
                old: Some(3),
                new: Some(3),
                text: "let kept = true;".into(),
            },
        ];
        let app = app_with(vec![Block::Tool {
            call_id: "c1".into(),
            name: "write_file".into(),
            args: r#"{"path":"/w/a.rs","content":"x"}"#.into(),
            state: ToolState::Ok,
            output: "wrote 3 lines".into(),
            diff,
        }]);
        let rows: Vec<String> = transcript_lines(&app, 110, usize::MAX)
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect();
        let added = rows
            .iter()
            .find(|r| r.contains("let added = true;"))
            .unwrap_or_else(|| panic!("the added line is not on screen: {rows:?}"));
        assert!(
            added.trim_start().starts_with('+'),
            "an added line carries no `+`: {added:?}"
        );
        let removed = rows
            .iter()
            .find(|r| r.contains("let removed = true;"))
            .unwrap_or_else(|| panic!("the removed line is not on screen: {rows:?}"));
        assert!(
            removed.trim_start().starts_with('-'),
            "a removed line carries no `-`: {removed:?}"
        );
        let kept = rows
            .iter()
            .find(|r| r.contains("let kept = true;"))
            .unwrap_or_else(|| panic!("the context line is not on screen: {rows:?}"));
        assert!(
            kept.trim_start().starts_with("let kept"),
            "a context line gained a marker it should not have: {kept:?}"
        );
        // The marker does not cost the row its width — the badge test above pins that, and this
        // pins that the text still fits beside the extra cell.
        for row in &rows {
            assert!(
                UnicodeWidthStr::width(row.as_str()) <= 110,
                "{} cells in a 110-cell pane: {row:?}",
                UnicodeWidthStr::width(row.as_str())
            );
        }
    }

    /// `#2834`: a failed call whose *output* happens to carry the word `declined` was drawn with
    /// the amber refusal mark `⊘` instead of the red `✗` — `echo "PR declined" && false` looked
    /// exactly like the user saying no.
    #[test]
    fn a_failure_whose_output_mentions_declined_is_still_a_failure() {
        let app = app_with(vec![shell(
            "exit code: 1\nstdout:\nPR declined\n",
            ToolState::Failed,
        )]);
        let lines = crate::tui::view::tests::rendered(&app);
        let row = lines.join("\n");
        assert!(
            row.contains('✗'),
            "a failed call that merely mentions the word is drawn as a refusal: {row}"
        );
        assert!(
            !row.contains('⊘'),
            "the amber refusal mark is on an ordinary failure: {row}"
        );

        // The other side: the sentence the gate itself writes IS a refusal, and keeps its mark.
        let app = app_with(vec![shell(
            "the user declined to run `shell`: declined in the panel",
            ToolState::Failed,
        )]);
        let row = crate::tui::view::tests::rendered(&app).join("\n");
        assert!(row.contains('⊘'), "a real refusal lost its mark: {row}");
        assert!(!row.contains('✗'), "and must not read as a failure: {row}");
    }

    /// `#2834`: and the two are not folded into one row. A refusal followed by an identical call
    /// that failed for another reason is two outcomes, and the failure must not be hidden behind
    /// the `×2`.
    #[test]
    fn a_refusal_and_a_failure_with_the_same_arguments_are_two_rows() {
        let mut first = shell(
            "the user declined to run `shell`: declined in the panel",
            ToolState::Failed,
        );
        let mut second = shell("exit code: 1\nstdout:\nPR declined\n", ToolState::Failed);
        if let (Block::Tool { call_id: a, .. }, Block::Tool { call_id: b, .. }) =
            (&mut first, &mut second)
        {
            *a = "c1".into();
            *b = "c2".into();
        }
        let app = app_with(vec![first, second]);
        let lines = crate::tui::view::tests::rendered(&app);
        let row = lines.join("\n");
        assert!(!row.contains("×2"), "two outcomes folded into one: {row}");
        assert!(row.contains('⊘') && row.contains('✗'), "{row}");
    }

    /// `#2919`: a shell row said `Running` in every state — while waiting on approval, after
    /// `exit 0`, after a denial and after Ctrl+C. The settled states read `Ran`; a call that is
    /// genuinely in flight still says `Running`.
    #[test]
    fn a_settled_shell_row_says_ran_and_a_running_one_still_says_running() {
        for (state, want, output) in [
            (ToolState::Ok, "Ran", "exit code: 0\nstdout:\ndate\n"),
            (ToolState::Failed, "Ran", "exit code: 1\nstdout:\n"),
            (
                ToolState::Failed,
                "Ran",
                "the user declined to run `shell`: declined in the panel",
            ),
        ] {
            let app = app_with(vec![shell(output, state)]);
            let row = crate::tui::view::tests::rendered(&app).join("\n");
            assert!(row.contains(want), "{state:?} should read {want:?}: {row}");
            assert!(
                !row.contains("Running"),
                "{state:?} still claims the call is running: {row}"
            );
        }
        // In flight: the row that appears while the call is going really is running.
        let app = app_with(vec![shell("", ToolState::Running)]);
        let row = crate::tui::view::tests::rendered(&app).join("\n");
        assert!(
            row.contains("Running"),
            "a call in flight must still say so: {row}"
        );
    }
}

/// `#2922`: what a folded tool row keeps when the pane is narrow — the command it ran, and only
/// then the reason it was refused.
#[cfg(test)]
mod narrow_tool_row_tests {
    use super::*;

    fn declined_shell(command: &str) -> App {
        let mut app = App::new(
            crate::status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        app.blocks = vec![Block::Tool {
            call_id: "c1".into(),
            name: "shell".into(),
            args: serde_json::json!({ "command": command }).to_string(),
            state: ToolState::Failed,
            output: "the user declined to run `shell`: declined in the panel".into(),
            diff: Vec::new(),
        }];
        app
    }

    fn row_at(app: &App, width: usize) -> String {
        lines_for_test(app, width, 40)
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

    /// `#2922`: a denied long shell call lost its command on a narrow row — the row read
    /// `⊘ 💻 Running · the user declined to run \`shell\`: declined in the panel` and named nothing it
    /// had refused, because the command was only added when at least eight cells were left after
    /// the verdict, and a refusal message is long. Swept rather than pinned to one width: whether
    /// eight cells happen to be left is a property of the pane, the verb and the sentence, and the
    /// defect is that the *command* was the field that went.
    #[test]
    fn a_denied_long_shell_call_keeps_its_command_at_every_narrow_width() {
        let command = "rm -f /tmp/t04_nonexistent_FIRSTSEG_SECONDSEG_THIRDSEG_END_MARKER";
        let app = declined_shell(command);
        let wide = row_at(&app, 110);
        assert!(
            wide.contains("rm -f /tmp/t04"),
            "the wide row names the command: {wide}"
        );
        for w in 70usize..=110 {
            let row = row_at(&app, w);
            assert!(
                row.contains("rm -f"),
                "at {w} cols the row dropped the command it refused: {row}"
            );
            // The reason is clipped to pay for the command, never dropped: on a narrow row it is
            // cut to its first few words (`the use…`), which is still a reason somebody refused
            // something. So the invariant is that a verdict segment *follows* the command — not
            // that any particular word of it survives the clip.
            let after_command = row
                .split('·')
                .nth(2)
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            assert!(
                !after_command.is_empty(),
                "at {w} cols the refusal reason was dropped instead of clipped: {row}"
            );
            assert!(
                row.contains('⊘'),
                "at {w} cols the refusal lost its mark: {row}"
            );
        }
        // Nothing runs past the pane, at any of those widths.
        for w in [60usize, 70, 80, 100, 110] {
            for line in row_at(&app, w).lines() {
                assert!(
                    line.chars().count() <= w,
                    "at {w} cols the row is {} cells: {line:?}",
                    line.chars().count()
                );
            }
        }
    }

    /// `#3037`: `DIM` was the terminal's ANSI slot 8 while everything else on this pane came from
    /// `eclipse_core::palette`. On a theme where slot 8 sits darker than `(96, 96, 96)` the
    /// secondary text fell *below* the faintest rules — the hierarchy upside down, and one colour
    /// off the one table that is supposed to hold every colour this UI draws.
    #[test]
    fn dim_comes_from_the_palette_and_sits_above_faint() {
        assert_eq!(DIM, rgb(eclipse_core::palette::DIM));
        assert!(
            eclipse_core::palette::luminance(eclipse_core::palette::DIM)
                > eclipse_core::palette::luminance(eclipse_core::palette::FAINT),
            "secondary text must stand above the faintest rules"
        );
    }

    /// `#3052`: an `asking` option's label was pushed whole and its description was cut to
    /// `inner - 12` whatever the label had already spent, so a long label or a long description
    /// ran past the card's own border — and the typed answer was drawn whole, pushing the accent
    /// cursor off the row.
    ///
    /// The *rows* are measured, not the frame: `TestBackend` clips a draw at the rect the widget
    /// was given, so an overflowing row comes back cut in the buffer and an assertion on the frame
    /// passes against the bug. `asking_rows` is the row list before any clipping.
    #[test]
    fn a_long_question_row_stays_inside_the_card_that_draws_it() {
        let asked = eclipse_core::question::Asked::parse(&serde_json::json!({
            "question": "Which of these very long option labels should this turn use?",
            "options": [
                {
                    "label": "an option label that is far too long for a forty-column pane",
                    "description": "and a description that is even longer than the label above it, running on and on"
                },
                { "label": "short" }
            ],
        }))
        .unwrap();
        let (tx, _rx) = tokio::sync::oneshot::channel();
        let mut asking = app::Asking::new(asked, tx);
        // The typed-answer row open and on screen: the cursor row is the widest this modal has.
        asking.text = Some(
            "a typed answer that is much too long to fit the box it is drawn inside of".into(),
        );
        asking.at = asking.decline_row();

        // The inner width of the card at a forty-cell pane: 70% of it, less two borders.
        let inner = ((40f32 * 0.7) as u16).saturating_sub(2) as usize;
        let rows = asking_rows(&asking, inner, 0, asking.rows());
        let screen = rows
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        for line in &rows {
            let cells: usize = line
                .spans
                .iter()
                .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
                .sum();
            assert!(
                cells <= inner,
                "{cells} cells in a {inner}-cell card: {screen}"
            );
        }
        // And the words the answer was cut down to are still there, not dropped.
        assert!(
            screen.contains("type your answer:"),
            "the typed row left the card:\n{screen}"
        );
    }

    /// `#3052`: the update badge is right-aligned on the row, so on a pane narrower than the
    /// sentence it ran past the edge — the padding saturated at zero and the text kept going.
    /// Measured on the row itself: a `TestBackend` clips the draw and would have hidden it.
    #[test]
    fn a_narrow_pane_cuts_the_update_badge_to_its_own_width() {
        let mut app = App::new(
            crate::status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        app.update = Some(eclipse_core::update::Behind {
            installed: "0.41.21".into(),
            latest: "v9.99.999".into(),
        });
        for width in [24usize, 30, 80] {
            let line = badge_line(&app, width).expect("the badge is drawn");
            let cells: usize = line
                .spans
                .iter()
                .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
                .sum();
            assert!(
                cells <= width,
                "{cells} cells in a {width}-cell pane: {:?}",
                line.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            );
        }
        // No badge without an update behind: the row is not drawn at all.
        let fresh = App::new(
            crate::status::Status::new("m", "h:1", 1000, "/w".into()),
            "m",
            "/w",
            None,
        );
        assert!(badge_line(&fresh, 80).is_none());
    }

    /// `#3058`: the four overlay footers named keys the routing does not bind and left out keys it
    /// does. This pins each of the four against `act()`'s own bindings, so a footer cannot promise
    /// a key that does nothing or hide one that works.
    #[test]
    fn every_overlay_footer_names_the_keys_its_overlay_actually_binds() {
        use ratatui::backend::TestBackend;

        let app_with = |setup: &dyn Fn(&mut App)| -> App {
            let mut app = App::new(
                crate::status::Status::new("m", "h:1", 1000, "/w".into()),
                "m",
                "/w",
                None,
            );
            setup(&mut app);
            app
        };
        let screen_of = |app: &App| -> String {
            let mut term = ratatui::Terminal::new(TestBackend::new(110, crate::tui::LIVE_HEIGHT))
                .expect("test terminal");
            term.draw(|f| draw(f, app, 0, usize::MAX)).expect("draw");
            crate::tui::view::tests::rows_of(&term).join("\n")
        };

        // --- Help: `esc`/`q`/`enter` close, `j`/`k` move, `space` is a pageful, `g`/`G` the ends.
        // A page longer than the box, so the paging form is the one drawn.
        let help = app_with(&|a| {
            let text: String = (0..40).map(|i| format!("line {i} of the page\n")).collect();
            a.help = Some(app::Help::new(&text, 60, 4));
        });
        let help_screen = screen_of(&help);
        for want in ["esc/q close", "↑↓/jk", "PgUp/PgDn/space", "g/G"] {
            assert!(
                help_screen.contains(want),
                "the help footer never says {want:?}, a key `act()` binds:\n{help_screen}"
            );
        }

        // --- Picker on a model list: `tab` fills, `enter` switches, `esc` closes the empty filter.
        let picker = app_with(&|a| a.open_models_from(None, vec!["m1".into(), "m2".into()]));
        let picker_screen = screen_of(&picker);
        assert!(
            picker_screen.contains("↑↓/tab choose"),
            "the picker footer never says tab, a key `act()` binds:\n{picker_screen}"
        );
        assert!(
            picker_screen.contains("enter switch"),
            "a model list is switched, not opened:\n{picker_screen}"
        );
        assert!(
            picker_screen.contains("esc close"),
            "and an empty filter has nothing to clear:\n{picker_screen}"
        );
        // With a query in it the same key is a clear, and nothing else.
        let filtered = app_with(&|a| {
            a.open_models_from(None, vec!["m1".into(), "m2".into()]);
            a.picker.as_mut().expect("picker").type_char('m');
        });
        let filtered_screen = screen_of(&filtered);
        assert!(
            filtered_screen.contains("esc clear"),
            "a filter with text in it is cleared by esc:\n{filtered_screen}"
        );
        assert!(
            !filtered_screen.contains("esc clears/closes"),
            "the two-tense slash is back:\n{filtered_screen}"
        );

        // --- Menu: `tab` fills, `enter` runs, and the empty body row does not repeat `esc close`.
        let menu = app_with(&|a| {
            a.input = "/mo".into();
            a.cursor = 3;
            a.refilter_menu();
        });
        let menu_screen = screen_of(&menu);
        for want in ["↑↓ choose", "tab fill", "enter run", "esc close"] {
            assert!(
                menu_screen.contains(want),
                "the command list footer never says {want:?}:\n{menu_screen}"
            );
        }
        let nothing = app_with(&|a| {
            a.input = "/effortx".into();
            a.cursor = a.input.chars().count();
            a.refilter_menu();
        });
        let nothing_screen = screen_of(&nothing);
        assert!(
            !nothing_screen.contains("esc closes this"),
            "the empty body row says what the footer already says:\n{nothing_screen}"
        );

        // --- Question: the `enter` verb follows the row the cursor is on.
        let multi = |at: usize| -> App {
            app_with(&|a| {
                let asked = eclipse_core::question::Asked::parse(&serde_json::json!({
                    "question": "Which ones?",
                    "multi": true,
                    "options": [{ "label": "one" }, { "label": "two" }],
                }))
                .unwrap();
                let (tx, _rx) = tokio::sync::oneshot::channel();
                let mut asking = app::Asking::new(asked, tx);
                asking.at = at;
                a.asking = Some(asking);
            })
        };
        // On an option: `enter tick`.
        let on_option = screen_of(&multi(0));
        assert!(
            on_option.contains("enter tick"),
            "an option is ticked:\n{on_option}"
        );
        // On the `done` row: `enter send`.
        let done_row = multi(0);
        let done_at = done_row
            .asking
            .as_ref()
            .expect("asking")
            .done_row()
            .expect("multi");
        let on_done = screen_of(&multi(done_at));
        assert!(
            on_done.contains("enter send"),
            "the done row sends, it does not tick:\n{on_done}"
        );
        assert!(
            !on_done.contains("enter tick"),
            "the done row still offers tick:\n{on_done}"
        );
        // On the decline row: `enter decline`.
        let decline_row = multi(0);
        let decline_at = decline_row.asking.as_ref().expect("asking").decline_row();
        let on_decline = screen_of(&multi(decline_at));
        assert!(
            on_decline.contains("enter decline"),
            "the decline row declines:\n{on_decline}"
        );
    }
}
