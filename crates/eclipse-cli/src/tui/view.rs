//! Drawing. Takes [`App`] and a frame; touches no state.
//!
//! The transcript is laid out here rather than with a scrolling widget, because the
//! window it shows depends on how many lines the blocks wrap to — which is only known
//! once the width is known, which is only known inside `draw`.

use super::app::{self, Activity, App, Block, NoteKind, ToolState};
use crate::approve::Choice;
use crate::status;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block as Box_, BorderType, Clear, Paragraph, Wrap};
use ratatui::Frame;

const ACCENT: Color = Color::Rgb(214, 137, 58);
const USER: Color = Color::Rgb(126, 176, 199);
const OK: Color = Color::Rgb(126, 170, 126);
const BAD: Color = Color::Rgb(198, 96, 96);
const WARN: Color = Color::Rgb(214, 176, 90);
const DIM: Color = Color::DarkGray;
const FAINT: Color = Color::Rgb(96, 96, 96);

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

pub fn draw(f: &mut Frame, app: &App) {
    let area = f.area();
    let rows = Layout::vertical([
        Constraint::Length(1), // header
        Constraint::Min(3),    // transcript
        Constraint::Length(1), // rule
        Constraint::Length(1), // composer
        Constraint::Length(1), // readout
    ])
    .split(area);

    header(f, app, rows[0]);
    transcript(f, app, rows[1]);
    rule(f, rows[2]);
    composer(f, app, rows[3]);
    readout(f, app, rows[4]);

    if let Some(a) = &app.approval {
        approval(f, area, &a.tool, &a.summary, a.choice);
    }
}

fn header(f: &mut Frame, app: &App, area: Rect) {
    let mut spans = vec![
        Span::styled(" ◐ ", Style::default().fg(ACCENT)),
        Span::styled(
            "eclipse",
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(" {} ", env!("CARGO_PKG_VERSION")),
            Style::default().fg(FAINT),
        ),
        Span::styled("· ", Style::default().fg(FAINT)),
        Span::styled(
            app.model.clone(),
            Style::default().add_modifier(Modifier::BOLD),
        ),
    ];
    if let Some(p) = &app.profile {
        spans.push(Span::styled(format!(" · {p}"), Style::default().fg(DIM)));
    }
    spans.push(Span::styled(" · ", Style::default().fg(FAINT)));
    spans.push(Span::styled(
        app.session.clone().unwrap_or_else(|| "new session".into()),
        Style::default().fg(DIM),
    ));
    spans.push(Span::styled(" · ", Style::default().fg(FAINT)));
    // Keep the head of the line intact and let the workspace shrink into what is left.
    let used: usize = spans.iter().map(|s| s.content.chars().count()).sum();
    let room = (area.width as usize).saturating_sub(used + 1);
    if room > 8 {
        spans.push(Span::styled(
            super::app::short_path(&app.workspace, room),
            Style::default().fg(FAINT),
        ));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn rule(f: &mut Frame, area: Rect) {
    let line = "─".repeat(area.width as usize);
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(line, Style::default().fg(FAINT)))),
        area,
    );
}

/// Every block, wrapped to `width`, as styled lines ready to be windowed.
fn build_lines(app: &App, width: usize) -> Vec<Line<'static>> {
    let mut out: Vec<Line<'static>> = Vec::new();
    let indent = "  ";
    for block in &app.blocks {
        match block {
            Block::User(text) => {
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
                out.push(Line::from(""));
            }
            Block::Reply { text, done } => {
                let wrapped = wrap(text, width.saturating_sub(2));
                for l in &wrapped {
                    out.push(Line::from(vec![
                        Span::styled(indent.to_string(), Style::default()),
                        Span::styled(l.clone(), Style::default()),
                    ]));
                }
                if !done {
                    out.push(Line::from(Span::styled(
                        format!("{indent}▌"),
                        Style::default().fg(ACCENT),
                    )));
                }
                out.push(Line::from(""));
            }
            Block::Tool {
                name,
                args,
                state,
                output,
            } => {
                let (glyph, colour) = match state {
                    ToolState::Running => ("⏺", WARN),
                    ToolState::Ok => ("✓", OK),
                    ToolState::Failed => ("✗", BAD),
                };
                let mut head = format!("{glyph} {name}");
                let args = one_line(args);
                if !args.is_empty() {
                    head.push_str(&format!("({})", truncate(&args, 60)));
                }
                out.push(Line::from(vec![
                    Span::styled(indent.to_string(), Style::default()),
                    Span::styled(head, Style::default().fg(colour)),
                ]));
                // A tool's output is context, not conversation: dim, capped, and only the
                // first lines — the full text is in the session either way.
                let body = one_line(output);
                if !body.is_empty() {
                    let lines: Vec<&str> = output.lines().take(6).collect();
                    for l in lines {
                        let l = truncate(l, width.saturating_sub(6));
                        out.push(Line::from(vec![
                            Span::styled(format!("{indent}│ "), Style::default().fg(FAINT)),
                            Span::styled(l, Style::default().fg(DIM)),
                        ]));
                    }
                    let shown = output.lines().count();
                    if shown > 6 {
                        out.push(Line::from(Span::styled(
                            format!("{indent}│ … {} more line(s)", shown - 6),
                            Style::default().fg(FAINT),
                        )));
                    }
                }
            }
            Block::Note { kind, text } => {
                let (glyph, colour) = match kind {
                    NoteKind::Info => ("·", DIM),
                    NoteKind::Warn => ("!", WARN),
                    NoteKind::Error => ("✗", BAD),
                };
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

fn transcript(f: &mut Frame, app: &App, area: Rect) {
    let lines = build_lines(app, area.width as usize);
    let height = area.height as usize;
    let total = lines.len();
    // Window: the tail by default, or `scroll` lines above it when the reader has scrolled.
    let offset = if app.follow {
        total.saturating_sub(height)
    } else {
        total.saturating_sub(height).saturating_sub(app.scroll)
    };
    let visible: Vec<Line> = lines.into_iter().skip(offset).take(height).collect();
    f.render_widget(Paragraph::new(Text::from(visible)), area);
}

fn composer(f: &mut Frame, app: &App, area: Rect) {
    let prompt = Span::styled("❯ ", Style::default().fg(ACCENT));
    if app.approval.is_some() {
        f.render_widget(
            Paragraph::new(Line::from(vec![
                prompt,
                Span::styled("waiting for a decision (y / n)", Style::default().fg(WARN)),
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

    // Keep the cursor on screen: show the tail of a long line, not its head.
    let room = area.width.saturating_sub(2) as usize;
    let chars: Vec<char> = app.input.chars().collect();
    let cursor = app.cursor.min(chars.len());
    let first = cursor.saturating_sub(room.saturating_sub(1));
    let shown: String = chars[first..].iter().collect();
    let shown = truncate(&shown, room);

    let mut spans = vec![prompt, Span::styled(shown, Style::default())];
    if let Some(h) = hint {
        spans.push(h);
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
    if !app.busy() && app.approval.is_none() {
        let x = area.x + 2 + (cursor - first) as u16;
        let x = x.min(area.x + area.width.saturating_sub(1));
        f.set_cursor_position((x, area.y));
    }
}

fn readout(f: &mut Frame, app: &App, area: Rect) {
    let s = &app.status;
    let glyph = match &app.activity {
        Activity::Idle => "·".to_string(),
        Activity::Requesting => SPINNER[(app.ticks % 10) as usize].to_string(),
        Activity::Streaming => SPINNER[(app.ticks % 10) as usize].to_string(),
        Activity::Tool(_) => "⚙".to_string(),
    };
    let state = match &app.activity {
        Activity::Idle => String::new(),
        Activity::Requesting => " thinking".to_string(),
        Activity::Streaming => " streaming".to_string(),
        Activity::Tool(t) => format!(" {t}"),
    };

    let mut left = vec![
        Span::styled(format!(" {glyph} "), Style::default().fg(ACCENT)),
        Span::styled(s.model.clone(), Style::default().fg(DIM)),
        Span::styled(state, Style::default().fg(WARN)),
    ];
    if app.running {
        left.push(Span::styled(
            format!(" · {:.1}s", s.started.elapsed().as_secs_f64()),
            Style::default().fg(FAINT),
        ));
    }

    let mut right: Vec<Span> = Vec::new();
    right.push(Span::styled(
        app::context_text(s, 10),
        Style::default().fg(DIM),
    ));
    if let Some(last) = &s.last {
        right.push(Span::styled(" · ", Style::default().fg(FAINT)));
        right.push(Span::styled(
            app::tokens_per_sec_text(last),
            Style::default().fg(DIM),
        ));
        if let Some(share) = app::cache_share(last) {
            right.push(Span::styled(" · ", Style::default().fg(FAINT)));
            right.push(Span::styled(
                format!("⚡{:.0}%", share * 100.0),
                Style::default().fg(OK),
            ));
        }
    }
    if s.totals.turns > 1 {
        right.push(Span::styled(" · ", Style::default().fg(FAINT)));
        right.push(Span::styled(
            format!(
                "Σ {}/{}",
                status::short_tokens(s.totals.prompt_tokens),
                status::short_tokens(s.totals.completion_tokens)
            ),
            Style::default().fg(FAINT),
        ));
    }
    right.push(Span::styled(" · ", Style::default().fg(FAINT)));
    right.push(Span::styled(
        if app.busy() {
            "esc stop "
        } else {
            "/help · ⌃D quit "
        },
        Style::default().fg(FAINT),
    ));

    // Right-align by measuring: a Paragraph has no "two ends" mode.
    let left_text: String = left.iter().map(|s| s.content.as_ref()).collect();
    let right_text: String = right.iter().map(|s| s.content.as_ref()).collect();
    let width = area.width as usize;
    let pad = width
        .saturating_sub(left_text.chars().count() + right_text.chars().count())
        .max(1);
    let mut spans = left;
    spans.push(Span::raw(" ".repeat(pad)));
    spans.extend(right);
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn approval(f: &mut Frame, area: Rect, tool: &str, summary: &str, choice: Choice) {
    let w = (area.width as f32 * 0.7) as u16;
    // Header, blank, summary, blank, one row per answer, blank, keys.
    let h = (7 + Choice::ALL.len() as u16).min(area.height);
    let x = area.x + (area.width.saturating_sub(w)) / 2;
    let y = area.y + (area.height.saturating_sub(h)) / 2;
    let rect = Rect {
        x,
        y,
        width: w,
        height: h,
    };
    f.render_widget(Clear, rect);
    let mut lines = vec![
        Line::from(vec![
            Span::styled("Allow ", Style::default().fg(DIM)),
            Span::styled(
                tool.to_string(),
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            ),
            Span::styled("?", Style::default().fg(DIM)),
        ]),
        Line::from(""),
        Line::from(Span::styled(summary.to_string(), Style::default())),
        Line::from(""),
    ];
    for option in Choice::ALL {
        let label = option.label(tool);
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
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "↑↓ move · enter confirm · esc deny",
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
}

// ---- text helpers ---------------------------------------------------------------

/// Collapse whitespace so a value can sit on one line.
fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Cut to `width` characters with an ellipsis, on a character boundary.
fn truncate(s: &str, width: usize) -> String {
    if s.chars().count() <= width {
        return s.to_string();
    }
    let keep = width.saturating_sub(1);
    let mut out: String = s.chars().take(keep).collect();
    out.push('…');
    out
}

/// Word-wrap to `width`, honouring existing newlines and cutting words that are longer
/// than a line rather than letting them overflow.
pub fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut out = Vec::new();
    for para in text.split('\n') {
        if para.is_empty() {
            out.push(String::new());
            continue;
        }
        let mut line = String::new();
        for word in para.split(' ') {
            let w = word.chars().count();
            if line.is_empty() {
                if w <= width {
                    line = word.to_string();
                } else {
                    let mut rest: Vec<char> = word.chars().collect();
                    while rest.len() > width {
                        out.push(rest[..width].iter().collect());
                        rest = rest[width..].to_vec();
                    }
                    line = rest.into_iter().collect();
                }
            } else if line.chars().count() + 1 + w <= width {
                line.push(' ');
                line.push_str(word);
            } else {
                out.push(std::mem::take(&mut line));
                line = word.to_string();
                if line.chars().count() > width {
                    let mut rest: Vec<char> = line.chars().collect();
                    line.clear();
                    while rest.len() > width {
                        out.push(rest[..width].iter().collect());
                        rest = rest[width..].to_vec();
                    }
                    line = rest.into_iter().collect();
                }
            }
        }
        if !line.is_empty() {
            out.push(line);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
