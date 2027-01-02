//! Notices: the one place this install tells you something went wrong, or finished, without
//! being asked.
//!
//! A session records what a turn *did* and, since `#2701`, how it ended (`crate::verdict`); a cron
//! job records its own outcome in `state/cron.json` and every run's answer in a file. Both are
//! facts sitting in a store that nobody opens. Nothing carries them to a person, so a turn that
//! died mid-tool and a job that failed at 03:45 are found — if at all — by going and looking.
//!
//! A notice is that fact made visible: a stable `id`, a `severity`, a `source` (`cron`, `turn`, a
//! plugin), a short `title`, at most one sentence of `body`, and the place to go (`link`). It is
//! plain data in one table, so it survives a restart and can be read by every front — the
//! dashboard, `eclipse notices`, the Android app — without any of them re-deriving it.
//!
//! Two rules keep a feed like this usable, and both are enforced here rather than trusted to a
//! caller:
//!
//! * **A notice is deduplicated by its id.** A job that fails every five minutes for a day is one
//!   notice with a raised `count` and a fresh `at_ms`, not 288 rows. That is the whole difference
//!   between a feed somebody reads and a feed somebody turns off.
//! * **Read state belongs to the notice, not to the reader.** `ack_ms` is stamped once, on the
//!   row. There is no second client to synchronise with on one machine, and a per-client copy of a
//!   watermark is a second fact that can disagree with the first.
//!
//! This module is free of the store and the network on purpose, like `verdict`: it is the rule,
//! and a rule that needs a database to be tested is a rule that stops being tested.

use serde::{Deserialize, Serialize};

/// How much a notice asks of you. Ordered: `Info < Warn < Bad`, so a caller can ask for "anything
/// at least this loud" and the feed can sort without a lookup table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// Worth knowing. A finished cron run, an installed build.
    Info,
    /// Something to look at, without anything being broken. A turn stopped by a hook.
    Warn,
    /// Something is wrong and probably needs doing. A failed job, a turn that died mid-tool.
    Bad,
}

impl Severity {
    /// The word a surface draws.
    pub fn as_str(self) -> &'static str {
        match self {
            Severity::Info => "info",
            Severity::Warn => "warn",
            Severity::Bad => "bad",
        }
    }
}

/// Which part of the install a notice came from. Open-ended on purpose — a plugin is a source too,
/// and a closed enum would make every new one a change to this file.
pub type Source = String;

/// The sources this build writes itself, so a surface can name them the same way twice.
pub const SOURCE_CRON: &str = "cron";
pub const SOURCE_TURN: &str = "turn";

/// `#2853`: how much of a notice's `body` is kept. The module doc's "at most one sentence" is these
/// characters: enough for a sentence that names what happened and where, not enough for a page.
pub const BODY_CAP: usize = 240;

/// `#3211`: how much of a notice's `title` is kept — one short line across every surface.
pub const TITLE_CAP: usize = 120;

/// `#2853`: a body is one line of at most `limit` characters. Whitespace — newlines included —
/// collapses to one space, and a body past the cap is cut on a character boundary with an ellipsis,
/// so no surface has to guess where the text ends.
fn one_line(body: String, limit: usize) -> String {
    let flat = body.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= limit {
        return flat;
    }
    let mut out: String = flat.chars().take(limit.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// `#2715`: an install that an upgrade left with something `eclipse doctor` would call unhealthy.
pub const SOURCE_UPGRADE: &str = "upgrade";

/// One notice: what happened, how bad it is, and where to go.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Notice {
    /// Stable identity, and the dedupe key. Two notices with one id are one notice: the second
    /// raises `count` and moves `at_ms` instead of adding a row.
    pub id: String,
    pub severity: Severity,
    pub source: Source,
    /// One line. What a feed row, a toast and the Android notification all say.
    pub title: String,
    /// At most a sentence or two of detail. Empty when the title is the whole story.
    #[serde(default)]
    pub body: String,
    /// Where to go: a session id, a cron job name, a workspace-relative path. Never a URL — a
    /// notice that can only be read is not as good as one that takes you to the thing, and a link
    /// is the one field a surface can safely turn into a click.
    #[serde(default)]
    pub link: Option<Link>,
    /// Unix ms of the newest occurrence. A repeated notice moves this forward, and that is what
    /// puts it back at the top of the feed.
    pub at_ms: u64,
    /// Unix ms the notice was acknowledged, or `None` while it is unread.
    #[serde(default)]
    pub ack_ms: Option<u64>,
    /// How many times this notice has been raised. `1` for a single event; a repeating failure
    /// counts up, so the feed can say "×12" instead of showing twelve rows.
    #[serde(default = "one")]
    pub count: u32,
}

impl<'de> Deserialize<'de> for Notice {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct RawNotice {
            id: String,
            severity: Severity,
            source: Source,
            title: String,
            #[serde(default)]
            body: String,
            #[serde(default)]
            link: Option<Link>,
            at_ms: u64,
            #[serde(default)]
            ack_ms: Option<u64>,
            #[serde(default = "one")]
            count: u32,
        }
        let raw = RawNotice::deserialize(deserializer)?;
        if let Some(Link::Path { ref path }) = raw.link {
            if !Link::is_valid_workspace_path(path) {
                return Err(serde::de::Error::custom(format!(
                    "invalid workspace-relative notice link path: {path:?}"
                )));
            }
        }
        Ok(Notice {
            id: raw.id,
            severity: raw.severity,
            source: raw.source,
            title: one_line(raw.title, TITLE_CAP),
            body: one_line(raw.body, BODY_CAP),
            link: raw.link,
            at_ms: raw.at_ms,
            ack_ms: raw.ack_ms,
            count: raw.count,
        })
    }
}

fn one() -> u32 {
    1
}

impl Notice {
    /// A fresh notice, unread, seen once.
    pub fn new(
        id: impl Into<String>,
        severity: Severity,
        source: impl Into<String>,
        title: impl Into<String>,
        at_ms: u64,
    ) -> Self {
        Self {
            id: id.into(),
            severity,
            source: source.into(),
            title: one_line(title.into(), TITLE_CAP),
            body: String::new(),
            link: None,
            at_ms,
            ack_ms: None,
            count: 1,
        }
    }

    pub fn with_body(mut self, body: impl Into<String>) -> Self {
        // `#2853`: the module doc promises "at most one sentence of `body`", and this stored
        // whatever it was handed — a turn's `verdict.note` is a whole error message, newlines and
        // all, and it goes out to every front (dashboard, `eclipse notices`, the Android
        // notification). Flattened to one line and bounded here, where the rule lives, so a caller
        // cannot leak a page of text into the feed.
        self.body = one_line(body.into(), BODY_CAP);
        self
    }

    pub fn with_link(mut self, link: Link) -> Self {
        // `#3212`: reject non-workspace-relative paths (absolute, traversal, URI schemes).
        if let Link::Path { ref path } = link {
            if !Link::is_valid_workspace_path(path) {
                self.link = None;
                return self;
            }
        }
        self.link = Some(link);
        self
    }

    /// Whether this notice wants attention: nobody has acknowledged it yet.
    ///
    /// Not a question about severity. A finished job is as worth telling you about as a failed
    /// one — the difference between them is how loudly the feed colours the row, not whether the
    /// row exists. A feed that hid the ordinary case would be a feed whose badge cannot be trusted
    /// to reach zero: `ok` would be unread forever and never counted.
    pub fn wants_attention(&self) -> bool {
        self.ack_ms.is_none()
    }

    /// Fold a second occurrence of the same notice in. The id is the identity, so everything that
    /// decides *what* the notice is (severity, source, title, link) is taken from the newer one —
    /// a job failing for a different reason is that job failing, not two notices — and the count
    /// and the moment are kept.
    pub fn absorb(&mut self, newer: &Notice) {
        self.severity = newer.severity;
        self.title = newer.title.clone();
        self.body = newer.body.clone();
        self.link = newer.link.clone();
        self.at_ms = newer.at_ms;
        self.count = self.count.saturating_add(1);
        // A notice that was read and then raised again is unread again: the reader dismissed the
        // *old* fact, and this is a new one.
        self.ack_ms = None;
    }

    /// The row as a surface draws it, with the count folded into the title's tail.
    pub fn headline(&self) -> String {
        if self.count > 1 {
            format!("{} ×{}", self.title, self.count)
        } else {
            self.title.clone()
        }
    }
}

/// Where a notice points. A closed set, because a surface has to know what to do with it — a
/// session opens in the transcript, a job opens in the cron pane, a path opens in the workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Link {
    /// A session's transcript.
    Session { id: String },
    /// One cron job, by name.
    Cron { job: String },
    /// A file, relative to the workspace root.
    Path { path: String },
}

impl Link {
    /// `#3212`: validate that a `Link::Path` is a safe workspace-relative path (no leading `/` or
    /// `\`, no `..` traversal component, no `:` scheme/drive prefix, and no control chars).
    pub fn is_valid_workspace_path(path: &str) -> bool {
        let trimmed = path.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('/')
            || trimmed.starts_with('\\')
            || trimmed.contains(':')
            || trimmed.chars().any(|c| c.is_control())
        {
            return false;
        }
        !std::path::Path::new(trimmed).components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
            )
        })
    }

    /// The value a surface routes on.
    pub fn target(&self) -> &str {
        match self {
            Link::Session { id } => id,
            Link::Cron { job } => job,
            Link::Path { path } => path,
        }
    }

    /// The word for what kind of place this is.
    pub fn kind_str(&self) -> &'static str {
        match self {
            Link::Session { .. } => "session",
            Link::Cron { .. } => "cron",
            Link::Path { .. } => "path",
        }
    }
}

/// The feed, in the order a person reads it.
///
/// Newest first — and an unread notice above a read one of the same severity, because a list that
/// buries the thing you have not seen under the thing you have is a list you stop scanning.
pub fn order(notices: &mut [Notice]) {
    notices.sort_by(|a, b| {
        let a_new = a.wants_attention();
        let b_new = b.wants_attention();
        b_new
            .cmp(&a_new)
            .then_with(|| b.severity.cmp(&a.severity))
            .then_with(|| b.at_ms.cmp(&a.at_ms))
            .then_with(|| a.id.cmp(&b.id))
    });
}

/// How many unread, news-worthy notices there are — the number on the dot.
pub fn unread(notices: &[Notice]) -> usize {
    notices.iter().filter(|n| n.wants_attention()).count()
}

/// Merge a batch of fresh notices into what is already stored, by id.
///
/// This is the one write path: a caller builds what it *observes* (a cron job's last outcome, a
/// turn's verdict), and this decides whether that is a new row, a raised count, or nothing at all.
/// Nothing is deleted here — a notice is history, and pruning is a surface's decision.
pub fn merge(stored: &mut Vec<Notice>, fresh: Vec<Notice>) {
    for notice in fresh {
        match stored.iter_mut().find(|n| n.id == notice.id) {
            // The same fact again. Only a *newer* occurrence counts: a producer that re-reads an
            // old run, or two producers racing, must not raise the count on a notice that has not
            // happened again.
            Some(existing) if notice.at_ms > existing.at_ms => existing.absorb(&notice),
            Some(_) => {}
            None => stored.push(notice),
        }
    }
    order(stored);
}

/// A notice for a turn whose ending is worth flagging, or `None` for one that answered.
///
/// `#2701` records how every turn ended in `sessions.last_verdict`, and `is_news` keeps an
/// answered turn from drawing a marker — the same rule decides here whether the ending is a notice
/// at all. An answered turn is the ordinary case and would be one row per turn, which is the one
/// place this deliberately differs from a cron run: a job writes one record per *fire* and you
/// asked for those, a session writes one per *turn* and you did not. The id is per session and
/// per kind: a session that dies mid-tool twice is one notice with `×2`, and a session that later
/// answers normally does not retract the notice it earned.
pub fn from_verdict(
    session_id: &str,
    label: &str,
    verdict: &crate::verdict::TurnVerdict,
) -> Option<Notice> {
    if !verdict.kind.is_news() {
        return None;
    }
    let severity = match verdict.kind {
        crate::verdict::Kind::Interrupted | crate::verdict::Kind::Failed => Severity::Bad,
        crate::verdict::Kind::Budget | crate::verdict::Kind::Stopped => Severity::Warn,
        // `#3015`: a turn cut off at its own wall clock is a warning in the same way a turn cut
        // off at its iteration cap is — work is left, nothing is broken.
        crate::verdict::Kind::TimedOut => Severity::Warn,
        // `is_news` already excluded it; this arm keeps the match total without a panic.
        crate::verdict::Kind::Answered | crate::verdict::Kind::Cancelled => return None,
    };
    let title = format!("{}: {}", verdict.kind.as_str(), label);
    let body = match &verdict.note {
        Some(note) if !note.is_empty() => format!("{} — {note}", verdict.kind.sentence()),
        _ => verdict.kind.sentence().to_string(),
    };
    Some(
        Notice::new(
            format!("turn:{session_id}:{}", verdict.kind.as_str()),
            severity,
            SOURCE_TURN,
            title,
            verdict.at_ms,
        )
        .with_body(body)
        .with_link(Link::Session {
            id: session_id.to_string(),
        }),
    )
}

/// The severity a cron outcome earns: `ok` is the ordinary case, anything else is a job that did
/// not do what it was for.
pub fn cron_severity(outcome: &str) -> Severity {
    match outcome {
        "ok" | "fired" => Severity::Info,
        _ => Severity::Bad,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verdict::{Ended, TurnVerdict};

    fn n(id: &str, sev: Severity, at_ms: u64) -> Notice {
        Notice::new(id, sev, SOURCE_CRON, format!("job {id} failed"), at_ms)
    }

    /// The badge is "not seen yet", never "how bad is it". A finished job counts exactly as a
    /// failed one does: `ok` is stored unread like everything else, so reading the feed can bring
    /// the count to zero. Severity only decides how loudly the row is coloured.
    #[test]
    fn a_notice_wants_attention_until_it_is_acknowledged_whatever_its_severity() {
        let info = n("a", Severity::Info, 1);
        assert!(info.wants_attention(), "an unread record is still unread");
        let bad = n("b", Severity::Bad, 1);
        assert!(bad.wants_attention());
        let mut read = bad.clone();
        read.ack_ms = Some(5);
        assert!(!read.wants_attention(), "acknowledged is not asking again");
        assert_eq!(unread(&[info, bad, read]), 2);
    }

    #[test]
    fn the_same_fact_twice_is_one_notice_with_a_count() {
        let mut stored = vec![n("job-a", Severity::Bad, 1_000)];
        merge(&mut stored, vec![n("job-a", Severity::Bad, 2_000)]);
        assert_eq!(stored.len(), 1, "one id is one notice");
        assert_eq!(stored[0].count, 2);
        assert_eq!(
            stored[0].at_ms, 2_000,
            "the newest occurrence wins the moment"
        );
    }

    #[test]
    fn an_older_occurrence_does_not_raise_the_count() {
        // A producer that re-reads a run it already reported must not inflate the counter.
        let mut stored = vec![n("job-a", Severity::Bad, 2_000)];
        merge(&mut stored, vec![n("job-a", Severity::Bad, 1_000)]);
        assert_eq!(stored[0].count, 1);
        assert_eq!(stored[0].at_ms, 2_000);
    }

    #[test]
    fn a_notice_raised_again_after_being_read_is_unread_again() {
        let mut stored = vec![n("job-a", Severity::Bad, 1_000)];
        stored[0].ack_ms = Some(1_500);
        merge(&mut stored, vec![n("job-a", Severity::Bad, 2_000)]);
        assert_eq!(
            stored[0].ack_ms, None,
            "the reader dismissed the old fact, not this one"
        );
        assert_eq!(unread(&stored), 1);
    }

    #[test]
    fn a_raised_count_reaches_the_headline() {
        let mut stored = vec![n("job-a", Severity::Bad, 1_000)];
        merge(&mut stored, vec![n("job-a", Severity::Bad, 2_000)]);
        assert_eq!(stored[0].headline(), "job job-a failed ×2");
        assert_eq!(n("job-a", Severity::Bad, 1).headline(), "job job-a failed");
    }

    /// Two rules, in this order: what nobody has read yet comes first, and within each group the
    /// louder row is above the quieter one. Unread is the headline rule — an unread finished job
    /// outranks a failed job you already acknowledged, because the one asks something of you and
    /// the other does not.
    #[test]
    fn the_feed_puts_unread_above_read_and_bad_above_info() {
        let mut fresh = n("read-bad", Severity::Bad, 9_000);
        fresh.ack_ms = Some(9_500);
        let mut feed = vec![
            fresh,
            n("info", Severity::Info, 8_000),
            n("new-warn", Severity::Warn, 1_000),
        ];
        order(&mut feed);
        let ids: Vec<&str> = feed.iter().map(|x| x.id.as_str()).collect();
        assert_eq!(ids, ["new-warn", "info", "read-bad"]);
    }

    #[test]
    fn an_answered_turn_is_not_a_notice() {
        let v = TurnVerdict::of(Ended::Answered, 1_000, None, None);
        assert!(from_verdict("s1", "a chat", &v).is_none());
        assert_eq!(unread(&[]), 0);
    }

    #[test]
    fn an_interrupted_turn_is_a_bad_notice_pointing_at_its_session() {
        // The dropped-stream shape: the model asked for a tool and the turn ended holding it.
        let mut asking = crate::message::Message::assistant("");
        asking.tool_calls.push(crate::message::ToolCall {
            id: "c1".into(),
            kind: "function".into(),
            function: crate::message::FunctionCall {
                name: "shell".into(),
                arguments: "{}".into(),
            },
        });
        let v = TurnVerdict::of(Ended::Cancelled, 2_000, Some(&asking), None);
        assert_eq!(v.kind, crate::verdict::Kind::Interrupted);
        let notice = from_verdict("s1", "a chat", &v).unwrap();
        assert_eq!(notice.severity, Severity::Bad);
        assert_eq!(notice.link, Some(Link::Session { id: "s1".into() }));
        assert_eq!(notice.title, "interrupted: a chat");
        assert!(notice.body.contains("never ran"), "{}", notice.body);
    }

    #[test]
    fn a_budget_or_hook_stop_is_a_warning_not_a_failure() {
        let budget = TurnVerdict::of(Ended::BudgetReached, 2_000, None, None);
        assert_eq!(
            from_verdict("s", "x", &budget).unwrap().severity,
            Severity::Warn
        );
        let stopped = TurnVerdict::of(Ended::Stopped, 2_000, None, Some("stalled".into()));
        let notice = from_verdict("s", "x", &stopped).unwrap();
        assert_eq!(notice.severity, Severity::Warn);
        assert!(notice.body.contains("stalled"), "{}", notice.body);
    }

    #[test]
    fn a_cancelled_between_steps_is_not_a_notice_though_the_verdict_is_news() {
        // `Kind::Cancelled` draws `stopped` in the row and is news there, but a Stop a person
        // pressed themselves is not something to be told about.
        let v = TurnVerdict::of(Ended::Cancelled, 2_000, None, None);
        assert_eq!(v.kind, crate::verdict::Kind::Cancelled);
        assert!(v.kind.is_news());
        assert!(from_verdict("s", "x", &v).is_none());
    }

    /// `#2853`: the module doc promises "at most one sentence of `body`", and `with_body` stored
    /// whatever it was handed. A turn's `verdict.note` is a whole error message — newlines and all
    /// — and a notice goes to every front, so an unbounded body was a page of text in the
    /// dashboard, `eclipse notices` and an Android notification.
    #[test]
    fn a_verdict_note_with_newlines_and_pages_of_text_becomes_one_bounded_line() {
        let long = format!(
            "the tool died:\n{}\nand the tail",
            "a great deal of output ".repeat(40)
        );
        let v = TurnVerdict::of(Ended::Stopped, 2_000, None, Some(long.clone()));
        let notice = from_verdict("s", "x", &v).unwrap();
        assert!(
            !notice.body.contains('\n'),
            "the body is one line: {:?}",
            notice.body
        );
        assert!(
            notice.body.chars().count() <= BODY_CAP,
            "and at most {} characters: {} chars",
            BODY_CAP,
            notice.body.chars().count()
        );
        assert!(
            notice.body.contains("the tool died:"),
            "and it still says what happened: {}",
            notice.body
        );
        assert!(
            notice.body.ends_with('…'),
            "the cut is announced, not silent: {}",
            notice.body
        );

        // The other side: a short body is left whole, and `with_body` is the one place that
        // enforces the rule, whoever calls it.
        let short = Notice::new("cron:j", Severity::Bad, SOURCE_CRON, "job failed", 1)
            .with_body("one sentence here");
        assert_eq!(short.body, "one sentence here");
        let bounded = Notice::new("cron:j", Severity::Bad, SOURCE_CRON, "job failed", 1)
            .with_body("line one\nline two");
        assert_eq!(
            bounded.body, "line one line two",
            "a newline is flattened, not kept"
        );
    }

    #[test]
    fn a_cron_outcome_reads_as_record_or_alarm() {
        assert_eq!(cron_severity("ok"), Severity::Info);
        assert_eq!(cron_severity("fired"), Severity::Info);
        assert_eq!(cron_severity("failed"), Severity::Bad);
        assert_eq!(cron_severity("fired, failed"), Severity::Bad);
    }

    #[test]
    fn a_notice_round_trips_through_json() {
        let notice = n("job-a", Severity::Bad, 1_000)
            .with_body("exit 1")
            .with_link(Link::Cron {
                job: "job-a".into(),
            });
        let json = serde_json::to_string(&notice).unwrap();
        let back: Notice = serde_json::from_str(&json).unwrap();
        assert_eq!(back, notice);
        assert!(json.contains("\"severity\":\"bad\""), "{json}");
        assert!(json.contains("\"kind\":\"cron\""), "{json}");
    }

    #[test]
    fn a_hand_written_row_with_no_count_reads_as_one_not_as_a_zero() {
        // A row written before `count` existed, or by hand, is one occurrence.
        let back: Notice = serde_json::from_str(
            r#"{"id":"a","severity":"warn","source":"x","title":"t","at_ms":5}"#,
        )
        .unwrap();
        assert_eq!(back.count, 1);
        assert_eq!(back.ack_ms, None);
        assert_eq!(back.headline(), "t");
    }

    #[test]
    fn title_and_body_are_normalized_and_invalid_path_links_rejected() {
        let long_title = format!("line1\nline2 {}", "x".repeat(200));
        let notice = Notice::new("id", Severity::Warn, "p", long_title, 1);
        assert!(!notice.title.contains('\n'));
        assert!(notice.title.chars().count() <= TITLE_CAP);

        let raw = serde_json::json!({
            "id": "n1",
            "severity": "info",
            "source": "plugin",
            "title": "hello\nworld",
            "body": format!("a\nb {}", "z".repeat(400)),
            "at_ms": 10
        });
        let de: Notice = serde_json::from_value(raw).unwrap();
        assert_eq!(de.title, "hello world");
        assert!(!de.body.contains('\n'));
        assert!(de.body.chars().count() <= BODY_CAP);

        for bad in ["javascript:alert(1)", "../../etc/passwd", "/etc/passwd"] {
            let n = Notice::new("id", Severity::Info, "p", "t", 1)
                .with_link(Link::Path { path: bad.into() });
            assert!(n.link.is_none(), "with_link must reject {bad:?}");
            let bad_json = serde_json::json!({
                "id": "n1",
                "severity": "info",
                "source": "plugin",
                "title": "t",
                "link": {"kind": "path", "path": bad},
                "at_ms": 10
            });
            assert!(
                serde_json::from_value::<Notice>(bad_json).is_err(),
                "Deserialize must reject {bad:?}"
            );
        }
        let ok_link = Notice::new("id", Severity::Info, "p", "t", 1).with_link(Link::Path {
            path: "docs/README.md".into(),
        });
        assert!(ok_link.link.is_some());
    }
}
