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
///
/// `#3207`: the marker is documented as `MEDIA:/absolute/path` and the check was only "not empty",
/// so `MEDIA:foo/bar.png` and `MEDIA:../../etc/passwd` were stripped out of the prose, counted as
/// delivered cards and appended to `delivered.txt` verbatim. A path that is not absolute is not
/// this rule's business, and one that climbs is not a file the reply was handed.
fn marker(line: &str) -> Option<String> {
    let rest = line.trim().strip_prefix("MEDIA:")?.trim();
    let path = rest
        .trim_matches('`')
        .trim_matches('"')
        .trim_matches('\'')
        .trim();
    if path.is_empty() {
        return None;
    }
    let parsed = std::path::Path::new(path);
    if !parsed.is_absolute() {
        return None;
    }
    if parsed
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return None;
    }
    Some(path.to_string())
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

/// The file the store keeps, beside `sessions.db`, naming every path a reply has handed over
/// (`#2602`).
///
/// The read roots are four fixed directories, and a render lane writes where its skill says to
/// write — outside all four. The marker a reply carries is the permission for that one file, so the
/// store records the paths its replies delivered and the read routes accept a path on this list in
/// addition to the roots. One line per path, as the reply wrote it.
pub const DELIVERED_FILE: &str = "delivered.txt";

/// `#3208`: whether a path a reply names is one the store must not treat as a delivery.
///
/// The marker is the permission for one file, and the read routes grant that permission on the
/// store's word — so a reply that a prompt injection wrote could hand over anything the process can
/// read: `/etc/passwd`, `/proc/self/environ`, `~/.ssh/id_rsa`. The web route refuses the hidden
/// roots and `.env*` by name; this is the same list read at the other end, where the record is
/// made, plus the system trees no render lane ever writes to.
fn is_sensitive_path(path: &std::path::Path) -> bool {
    const SYSTEM: &[&str] = &[
        "/etc", "/proc", "/sys", "/dev", "/root", "/boot", "/var/run", "/var/lib",
    ];
    if SYSTEM.iter().any(|root| path.starts_with(root)) {
        return true;
    }
    // `default_hidden_paths` is the list the read route refuses (`~/.ssh`, `~/.gnupg`, `~/.aws`,
    // `~/.hermes`), read here so the two ends cannot disagree about what a secret tree is. The
    // entries are written with a `~`, so they are expanded before the comparison — an unexpanded
    // `~/.ssh` starts with nothing a real path begins with, and the check would pass everything.
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    crate::config::default_hidden_paths().iter().any(|root| {
        let root = match root.strip_prefix("~") {
            Ok(rest) => match &home {
                Some(h) => h.join(rest),
                None => return false,
            },
            Err(_) => root.clone(),
        };
        path.starts_with(&root)
    })
}

/// Record every path `text` delivers, in `dir`, skipping the ones already recorded.
///
/// A reply with no `MEDIA:` line records nothing and does not create the file. A failure here is
/// the caller's to ignore: a reply that was stored is stored, and a card that will not open is a
/// worse answer than a turn that failed to write a side file — never the other way round.
pub fn record_delivered(dir: &std::path::Path, text: &str) -> std::io::Result<()> {
    let known = delivered(dir);
    let fresh: Vec<String> = files(text)
        .into_iter()
        .filter(|path| !known.contains(path))
        // `#3208`: a path the read routes must never serve is not recorded, so the marker cannot
        // be used to make a secret file fetchable.
        .filter(|path| !is_sensitive_path(std::path::Path::new(path)))
        .collect();
    if fresh.is_empty() {
        return Ok(());
    }
    let mut open = std::fs::OpenOptions::new();
    open.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.mode(0o600);
    }
    let mut out = String::new();
    for path in &fresh {
        out.push_str(path);
        out.push('\n');
    }
    std::io::Write::write_all(&mut open.open(dir.join(DELIVERED_FILE))?, out.as_bytes())
}

/// Every path a store has recorded as handed over, in the order the replies named them.
///
/// An install with no deliveries yet has no file, and that is an empty list rather than an error:
/// the read routes then behave exactly as they did before there was a list.
pub fn delivered(dir: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(dir.join(DELIVERED_FILE))
        .map(|text| {
            text.lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `#2602`: a stored reply that handed a file over records its path once, and a reply that
    /// named the marker without delivering (inside a fence, in prose) records nothing.
    #[test]
    fn a_stored_reply_records_the_paths_it_handed_over() {
        let dir = tempfile::tempdir().unwrap();
        record_delivered(dir.path(), "Here it is.\n\nMEDIA:/render/out/clip.mp4\n").unwrap();
        record_delivered(
            dir.path(),
            "MEDIA:/render/out/clip.mp4\nMEDIA:/render/out/b.png",
        )
        .unwrap();
        assert_eq!(
            delivered(dir.path()),
            vec!["/render/out/clip.mp4", "/render/out/b.png"],
            "each path once, in the order the replies named them"
        );
        record_delivered(dir.path(), "nothing delivered here").unwrap();
        record_delivered(dir.path(), "```\nMEDIA:/render/fenced.mp4\n```").unwrap();
        assert_eq!(
            delivered(dir.path()),
            vec!["/render/out/clip.mp4", "/render/out/b.png"],
            "prose and fences are not deliveries"
        );
        let none = tempfile::tempdir().unwrap();
        assert!(delivered(none.path()).is_empty());
        assert!(
            !none.path().join(DELIVERED_FILE).exists(),
            "a reply with no marker does not create the file"
        );
    }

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

    /// `#3207`: the marker is documented as `MEDIA:/absolute/path`, and the check was only "not
    /// empty" — so a relative path and a traversal were stripped out of the prose, counted as a
    /// delivered card and appended to `delivered.txt` verbatim.
    #[test]
    fn a_marker_that_is_not_an_absolute_path_is_not_a_delivery() {
        assert!(
            files("MEDIA:foo/bar.png").is_empty(),
            "a relative path is not the marker's shape"
        );
        assert!(
            files("MEDIA:../../etc/passwd").is_empty(),
            "nor is one that climbs out of where it came from"
        );
        assert!(
            files("MEDIA:/tmp/../etc/passwd").is_empty(),
            "an absolute path that still climbs is not a delivered file"
        );
        // The unchanged control: the marker's own shape still delivers, and stays in the prose
        // when it is not a path at all.
        assert_eq!(files("MEDIA:/tmp/clip.mp4"), vec!["/tmp/clip.mp4"]);
        let text = "Here it is.\nMEDIA:foo/bar.png\nThat is all.";
        assert!(
            strip(text).contains("MEDIA:foo/bar.png"),
            "a line that delivers nothing is left where the reader can see it"
        );
    }

    /// `#3208`: `record_delivered` wrote any path a reply named into `delivered.txt`, and the read
    /// routes grant access to a path on that list — so a prompt-injected reply could make
    /// `/etc/passwd` or `~/.ssh/id_rsa` fetchable through the dashboard.
    #[test]
    fn a_secret_or_system_path_is_never_recorded_as_a_delivery() {
        let dir = tempfile::tempdir().unwrap();
        record_delivered(
            dir.path(),
            "MEDIA:/etc/passwd\nMEDIA:/proc/self/environ\nMEDIA:/render/out/clip.mp4\n",
        )
        .unwrap();
        assert_eq!(
            delivered(dir.path()),
            vec!["/render/out/clip.mp4"],
            "a system path is not a delivery the read route may serve"
        );
        // The hidden roots the web route refuses by name are refused here too, and the comparison
        // is on the expanded path — `~/.ssh` written as `~` starts with nothing a real path does.
        let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
        let ssh_key = home.join(".ssh/id_rsa");
        record_delivered(dir.path(), &format!("MEDIA:{}", ssh_key.display())).unwrap();
        assert_eq!(
            delivered(dir.path()),
            vec!["/render/out/clip.mp4"],
            "a key under `~/.ssh` is not recorded"
        );
    }
}
