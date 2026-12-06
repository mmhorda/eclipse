//! `MEDIA:` delivery — the line a reply writes to hand a file to the reader.
//!
//! The terminal's rule is that a path in the text is not a link, so every surface that *can* draw a
//! file — the dashboard's transcript, the row of the call that produced it — needs a marker it can
//! find in the words. `MEDIA:/absolute/path` alone on its line is that marker. It is Hermes' marker,
//! so a model that learned the habit there needs no second one here, and the extension list is not
//! consulted: a path is a path, and the surface decides what it can draw.
//!
//! The parse lives in this crate rather than in the page for the reason `md` does (`#901`): a rule a
//! front-end invents is a rule no test in this repository can check.

/// Files one reply may hand over. A reply that carries more is a directory listing, and forty
/// players in one bubble is not a transcript.
pub const MAX_FILES: usize = 8;

/// The path a line delivers, if it is a delivery line.
fn marker(line: &str) -> Option<String> {
    let rest = line.trim().strip_prefix("MEDIA:")?.trim();
    let path = rest
        .trim_matches('`')
        .trim_matches('"')
        .trim_matches('\'')
        .trim();
    (!path.is_empty()).then(|| path.to_string())
}

/// Every path `text` delivers, in the order it names them, without repeats.
pub fn files(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut fenced = false;
    for line in text.lines() {
        // A `MEDIA:` line inside a fence is a document talking about the marker, not a delivery.
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            continue;
        }
        if let Some(path) = marker(line) {
            if !out.contains(&path) {
                out.push(path);
            }
            if out.len() == MAX_FILES {
                break;
            }
        }
    }
    out
}

/// `text` without its delivery lines — what the reader is meant to read.
pub fn strip(text: &str) -> String {
    let mut fenced = false;
    let mut kept: Vec<&str> = Vec::new();
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            kept.push(line);
            continue;
        }
        if !fenced && marker(line).is_some() {
            continue;
        }
        kept.push(line);
    }
    let mut out = kept.join("\n");
    while out.contains("\n\n\n") {
        out = out.replace("\n\n\n", "\n\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The marker is a whole line: the sentence above the path is still the explanation, and a path
    /// mentioned inside prose is not an attachment.
    #[test]
    fn a_delivery_is_the_line_that_names_a_file() {
        let text =
            "Here is the clip.\n\nMEDIA:/home/mmhorda/speech-ab12.mp3\n\nIt says what you asked.";
        assert_eq!(files(text), vec!["/home/mmhorda/speech-ab12.mp3"]);
        let shown = strip(text);
        assert!(
            !shown.contains("MEDIA:"),
            "the marker is not shown: {shown}"
        );
        assert!(shown.contains("Here is the clip.") && shown.contains("It says what you asked."));
        assert!(
            files("run `MEDIA:foo` to see").is_empty(),
            "not a line of its own"
        );
        assert!(
            files("MEDIA:  ").is_empty(),
            "a marker with no path delivers nothing"
        );
    }

    /// A document that shows the marker inside a fence is a document, not a delivery — and a path
    /// wrapped in the backticks a model likes to use is still the path.
    #[test]
    fn a_fence_is_a_document_and_backticks_are_punctuation() {
        assert!(files("```\nMEDIA:/tmp/example.png\n```").is_empty());
        assert_eq!(files("MEDIA: `/tmp/a.png`"), vec!["/tmp/a.png"]);
        assert_eq!(files("MEDIA:\"/tmp/a b.png\""), vec!["/tmp/a b.png"]);
    }

    /// Two lines for one file deliver it once, and a reply that lists a directory is capped.
    #[test]
    fn one_file_is_delivered_once() {
        let twice = "MEDIA:/tmp/a.mp3\nMEDIA:/tmp/a.mp3";
        assert_eq!(files(twice), vec!["/tmp/a.mp3"]);
        let many: Vec<String> = (0..20).map(|i| format!("MEDIA:/tmp/{i}.png")).collect();
        assert_eq!(files(&many.join("\n")).len(), MAX_FILES);
    }
}
