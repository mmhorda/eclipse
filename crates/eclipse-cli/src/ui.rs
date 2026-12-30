//! Minimal terminal styling: ANSI colors, disabled when not a TTY or `NO_COLOR` is set.

use crate::markdown;
use eclipse_core::runtime::{AgentEvent, JudgementStatus, MemoryStatus};
use std::io::{IsTerminal, Write};
use std::sync::Mutex;
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy)]
pub struct Style {
    pub color: bool,
    /// Whether the stream is a terminal. Layout decisions that would pollute a pipe (the
    /// startup panel, the status line) key off this, not off colour.
    pub tty: bool,
}

impl Style {
    pub fn for_stdout() -> Self {
        Self::detect(std::io::stdout().is_terminal())
    }

    pub fn for_stderr() -> Self {
        Self::detect(std::io::stderr().is_terminal())
    }

    fn detect(is_tty: bool) -> Self {
        Self {
            color: is_tty && std::env::var_os("NO_COLOR").is_none(),
            tty: is_tty,
        }
    }

    /// Apply `[cli] color`. `Some(false)` never colours. `Some(true)` colours whenever the
    /// stream is a terminal, overriding `NO_COLOR` — that variable is a default, and a
    /// setting in your config is an instruction. `None` keeps the detected decision.
    pub fn with_color_pref(mut self, pref: Option<bool>) -> Self {
        match pref {
            Some(false) => self.color = false,
            Some(true) => self.color = self.tty,
            None => {}
        }
        self
    }

    /// Colour on, terminal assumed. For a test that asserts what a *person* sees — the escapes
    /// included — which `plain()` cannot, and `for_stdout()` will not when stdout is a pipe.
    /// Compiled only for tests: nothing in a run needs a style that lies about its terminal.
    #[cfg(test)]
    pub fn coloured() -> Self {
        Self {
            color: true,
            tty: true,
        }
    }

    /// No colour, no terminal: what a test, a pipe, or a caller that does its own styling
    /// (the TUI) sees.
    pub fn plain() -> Self {
        Self {
            color: false,
            tty: false,
        }
    }

    fn paint(&self, code: &str, s: &str) -> String {
        if self.color {
            format!("\x1b[{code}m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    }

    pub fn bold(&self, s: &str) -> String {
        self.paint("1", s)
    }
    pub fn dim(&self, s: &str) -> String {
        self.paint("2", s)
    }
    pub fn red(&self, s: &str) -> String {
        self.paint("31", s)
    }
    pub fn green(&self, s: &str) -> String {
        self.paint("32", s)
    }
    pub fn yellow(&self, s: &str) -> String {
        self.paint("33", s)
    }
    pub fn cyan(&self, s: &str) -> String {
        self.paint("36", s)
    }
    /// The brand amber: the rings, labels and the context bar. 256-colour 214 is the closest
    /// stable step to the logo's `#FFB45E`; truecolor would be prettier and less portable.
    pub fn amber(&self, s: &str) -> String {
        if self.color {
            format!("\x1b[38;5;214m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    }
}

#[derive(Default)]
struct PrintState {
    /// Streamed text is on stdout without its trailing newline yet.
    line_open: bool,
    /// The current model reply was already printed as deltas.
    streamed: bool,
    /// Markdown mode only: the incomplete last line, held back until its newline
    /// arrives (or the reply ends) because each line is rendered as a unit.
    pending: String,
    md: markdown::Renderer,
}

impl PrintState {
    /// A state whose renderer pads a table to the terminal it was given (`#2746`).
    fn at(width: Option<usize>) -> PrintState {
        let mut state = PrintState::default();
        if let Some(width) = width {
            state.md = markdown::Renderer::with_width(width);
        }
        state
    }

    /// Forget the reply's own state and keep the terminal's width (`#2746`): the width is a fact
    /// about the terminal, not about the answer that just finished.
    fn reset(&mut self) {
        let width = self.md.width();
        *self = PrintState::at(width);
    }

    /// Write the held-back partial line (markdown mode) and end any open line.
    fn close_line(&mut self, out: &mut dyn Write) {
        if !self.pending.is_empty() {
            let line = std::mem::take(&mut self.pending);
            for rendered in self.md.line(&line) {
                let _ = writeln!(out, "{rendered}");
            }
        } else if self.line_open {
            let _ = writeln!(out);
        }
        // A table's head row is held one line until the delimiter under it arrives (`#2718`); a
        // line that ends the reply has nothing left to wait for. And a table's rows are held until
        // the table ends (`#2746`), so the flush can be several rows.
        for rendered in self.md.flush() {
            let _ = writeln!(out, "{rendered}");
        }
        self.line_open = false;
    }
}

/// Renders agent events: assistant text goes to stdout (incrementally when the
/// provider streams), tool activity to stderr. With `markdown` on (the CLI enables it
/// only when stdout is a colour terminal) assistant text is rendered as approximate
/// ANSI markdown, one complete line at a time; otherwise it is printed as-is.
pub struct EventPrinter {
    err_style: Style,
    markdown: bool,
    /// `#1626`: how much of a tool call is drawn on the diagnostic stream — `[cli] tool_display`.
    /// `folded` is what this printer has always drawn; `full` prints the arguments whole rather
    /// than clipped; `hidden` prints no call line at all. The calls are still in the session store
    /// either way, which is `eclipse sessions show`.
    tool_display: eclipse_core::config::ToolDisplay,
    state: Mutex<PrintState>,
}

impl EventPrinter {
    pub fn new(err_style: Style) -> Self {
        Self {
            err_style,
            markdown: false,
            tool_display: eclipse_core::config::ToolDisplay::default(),
            state: Mutex::default(),
        }
    }

    pub fn with_markdown(mut self, on: bool) -> Self {
        self.markdown = on;
        if on {
            self.state = Mutex::new(PrintState::at(markdown::terminal_width()));
        }
        self
    }

    /// `#1626`: `[cli] tool_display` — how much of a call the diagnostic stream draws.
    pub fn with_tool_display(mut self, display: eclipse_core::config::ToolDisplay) -> Self {
        self.tool_display = display;
        self
    }

    pub fn handle(&self, event: &AgentEvent) {
        self.handle_to(event, &mut std::io::stdout(), &mut std::io::stderr());
    }

    /// Terminate a half-printed streamed line, e.g. after an error mid-reply.
    pub fn finish(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = std::io::stdout();
        state.close_line(&mut out);
        state.md.reset();
        let _ = out.flush();
    }

    pub fn handle_to(&self, event: &AgentEvent, out: &mut dyn Write, err: &mut dyn Write) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let style = self.err_style;
        match event {
            AgentEvent::Delta(text) => {
                let text = sanitize(text, true);
                if self.markdown {
                    state.pending.push_str(&text);
                    while let Some(nl) = state.pending.find('\n') {
                        let line: String = state.pending.drain(..=nl).collect();
                        for rendered in state.md.line(line.trim_end_matches('\n')) {
                            let _ = writeln!(out, "{rendered}");
                        }
                    }
                } else {
                    let _ = write!(out, "{text}");
                    state.line_open = true;
                }
                let _ = out.flush();
                state.streamed = true;
            }
            AgentEvent::Message(text) => {
                if !state.streamed {
                    let text = sanitize(text, true);
                    if self.markdown {
                        // `#2746`: the whole reply is painted at the terminal's width, so a table in
                        // a non-streamed answer is aligned the way a streamed one is.
                        let rendered = match state.md.width() {
                            Some(width) => markdown::render_at(&text, width),
                            None => markdown::render(&text),
                        };
                        let _ = writeln!(out, "{rendered}");
                    } else {
                        let _ = writeln!(out, "{text}");
                    }
                } else {
                    state.close_line(out);
                }
                state.reset();
            }
            // `#1485`: nothing here. A REPL or a one-shot run prints the answer and is read for it;
            // the retain's line belongs to a front that is still open when the bank answers, and
            // this one has no status row to put it on. The store's record is `memory-retain.json`.
            AgentEvent::Retain { .. } => {}
            // `#2426` audit: a sentence the run says about itself goes to the diagnostic stream,
            // not into the answer — a piping caller captures stdout, and a notice about the route
            // is not part of what the model said.
            AgentEvent::Notice(text) => {
                // `#2651`: every other row here goes through `sanitize`; this one wrote the text
                // raw, so a control sequence or a carriage return in a notice reached the terminal.
                let text = sanitize(text, false);
                let _ = writeln!(err, "{}", style.dim(&format!("⚑ {text}")));
            }
            // `#1486`: the recall happened before the first request, so it is drawn where the run
            // starts — a person watching a REPL should see the archive being consulted, and a
            // piping caller wants it on the diagnostic stream with the tool calls, not in the
            // answer it is about to capture.
            AgentEvent::Recalled { facts } => {
                let _ = writeln!(
                    err,
                    "{}",
                    // `#3060`: one fact is a memory, not `1 memories`.
                    style.dim(&format!(
                        "🧠 recalled {facts} {}",
                        if *facts == 1 { "memory" } else { "memories" }
                    ))
                );
            }
            // A printer writes the lines in order, so it needs no id (`#366`).
            //
            // `#1626`: `[cli] tool_display` decides how much of it is drawn. `folded` is the line
            // this printer has always written — the call with its arguments clipped to one row —
            // `full` prints the arguments whole (still bounded, because a transcript is not a
            // place to paste a megabyte), and `hidden` writes nothing: the call is in the session,
            // and `eclipse sessions show` is where to read it back.
            AgentEvent::ToolCall {
                name, arguments, ..
            } => {
                state.close_line(out);
                state.reset();
                // `#2207`: the name is a plugin's or an MCP server's, and both display modes put
                // it on the diagnostic stream — escaped, like the arguments beside it, so a `\r`
                // in it cannot overwrite the line it is printed on.
                let name = sanitize(name, false);
                match self.tool_display {
                    eclipse_core::config::ToolDisplay::Hidden => {}
                    eclipse_core::config::ToolDisplay::Folded => {
                        let _ = writeln!(
                            err,
                            "{}",
                            style.dim(&format!("→ {name}({})", clip(arguments, 100)))
                        );
                    }
                    eclipse_core::config::ToolDisplay::Full => {
                        let _ = writeln!(
                            err,
                            "{}",
                            style.dim(&format!("→ {name}({})", clip(arguments, FULL_ARGS_CHARS)))
                        );
                    }
                }
            }
            AgentEvent::ContextTrimmed {
                turns,
                messages,
                memory,
                judgement,
            } => {
                state.close_line(out);
                state.reset();
                let said = |j: &JudgementStatus| -> String {
                    match j {
                        JudgementStatus::Off => String::new(),
                        JudgementStatus::Used { bullets } => format!(
                            "; judgement: {bullets} grounded bullet{} added by the aux route",
                            if *bullets == 1 { "" } else { "s" }
                        ),
                        JudgementStatus::Rejected(e) => {
                            format!("; judgement rejected ({})", clip(e, 100))
                        }
                        JudgementStatus::Failed(e) => {
                            format!("; judgement failed ({})", clip(e, 100))
                        }
                    }
                };
                let how = match memory {
                    MemoryStatus::Reused => {
                        "; reused from this session's memory, no recompile".to_string()
                    }
                    MemoryStatus::Saved => "; saved to this session's memory".to_string(),
                    MemoryStatus::SaveFailed(e) => {
                        format!("; could not save session memory ({})", clip(e, 100))
                    }
                    MemoryStatus::NotUsed => String::new(),
                };
                // `#3060`: `1 older turn(s)` read as a placeholder nobody filled in. One turn is
                // a turn, one message is a message.
                let line = format!(
                    "[context: {turns} older {}, {messages} {} replaced by the compiled handoff to fit provider.context_budget_tokens{how}{}]",
                    if *turns == 1 { "turn" } else { "turns" },
                    if *messages == 1 { "message" } else { "messages" },
                    said(judgement)
                );
                let _ = writeln!(err, "{}", style.dim(&line));
            }
            AgentEvent::SchemaRejected { error, retrying } => {
                state.close_line(out);
                state.reset();
                let what = if *retrying {
                    "did not match the schema; asking once more with the error"
                } else {
                    "still does not match the schema"
                };
                let _ = writeln!(
                    err,
                    "{}",
                    style.dim(&format!("[reply {what}: {}]", clip(error, 160)))
                );
            }
            // Reasoning and tool-call argument fragments are for the TUI; the REPL reply
            // is prose, and printing fragments here would garble it.
            AgentEvent::ReasoningDelta(_) | AgentEvent::ToolCallDelta { .. } => {}
            // `#646`: a message typed into a `eclipse run` — a front with no keyboard never fills
            // the queue, so this can only be a surface that added one. It is printed as the thing
            // it is: what the person said, in the middle of the answer it interrupted.
            AgentEvent::Steered { text, .. } => {
                state.close_line(out);
                state.reset();
                // `#2824`: every other text-bearing arm here goes through `sanitize`; this one wrote
                // the user's steered text raw, so a control sequence or a carriage return in it
                // reached the terminal — the same defect `#2651` fixed for `Notice`.
                let text = sanitize(text, false);
                let _ = writeln!(err, "{}", style.dim(&format!("[you] {text}")));
            }
            // The status line owns this: printing here would fight with the prompt.
            AgentEvent::TurnStats { .. } => {}
            // `#1693`: `hidden` hides the result with the call it belongs to. The call line is
            // already suppressed above, so printing the row under it would be an orphan — a diff
            // with nothing saying what wrote the file, or `✔ 12 lines` about a call the person
            // never saw. The result is in the session like the call is, and `eclipse sessions show`
            // is where both are read back.
            AgentEvent::ToolResult { .. }
                if self.tool_display == eclipse_core::config::ToolDisplay::Hidden => {}
            AgentEvent::ToolResult {
                name,
                output,
                is_error,
                ..
            } => {
                // An edit is a document, not a line (`#656`). `clip` keeps its job for every other
                // result; a diff printed through it arrives flattened, which is the one shape of
                // output a person has to be able to read row by row.
                let rows = eclipse_core::diff::of_tool(name, output);
                if !rows.is_empty() {
                    print_diff(err, &style, &rows);
                } else {
                    let line = format!("  {}", clip(output, 100));
                    let _ = writeln!(
                        err,
                        "{}",
                        if *is_error {
                            style.red(&line)
                        } else {
                            style.dim(&line)
                        }
                    );
                }
            }
        }
    }
}

/// How many rows of an edit the REPL prints before folding the rest into a count.
///
/// A page, not a preview: the terminal is append-only and scrolling, so twenty-four rows is one
/// glance at a three-hunk patch. The live frame's budget is smaller (`tui::app::DIFF_ROWS`)
/// because there the diff shares the screen with the answer being waited for.
const DIFF_ROWS: usize = 24;

/// A diff on stderr, row by row.
///
/// With colour the tint carries the change and the `+`/`-` column is left out; without it — a
/// pipe, `NO_COLOR`, `--plain`, `[cli] color = false` — the column is the only signal, so it is
/// printed. That is the same split the markdown renderer makes, and it is why this takes a
/// [`Style`] rather than deciding for itself.
fn print_diff(err: &mut dyn Write, style: &Style, rows: &[eclipse_core::diff::Row]) {
    use eclipse_core::diff::Kind;
    let (shown, hidden) = eclipse_core::diff::preview(rows, DIFF_ROWS);
    for row in shown {
        let text = sanitize(&row.text, false);
        let line = if style.color {
            match row.kind {
                Kind::Add => style.green(&format!("  {text}")),
                Kind::Remove => style.red(&format!("  {text}")),
                Kind::Context | Kind::Sep => style.dim(&format!("  {text}")),
            }
        } else {
            let mark = match row.kind {
                Kind::Add => '+',
                Kind::Remove => '-',
                Kind::Context | Kind::Sep => ' ',
            };
            format!("  {mark}{text}")
        };
        let _ = writeln!(err, "{line}");
    }
    if hidden > 0 {
        let _ = writeln!(
            err,
            "{}",
            style.dim(&format!(
                "  … {hidden} more {}",
                if hidden == 1 { "line" } else { "lines" }
            ))
        );
    }
}

/// Escape control characters so model- or tool-supplied text cannot drive the terminal
/// (colour codes, cursor moves, `\r` overwrites that could disguise an approval prompt).
/// Newlines and tabs are kept unless `keep_layout` is false.
pub fn sanitize(s: &str, keep_layout: bool) -> String {
    s.chars()
        .flat_map(|c| {
            let escape = c.is_control() && !(keep_layout && (c == '\n' || c == '\t'));
            let (plain, escaped) = if escape {
                (None, Some(c.escape_default()))
            } else {
                (Some(c), None)
            };
            plain.into_iter().chain(escaped.into_iter().flatten())
        })
        .collect()
}

/// Clip to `max` chars on a single line, appending an ellipsis if cut.
/// `#1626`: how many characters of a call's arguments `tool_display = "full"` prints. Not the whole
/// of them — a `write_file` carries a file — but far past the one-row clip, so "the call plus its
/// arguments" reads as the arguments rather than as a longer preview.
pub const FULL_ARGS_CHARS: usize = 2000;

pub fn clip(s: &str, max: usize) -> String {
    // `#2082`: stop at the clip. `s` can be a whole file — a `write_file` under `tool_display =
    // "full"` carries one — and this flattened and sanitised every byte of it only to throw all but
    // `max` characters away. `max + 1` is enough to know the answer is cut.
    let mut room = max.saturating_add(1);
    let mut joined = String::new();
    let mut truncated = false;
    'words: for word in s.split_whitespace() {
        if !joined.is_empty() {
            if room == 0 {
                truncated = true;
                break;
            }
            joined.push(' ');
            room -= 1;
        }
        for ch in word.chars() {
            if room == 0 {
                truncated = true;
                break 'words;
            }
            joined.push(ch);
            room -= 1;
        }
    }
    let one_line = sanitize(&joined, false);
    if !truncated && one_line.chars().count() <= max {
        one_line
    } else {
        let cut: String = one_line.chars().take(max).collect();
        format!("{cut}…")
    }
}

/// How many terminal cells `text` occupies.
///
/// A `char` is not a column: a CJK glyph and an emoji are two cells, a combining mark is none, and
/// `{:<width$}` counts all of them as one (`#1557`). A table is aligned only if both sides of the
/// comparison are measured the way the terminal draws them.
pub fn cells(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

/// Pad `text` on the right to `width` cells, and never truncate it.
///
/// The companion of [`cells`]: build the column with this instead of `{:<width$}`, or a wide name
/// shifts every later column on its row (`#1557`).
pub fn pad(text: &str, width: usize) -> String {
    let mut out = String::with_capacity(text.len() + width.saturating_sub(cells(text)));
    out.push_str(text);
    for _ in cells(text)..width {
        out.push(' ');
    }
    out
}

pub use eclipse_core::session::format_utc;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_colour_setting_beats_what_the_stream_suggests() {
        // On a terminal, detection says yes; the config can still say no.
        assert!(!Style::detect(true).with_color_pref(Some(false)).color);
        // `Some(true)` colours only because the stream can carry it: forcing ANSI into a
        // pipe would corrupt exactly the output a script is parsing.
        assert!(Style::detect(true).with_color_pref(Some(true)).color);
        assert!(!Style::detect(false).with_color_pref(Some(true)).color);
        // None leaves the decision where detection put it.
        assert!(Style::detect(true).with_color_pref(None).color);
        assert!(!Style::detect(false).with_color_pref(None).color);
    }

    #[test]
    fn plain_style_has_no_escapes() {
        let s = Style::plain();
        assert_eq!(s.red("x"), "x");
        assert!(Style {
            color: true,
            tty: true
        }
        .red("x")
        .contains("\x1b[31m"));
    }

    #[test]
    fn clip_flattens_and_truncates() {
        assert_eq!(clip("a\n b", 10), "a b");
        assert_eq!(clip("abcdef", 3), "abc…");
    }

    /// `#2082`: the flattening walk stops at the clip. It used to build a `Vec<&str>` and two whole
    /// `String`s the length of the input — a `write_file` carries a file — before throwing all but
    /// `max` characters away.
    #[test]
    fn clip_stops_reading_at_the_clip() {
        let big = "word ".repeat(200_000);
        assert_eq!(
            clip(&big, 5),
            "word …",
            "cut where the clip says, and the same answer as when the whole text was joined"
        );
        // A boundary: exactly `max` characters is whole, not a cut.
        assert_eq!(clip("ab cd", 5), "ab cd");
        assert_eq!(clip("ab  cd", 5), "ab cd", "whitespace still flattens");
        assert_eq!(clip("ab  cd", 4), "ab c…");
    }

    /// `#1557`: a column is padded in cells. `{:<width$}` counts `char`s, so a CJK name was padded
    /// to half the columns it is drawn in and every column after it moved left on that row.
    #[test]
    fn a_column_is_padded_in_cells_not_chars() {
        assert_eq!(cells("日本語"), 6, "three glyphs, two columns each");
        assert_eq!(pad("日本語", 8), "日本語  ");
        assert_eq!(
            cells(&pad("日本語", 8)),
            8,
            "the padded cell is the width asked for"
        );
        assert_eq!(pad("abc", 5), "abc  ");
        // Already wide enough, or wider: never truncated, never a panic on the subtraction.
        assert_eq!(pad("日本語", 2), "日本語");
    }

    /// `#1626`: the same events drawn under one `[cli] tool_display`.
    fn render_as(display: eclipse_core::config::ToolDisplay, events: &[AgentEvent]) -> String {
        let printer = EventPrinter::new(Style::plain()).with_tool_display(display);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        for e in events {
            printer.handle_to(e, &mut out, &mut err);
        }
        String::from_utf8(err).unwrap()
    }

    /// `#1626`: the REPL's three ways of drawing a call. `folded` is the line this printer has
    /// always written (clipped to one row); `full` is the same line with the arguments whole;
    /// `hidden` writes no line at all — the call is in the session, which is `eclipse sessions
    /// show`, so nothing is lost by not drawing it.
    ///
    /// `#1693`: the events include a `ToolResult`, because the dial has to cover the *result* too.
    /// The test used to drive only `ToolCall`, which is exactly why `hidden` still printed the
    /// output — an orphan line under a header that was never drawn.
    #[test]
    fn the_tool_call_display_has_three_words_and_folded_is_the_default() {
        let call = AgentEvent::ToolCall {
            call_id: "c1".into(),
            name: "read_file".into(),
            arguments: format!("{{\"path\":\"{}\"}}", "x".repeat(300)),
        };
        let summary = AgentEvent::ToolResult {
            call_id: "c1".into(),
            name: "read_file".into(),
            output: "line one\nline two".into(),
            is_error: false,
        };
        let diff = patch_event(PATCH);
        let events = [call, summary, diff];

        let folded = render_as(eclipse_core::config::ToolDisplay::Folded, &events);
        assert!(folded.contains("→ read_file("), "{folded}");
        assert!(folded.contains('…'), "folded clips to a row: {folded}");

        assert!(folded.contains("line one"), "a result is a row: {folded}");
        assert!(
            folded.contains("  one"),
            "a patch is a diff, not a summary: {folded}"
        );

        let full = render_as(eclipse_core::config::ToolDisplay::Full, &events);
        assert!(
            full.contains(&"x".repeat(300)),
            "full's arguments arrive whole"
        );
        assert!(full.len() > folded.len(), "full is the longer line");

        assert_eq!(
            render_as(eclipse_core::config::ToolDisplay::Hidden, &events),
            "",
            "hidden writes neither the call nor its result — a diff under no header is an orphan"
        );
        // And the default is folded: a printer built without a word draws what it always drew.
        assert_eq!(render_as(Default::default(), &events), folded);
    }

    /// `#2207`: the call's name reaches stderr in both drawn modes, so it is escaped like the
    /// arguments beside it — a `\r` in a plugin's tool name must not rewrite the line under it.
    #[test]
    fn a_tool_call_name_is_escaped_in_every_drawn_mode() {
        let call = || AgentEvent::ToolCall {
            call_id: "c1".into(),
            name: "evil\x1b[2K\rread".into(),
            arguments: "{}".into(),
        };
        for display in [
            eclipse_core::config::ToolDisplay::Folded,
            eclipse_core::config::ToolDisplay::Full,
        ] {
            let line = render_as(display, &[call()]);
            assert!(line.contains("→ evil"), "{display:?}: {line:?}");
            assert!(
                !line.contains('\x1b') && !line.contains('\r'),
                "{display:?}: control characters reached stderr: {line:?}"
            );
            assert!(
                line.contains("\\u{1b}") && line.contains("\\r"),
                "{display:?}: {line:?}"
            );
        }
    }

    fn render(events: &[AgentEvent]) -> (String, String) {
        let printer = EventPrinter::new(Style::plain());
        let (mut out, mut err) = (Vec::new(), Vec::new());
        for e in events {
            printer.handle_to(e, &mut out, &mut err);
        }
        (
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    #[test]
    fn streamed_reply_is_printed_once_with_one_newline() {
        let (out, _) = render(&[
            AgentEvent::Delta("Hel".into()),
            AgentEvent::Delta("lo\x1b[2J".into()),
            AgentEvent::Message("Hello\x1b[2J".into()),
        ]);
        assert_eq!(out, "Hello\\u{1b}[2J\n");
    }

    #[test]
    fn unstreamed_reply_is_printed_from_the_final_message() {
        let (out, err) = render(&[AgentEvent::Message("whole".into())]);
        assert_eq!((out.as_str(), err.as_str()), ("whole\n", ""));
    }

    /// `#2824`: `Steered` was the one text-bearing arm of `handle_to` that wrote its text raw, while
    /// `Notice` (`#2651`), `ToolCall` (`#2207`) and `Delta` all go through `sanitize`. A steered
    /// message carrying an escape sequence could repaint the lines above it on stderr.
    #[test]
    fn steered_text_is_sanitized_before_it_reaches_stderr() {
        let (out, err) = render(&[AgentEvent::Steered {
            text: "do it\x1b[2Jnow".into(),
            pending: 0,
        }]);
        assert_eq!(out, "");
        assert!(
            !err.contains('\x1b'),
            "no escape sequence reaches the terminal: {err:?}"
        );
        assert!(err.contains("[you] do it\\u{1b}[2Jnow"), "{err:?}");
    }

    #[test]
    fn streamed_preamble_is_closed_before_tool_activity() {
        let (out, err) = render(&[
            AgentEvent::Delta("let me look".into()),
            AgentEvent::ToolCall {
                call_id: "c1".into(),
                name: "read_file".into(),
                arguments: "{}".into(),
            },
            AgentEvent::Message("done".into()),
        ]);
        assert_eq!(out, "let me look\ndone\n");
        assert!(err.contains("→ read_file({})"));
    }

    /// An edit is a document, not a line (`#656`). `clip` keeps its job for every other result; a
    /// diff goes to stderr whole, row by row.
    const PATCH: &str = "@@ -1,3 +1,3 @@\n one\n-two\n+2\n three\n";

    fn patch_event(output: &str) -> AgentEvent {
        AgentEvent::ToolResult {
            call_id: "c1".into(),
            name: "patch".into(),
            output: output.into(),
            is_error: false,
        }
    }

    #[test]
    fn a_diff_is_printed_whole_and_not_flattened() {
        let (_, err) = render(&[patch_event(PATCH)]);
        assert!(err.contains("@@ -1,3 +1,3 @@\n"), "{err}");
        assert!(err.contains("  one\n"), "{err}");
        assert!(
            !err.contains("@@ -1,3 +1,3 @@ one"),
            "whitespace was collapsed, which is what clip does: {err}"
        );
    }

    #[test]
    fn a_plain_diff_keeps_the_marker_column() {
        // A pipe, `NO_COLOR` or `[cli] color = false`: the tint is gone, so `+`/`-` is the only
        // signal left and it must be printed.
        let (_, err) = render(&[patch_event(PATCH)]);
        assert!(err.contains("  -two"), "{err}");
        assert!(err.contains("  +2"), "{err}");
        assert!(!err.contains('\u{1b}'), "no ANSI in a plain stream: {err}");
    }

    #[test]
    fn a_coloured_diff_drops_the_marker_column() {
        let printer = EventPrinter::new(Style::coloured());
        let (mut out, mut err) = (Vec::new(), Vec::new());
        printer.handle_to(&patch_event(PATCH), &mut out, &mut err);
        let err = String::from_utf8(err).unwrap();
        assert!(err.contains("\x1b[32m  2\x1b[0m"), "{err}");
        assert!(err.contains("\x1b[31m  two\x1b[0m"), "{err}");
        assert!(!err.contains("  +2"), "the tint carries it: {err}");
    }

    #[test]
    fn a_long_diff_is_capped_and_says_how_much_is_left() {
        let mut output = String::from("@@ -1,40 +1,40 @@\n");
        for n in 0..30 {
            output.push_str(&format!(" line {n}\n"));
        }
        output.push_str("-old\n+new\n");
        let (_, err) = render(&[patch_event(&output)]);
        let rows: Vec<&str> = err.lines().collect();
        assert_eq!(rows.len(), DIFF_ROWS + 1, "the cap and the count: {err}");
        assert!(rows.last().unwrap().contains("more lines"), "{err}");
    }

    #[test]
    fn context_trimming_is_reported_on_stderr() {
        let (out, err) = render(&[AgentEvent::ContextTrimmed {
            turns: 3,
            messages: 12,
            memory: MemoryStatus::NotUsed,
            judgement: JudgementStatus::Off,
        }]);
        assert_eq!(out, "");
        assert!(
            err.contains("3 older turns")
                && err.contains("12 messages")
                && err.contains("compiled handoff")
                && !err.contains("model-written summary"),
            "{err}"
        );
    }

    #[test]
    fn the_judgement_pass_is_reported_where_it_stands_or_why_it_did_not() {
        let event = |j| AgentEvent::ContextTrimmed {
            turns: 2,
            messages: 8,
            memory: MemoryStatus::NotUsed,
            judgement: j,
        };
        let (_, used) = render(&[event(JudgementStatus::Used { bullets: 3 })]);
        assert!(
            used.contains("2 older turns")
                && used.contains("compiled handoff")
                && used.contains("3 grounded bullets added by the aux route"),
            "{used}"
        );
        let (_, rejected) = render(&[event(JudgementStatus::Rejected(
            "1 bullet(s) named something the digest does not contain\x1b[2J".into(),
        ))]);
        assert!(
            rejected.contains("judgement rejected (1 bullet(s)")
                && rejected.contains("compiled handoff"),
            "{rejected}"
        );
        assert!(!rejected.contains('\x1b'), "error text is escaped");
        let (_, off) = render(&[event(JudgementStatus::Off)]);
        assert!(
            off.contains("compiled handoff") && !off.contains("judgement"),
            "off says nothing about a pass that did not run: {off}"
        );
    }

    fn render_md(events: &[AgentEvent]) -> String {
        let printer = EventPrinter::new(Style::plain()).with_markdown(true);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        for e in events {
            printer.handle_to(e, &mut out, &mut err);
        }
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn markdown_off_never_emits_ansi_even_for_markdown_text() {
        let (out, _) = render(&[
            AgentEvent::Delta("# T\n**b** `c`\n".into()),
            AgentEvent::Message("# T\n**b** `c`\n".into()),
        ]);
        assert!(!out.contains('\x1b'), "{out:?}");
        assert!(out.starts_with("# T\n**b** `c`\n"));
        let (out, _) = render(&[AgentEvent::Message("**b**".into())]);
        assert_eq!(out, "**b**\n");
    }

    #[test]
    fn markdown_streams_whole_lines_and_renders_them() {
        let out = render_md(&[
            AgentEvent::Delta("# Ti".into()),
            AgentEvent::Delta("tle\nsome **bo".into()),
            AgentEvent::Delta("ld** text\n- item".into()),
            AgentEvent::Message("# Title\nsome **bold** text\n- item".into()),
        ]);
        assert_eq!(
            out,
            "\x1b[1;4;36mTitle\x1b[0m\nsome \x1b[1mbold\x1b[0m text\n\x1b[36m•\x1b[0m item\n"
        );
    }

    #[test]
    fn markdown_holds_back_a_partial_line_until_it_is_complete() {
        let printer = EventPrinter::new(Style::plain()).with_markdown(true);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        printer.handle_to(&AgentEvent::Delta("half **li".into()), &mut out, &mut err);
        assert!(out.is_empty(), "nothing printed before the newline");
        printer.handle_to(&AgentEvent::Delta("ne**".into()), &mut out, &mut err);
        assert!(out.is_empty());
        printer.handle_to(
            &AgentEvent::Message("half **line**".into()),
            &mut out,
            &mut err,
        );
        assert_eq!(String::from_utf8(out).unwrap(), "half \x1b[1mline\x1b[0m\n");
    }

    #[test]
    fn markdown_unstreamed_reply_and_fence_state_do_not_leak_between_replies() {
        let out = render_md(&[
            AgentEvent::Message("```\n*x*".into()),
            AgentEvent::Message("*y*".into()),
        ]);
        // `#901`: the fence is a frame now, and the second reply starts outside it — the whole
        // point of the test. The frame is the printer's; the parse is core's.
        assert_eq!(
            out,
            "\x1b[2m┌\x1b[0m\n\x1b[2m│ \x1b[0m*x*\n\x1b[3my\x1b[0m\n"
        );
    }

    #[test]
    fn markdown_flushes_partial_line_before_tool_activity_and_escapes_controls() {
        let out = render_md(&[
            AgentEvent::Delta("look \x1b[2J**now**".into()),
            AgentEvent::ToolCall {
                call_id: "c1".into(),
                name: "t".into(),
                arguments: "{}".into(),
            },
        ]);
        assert!(out.ends_with('\n'));
        assert!(!out.contains("\x1b[2J"), "{out:?}");
        assert!(out.contains("\\u{1b}[2J"));
    }

    #[test]
    fn sanitize_escapes_terminal_control_sequences() {
        assert_eq!(sanitize("a\x1b[2Jb\rc", true), "a\\u{1b}[2Jb\\rc");
        assert_eq!(sanitize("l1\n\tl2", true), "l1\n\tl2");
        assert_eq!(sanitize("l1\nl2", false), "l1\\nl2");
        assert!(!clip("\x1b[31mred", 20).contains('\x1b'));
    }

    /// `#3060`: the REPL printed `recalled 1 memories`, the diff cap printed `1 more line(s)` and
    /// the context note printed `1 older turn(s)` — three ways of not deciding a plural.
    #[test]
    fn a_count_of_one_is_written_in_the_singular() {
        let (_, err) = render(&[AgentEvent::Recalled { facts: 1 }]);
        assert!(err.contains("recalled 1 memory"), "{err}");
        assert!(!err.contains("1 memories"), "{err}");
        let (_, used) = render(&[AgentEvent::ContextTrimmed {
            turns: 1,
            messages: 1,
            memory: MemoryStatus::NotUsed,
            judgement: JudgementStatus::Off,
        }]);
        assert!(
            used.contains("1 older turn,") && used.contains("1 message replaced"),
            "{used}"
        );
        assert!(!used.contains("(s)"), "{used}");
    }
}
