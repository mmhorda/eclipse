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

/// One pass, one rule (`#1050`): which paths are delivered, and which lines said so. `files` and
/// `strip` read the same answer, which is the only way a line that is not delivered can stay in the
/// prose: the cap is a rule about cards, and a ninth file the card row cannot hold is still a path
/// the reader can see and copy.
fn scan(text: &str) -> (Vec<String>, Vec<usize>) {
    let mut paths: Vec<String> = Vec::new();
    let mut said: Vec<usize> = Vec::new();
    let mut fenced = false;
    for (i, line) in text.lines().enumerate() {
        // A `MEDIA:` line inside a fence is a document talking about the marker, not a delivery.
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            continue;
        }
        let Some(path) = marker(line) else {
            continue;
        };
        if !paths.contains(&path) {
            // Past the cap the line is left where it is: it delivers no card, and deleting it would
            // hide the ninth file from the reader as surely as a card that never arrived.
            if paths.len() == MAX_FILES {
                continue;
            }
            paths.push(path);
        }
        said.push(i);
    }
    (paths, said)
}

/// Every path `text` delivers, in the order it names them, without repeats.
pub fn files(text: &str) -> Vec<String> {
    scan(text).0
}

/// `text` without the delivery lines — what the reader is meant to read. Only the lines `files`
/// actually delivered leave the prose (`#1050`): before that, this removed *every* marker line while
/// the cap stopped the card row at eight, so a ninth `MEDIA:` line disappeared from both.
pub fn strip(text: &str) -> String {
    let (_, delivered) = scan(text);
    let mut kept: Vec<&str> = Vec::new();
    for (i, line) in text.lines().enumerate() {
        if !delivered.contains(&i) {
            kept.push(line);
        }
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

    /// `#1050`: the cap is a rule about cards, not about the prose. Nine lines deliver eight and
    /// the ninth stays readable, instead of vanishing from both the card row and the answer.
    #[test]
    fn a_file_past_the_cap_is_still_in_the_prose() {
        let many: Vec<String> = (0..=MAX_FILES)
            .map(|i| format!("MEDIA:/tmp/{i}.png"))
            .collect();
        let text = format!("here they are:\n{}", many.join("\n"));
        let delivered = files(&text);
        assert_eq!(delivered.len(), MAX_FILES, "one card per delivered file");
        assert_eq!(delivered.last().unwrap(), "/tmp/7.png");
        let shown = strip(&text);
        assert!(
            shown.contains("MEDIA:/tmp/8.png"),
            "the ninth line is not delivered, so it is not deleted either: {shown}"
        );
        for path in &delivered {
            assert!(
                !shown.contains(path.as_str()),
                "{path} was delivered, so its line is the card"
            );
        }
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
