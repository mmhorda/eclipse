//! Minimal terminal styling: ANSI colors, disabled when not a TTY or `NO_COLOR` is set.

use agent_core::runtime::AgentEvent;
use std::io::{IsTerminal, Write};
use std::sync::Mutex;

#[derive(Clone, Copy)]
pub struct Style {
    pub color: bool,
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
}

#[derive(Default)]
struct PrintState {
    /// Streamed text is on stdout without its trailing newline yet.
    line_open: bool,
    /// The current model reply was already printed as deltas.
    streamed: bool,
}

/// Renders agent events: assistant text goes to stdout (incrementally when the
/// provider streams), tool activity to stderr.
pub struct EventPrinter {
    err_style: Style,
    state: Mutex<PrintState>,
}

impl EventPrinter {
    pub fn new(err_style: Style) -> Self {
        Self {
            err_style,
            state: Mutex::default(),
        }
    }

    pub fn handle(&self, event: &AgentEvent) {
        self.handle_to(event, &mut std::io::stdout(), &mut std::io::stderr());
    }

    /// Terminate a half-printed streamed line, e.g. after an error mid-reply.
    pub fn finish(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if std::mem::take(&mut state.line_open) {
            let mut out = std::io::stdout();
            let _ = writeln!(out);
            let _ = out.flush();
        }
    }

    pub fn handle_to(&self, event: &AgentEvent, out: &mut dyn Write, err: &mut dyn Write) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let style = self.err_style;
        match event {
            AgentEvent::Delta(text) => {
                let _ = write!(out, "{}", sanitize(text, true));
                let _ = out.flush();
                state.line_open = true;
                state.streamed = true;
            }
            AgentEvent::Message(text) => {
                if !state.streamed {
                    let _ = writeln!(out, "{}", sanitize(text, true));
                } else if state.line_open {
                    let _ = writeln!(out);
                }
                *state = PrintState::default();
            }
            AgentEvent::ToolCall { name, arguments } => {
                if state.line_open {
                    let _ = writeln!(out);
                }
                *state = PrintState::default();
                let _ = writeln!(
                    err,
                    "{}",
                    style.dim(&format!("→ {name}({})", clip(arguments, 100)))
                );
            }
            AgentEvent::ToolResult {
                output, is_error, ..
            } => {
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
pub fn clip(s: &str, max: usize) -> String {
    let one_line = sanitize(&s.split_whitespace().collect::<Vec<_>>().join(" "), false);
    if one_line.chars().count() <= max {
        one_line
    } else {
        let cut: String = one_line.chars().take(max).collect();
        format!("{cut}…")
    }
}

/// Format unix milliseconds as `YYYY-MM-DD HH:MM` (UTC).
pub fn format_utc(ms: u64) -> String {
    let secs = ms / 1000;
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Howard Hinnant's civil-from-days algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}",
        rem / 3600,
        rem % 3600 / 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_formatting() {
        assert_eq!(format_utc(0), "1970-01-01 00:00");
        assert_eq!(format_utc(1_709_210_096_000), "2024-02-29 12:34");
    }

    #[test]
    fn plain_style_has_no_escapes() {
        let s = Style { color: false };
        assert_eq!(s.red("x"), "x");
        assert!(Style { color: true }.red("x").contains("\x1b[31m"));
    }

    #[test]
    fn clip_flattens_and_truncates() {
        assert_eq!(clip("a\n b", 10), "a b");
        assert_eq!(clip("abcdef", 3), "abc…");
    }

    fn render(events: &[AgentEvent]) -> (String, String) {
        let printer = EventPrinter::new(Style { color: false });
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

    #[test]
    fn streamed_preamble_is_closed_before_tool_activity() {
        let (out, err) = render(&[
            AgentEvent::Delta("let me look".into()),
            AgentEvent::ToolCall {
                name: "read_file".into(),
                arguments: "{}".into(),
            },
            AgentEvent::Message("done".into()),
        ]);
        assert_eq!(out, "let me look\ndone\n");
        assert!(err.contains("→ read_file({})"));
    }

    #[test]
    fn sanitize_escapes_terminal_control_sequences() {
        assert_eq!(sanitize("a\x1b[2Jb\rc", true), "a\\u{1b}[2Jb\\rc");
        assert_eq!(sanitize("l1\n\tl2", true), "l1\n\tl2");
        assert_eq!(sanitize("l1\nl2", false), "l1\\nl2");
        assert!(!clip("\x1b[31mred", 20).contains('\x1b'));
    }
}
