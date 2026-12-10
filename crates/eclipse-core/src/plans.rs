//! `#657`: the plan a session keeps — the steps, their order, and which one is being done.
//!
//! On a job with eight steps there was no list. The steps existed as sentences in the transcript,
//! and compaction's job was to guess which of them still mattered: `THREAD_WORDS` harvested lines
//! containing "todo" or "still need" into *Open Threads*, and the order was rebuilt from the last
//! few messages each turn. What was lost is exactly what a plan is for — the order, and the one
//! step currently being done.
//!
//! A plan is not `/tasks` (a background run is a process) and not `/goal` (one standing objective,
//! judged per turn, *what* is being achieved rather than *in what order*). A session can hold all
//! three: the goal is the release, the plan is the eight issues before it, a task is a run.
//!
//! This module is the words and the arithmetic; the rows are `session.rs` (two tables, foreign-keyed
//! to the session so deleting a session deletes its plan) and the tool is `tools_plan.rs`. Nothing
//! here knows what a terminal or a browser is, so the rules a surface would otherwise each have to
//! re-invent — one `in_progress`, order is priority, what a merge means — are testable here.

use serde::{Deserialize, Serialize};

/// Where one step stands.
///
/// Four, not three: `Cancelled` is not `Done`, and a list that cannot say "this was dropped" makes
/// a model silently drop it instead, which is the loss the whole table exists to prevent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Pending,
    InProgress,
    Done,
    Cancelled,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "in_progress",
            Self::Done => "done",
            Self::Cancelled => "cancelled",
        }
    }

    /// The word from the tool's own vocabulary. `in_progress` also accepts the two spellings a
    /// model reaches for first, because refusing them teaches it to retry rather than to write.
    pub fn parse(word: &str) -> Option<Self> {
        match word.trim().to_ascii_lowercase().as_str() {
            "pending" | "todo" => Some(Self::Pending),
            "in_progress" | "in-progress" | "inprogress" | "doing" | "active" => {
                Some(Self::InProgress)
            }
            "done" | "completed" | "complete" => Some(Self::Done),
            "cancelled" | "canceled" | "dropped" | "skipped" => Some(Self::Cancelled),
            _ => None,
        }
    }

    /// `[ ]`, `[▸]`, `[x]`, `[-]` — one column, so a list reads down the left edge.
    pub fn mark(self) -> &'static str {
        match self {
            Self::Pending => "[ ]",
            Self::InProgress => "[~]",
            Self::Done => "[x]",
            Self::Cancelled => "[-]",
        }
    }

    /// Finished, one way or the other: not worth a line in a handoff.
    pub fn is_finished(self) -> bool {
        matches!(self, Self::Done | Self::Cancelled)
    }
}

/// One step.
///
/// `id` is the model's own word for the step and is what a merge patches by, so it is required and
/// has to be unique: an id invented on its behalf would make the next merge unpredictable.
/// `parent` groups steps into a phase — the phase is an item too, so a nested list needs no second
/// shape.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    pub id: String,
    pub content: String,
    pub status: Status,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
}

impl Item {
    pub fn new(id: &str, content: &str, status: Status) -> Self {
        Self {
            id: id.to_string(),
            content: content.to_string(),
            status,
            parent: None,
        }
    }

    /// The id as a line reads it. An all-digit id is an issue number, so it is shown with the `#`
    /// a person would type; anything else is shown as written.
    pub fn label(&self) -> String {
        if !self.id.is_empty() && self.id.chars().all(|c| c.is_ascii_digit()) {
            format!("#{}", self.id)
        } else {
            self.id.clone()
        }
    }
}

/// A whole plan: the steps in priority order, and the revision the store is at.
///
/// The revision is what keeps two surfaces honest. The dashboard polls and the terminal takes a
/// live frame, so both can be looking at a snapshot; a client that applied a stale one can tell,
/// which is the sort of disagreement nobody notices until they act on it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    pub revision: u64,
    pub items: Vec<Item>,
}

/// The four numbers a result carries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub pending: usize,
    pub in_progress: usize,
    pub done: usize,
    pub cancelled: usize,
}

impl Plan {
    pub fn new(items: Vec<Item>) -> Self {
        Self { revision: 0, items }
    }

    pub fn counts(&self) -> Counts {
        let mut counts = Counts::default();
        for item in &self.items {
            match item.status {
                Status::Pending => counts.pending += 1,
                Status::InProgress => counts.in_progress += 1,
                Status::Done => counts.done += 1,
                Status::Cancelled => counts.cancelled += 1,
            }
        }
        counts
    }

    /// The steps still worth showing, in order. Finished ones are left out of a handoff and out of
    /// the "what is left" count, for the reason Hermes leaves them out of its todo injection: a
    /// finished step in the handoff invites the model to do it again.
    pub fn active(&self) -> impl Iterator<Item = &Item> {
        self.items.iter().filter(|i| !i.status.is_finished())
    }

    /// Whether the plan asks nothing more of anyone — every step done or cancelled, or no steps at
    /// all.
    ///
    /// `#1337`: this is what a surface asks before drawing a plan, not `items.is_empty()`. A plan
    /// whose last step is `done` still has items, so the panel above the composer kept a bare
    /// `plan 5/5` line — a header with no rows under it — for the rest of the session's life. The
    /// record of what was done is `/plan all` and the transcript; a read-out says what is left.
    pub fn is_finished(&self) -> bool {
        self.active().next().is_none()
    }

    /// The one step being done, if one is marked.
    pub fn current(&self) -> Option<&Item> {
        self.items.iter().find(|i| i.status == Status::InProgress)
    }

    /// `3/8` — finished out of total, which is what a status line reads as.
    pub fn progress(&self) -> (usize, usize) {
        let finished = self.items.iter().filter(|i| i.status.is_finished()).count();
        (finished, self.items.len())
    }

    /// The one line every surface shows: `plan 3/8 · next #550`.
    ///
    /// One function, three surfaces — the REPL's status line, the full-screen panel and the
    /// dashboard's panel are all this string, so a step cannot be "in progress" on one screen and
    /// "pending" on another. `next` is the step being done when one is, and the first step still
    /// to do otherwise.
    pub fn summary(&self) -> String {
        let (finished, total) = self.progress();
        let mut out = format!("plan {finished}/{total}");
        if let Some(next) = self.current().or_else(|| self.active().next()) {
            out.push_str(" · next ");
            out.push_str(&next.label());
        }
        out
    }

    /// The list as `/plan` prints it: the summary, then one line per step.
    ///
    /// `all` includes the finished steps, which are otherwise left out with a count — the same
    /// rule the handoff follows, for the same reason, and the count is what makes the omission
    /// honest rather than silent.
    pub fn render_text(&self, all: bool) -> String {
        let mut out = self.summary();
        out.push('\n');
        let shown: Vec<&Item> = if all {
            self.items.iter().collect()
        } else {
            self.active().collect()
        };
        if shown.is_empty() {
            out.push_str("(no steps)\n");
        }
        for item in &shown {
            out.push_str(&format!(
                "{} {:<6} {}\n",
                item.status.mark(),
                item.label(),
                item.content
            ));
        }
        let hidden = self.items.len() - shown.len();
        if hidden > 0 {
            out.push_str(&format!(
                "({hidden} finished step(s) left out; `/plan --all` shows them)\n"
            ));
        }
        out.push_str(&format!("revision {}", self.revision));
        out
    }
}

/// What is wrong with a list the model wrote, if anything.
///
/// Every answer names the item by its one-based position *and* its id, because the model wrote both
/// and a sentence it can act on is a retry that works. An empty list is not an error: clearing a
/// plan is a legitimate thing to do.
pub fn validate(items: &[Item]) -> Result<(), String> {
    for (index, item) in items.iter().enumerate() {
        let position = index + 1;
        if item.id.trim().is_empty() {
            return Err(format!(
                "item {position} has no `id`; give each step a short unique id, because a merge \
                 patches by id"
            ));
        }
        if item.content.trim().is_empty() {
            return Err(format!(
                "item {position} (`{}`) has no `content`; a step with nothing to do cannot be \
                 done or dropped",
                item.id
            ));
        }
        if let Some(earlier) = items[..index].iter().position(|i| i.id == item.id) {
            return Err(format!(
                "items {} and {position} share the id `{}`; an id has to name one step",
                earlier + 1,
                item.id
            ));
        }
    }
    Ok(())
}

/// Patch an existing list by id: what the model names is replaced in place, what is new is
/// appended, and what it does not mention stays.
///
/// In place, because position *is* priority: a model that marks step 5 done must not thereby move
/// it to the end and reorder the work it has not done yet. That is the difference between this and
/// a write that replaces the whole list, which is what a caller that passes no `merge` asks for.
pub fn merge(existing: &[Item], incoming: &[Item]) -> Vec<Item> {
    let mut out = existing.to_vec();
    for item in incoming {
        match out.iter_mut().find(|e| e.id == item.id) {
            // The status and the words are what a merge is for; the parent goes with them. The
            // position stays where it was.
            Some(existing) => {
                existing.content = item.content.clone();
                existing.status = item.status;
                existing.parent = item.parent.clone();
            }
            None => out.push(item.clone()),
        }
    }
    out
}

/// Keep at most one step `in_progress`, the first in list order, and demote the rest to `pending`.
///
/// Normalised rather than refused: two steps in progress is a model being helpful, and an error
/// teaches it to retry the same write. Demoting keeps the list honest and says which ids changed,
/// so the model is not surprised by a status it did not write.
pub fn one_in_progress(items: &mut [Item]) -> Vec<String> {
    let mut seen = false;
    let mut demoted = Vec::new();
    for item in items.iter_mut() {
        if item.status != Status::InProgress {
            continue;
        }
        if seen {
            item.status = Status::Pending;
            demoted.push(item.id.clone());
        } else {
            seen = true;
        }
    }
    demoted
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str, status: Status) -> Item {
        Item::new(id, &format!("step {id}"), status)
    }

    #[test]
    fn a_merge_patches_in_place_and_appends_what_is_new() {
        let existing = vec![
            item("a", Status::Pending),
            item("b", Status::Pending),
            item("c", Status::Pending),
        ];
        let mut done = item("b", Status::Done);
        done.content = "step b, finished".to_string();
        let out = merge(&existing, &[done, item("d", Status::Pending)]);

        assert_eq!(
            out.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(),
            ["a", "b", "c", "d"],
            "b is still second: a merge does not reorder the work that is left"
        );
        assert_eq!(out[1].status, Status::Done);
        assert_eq!(out[1].content, "step b, finished");
        assert_eq!(out[0].status, Status::Pending, "an unmentioned step stays");
    }

    #[test]
    fn a_merge_keeps_what_it_does_not_mention() {
        let existing = vec![item("a", Status::Done), item("b", Status::Pending)];
        let out = merge(&existing, &[]);
        assert_eq!(out, existing);
    }

    #[test]
    fn one_in_progress_keeps_the_first_and_names_what_it_demoted() {
        let mut items = vec![
            item("a", Status::InProgress),
            item("b", Status::InProgress),
            item("c", Status::InProgress),
            item("d", Status::Pending),
        ];
        let demoted = one_in_progress(&mut items);
        assert_eq!(demoted, ["b", "c"]);
        assert_eq!(items[0].status, Status::InProgress);
        assert_eq!(items[1].status, Status::Pending);
        assert_eq!(items[2].status, Status::Pending);
        assert_eq!(items[3].status, Status::Pending);
    }

    #[test]
    fn one_in_progress_leaves_a_single_marked_step_alone() {
        let mut items = vec![item("a", Status::Pending), item("b", Status::InProgress)];
        assert!(one_in_progress(&mut items).is_empty());
        assert_eq!(items[1].status, Status::InProgress);
    }

    #[test]
    fn counts_and_progress_are_the_four_numbers_and_finished_over_total() {
        let plan = Plan::new(vec![
            item("a", Status::Done),
            item("b", Status::InProgress),
            item("c", Status::Pending),
            item("d", Status::Cancelled),
            item("e", Status::Pending),
        ]);
        assert_eq!(
            plan.counts(),
            Counts {
                pending: 2,
                in_progress: 1,
                done: 1,
                cancelled: 1,
            }
        );
        assert_eq!(plan.progress(), (2, 5));
        assert_eq!(plan.current().map(|i| i.id.as_str()), Some("b"));
        assert_eq!(
            plan.active().map(|i| i.id.as_str()).collect::<Vec<_>>(),
            ["b", "c", "e"],
            "a handoff carries what is left, in order"
        );
    }

    #[test]
    fn validation_names_the_item_that_is_wrong() {
        assert_eq!(
            validate(&[
                item("a", Status::Pending),
                Item::new("b", "  ", Status::Pending)
            ])
            .unwrap_err(),
            "item 2 (`b`) has no `content`; a step with nothing to do cannot be done or dropped"
        );
        assert_eq!(
            validate(&[
                item("a", Status::Pending),
                Item::new("", "x", Status::Pending)
            ])
            .unwrap_err(),
            "item 2 has no `id`; give each step a short unique id, because a merge patches by id"
        );
        assert_eq!(
            validate(&[
                item("a", Status::Pending),
                item("b", Status::Pending),
                item("a", Status::Pending)
            ])
            .unwrap_err(),
            "items 1 and 3 share the id `a`; an id has to name one step"
        );
        assert!(validate(&[]).is_ok(), "clearing a plan is legitimate");
    }

    #[test]
    fn a_status_round_trips_and_accepts_the_spellings_a_model_writes() {
        for status in [
            Status::Pending,
            Status::InProgress,
            Status::Done,
            Status::Cancelled,
        ] {
            assert_eq!(Status::parse(status.as_str()), Some(status));
        }
        assert_eq!(Status::parse("in-progress"), Some(Status::InProgress));
        assert_eq!(Status::parse("Doing"), Some(Status::InProgress));
        assert_eq!(Status::parse("completed"), Some(Status::Done));
        assert_eq!(Status::parse("nonsense"), None);
    }

    #[test]
    fn a_parent_groups_steps_without_a_second_shape() {
        let mut phase = Item::new("p1", "The writer cluster", Status::InProgress);
        phase.parent = None;
        let mut step = Item::new("s1", "#535 array header", Status::Pending);
        step.parent = Some("p1".to_string());
        let plan = Plan::new(vec![phase, step]);
        let nested: Vec<&Item> = plan
            .items
            .iter()
            .filter(|i| i.parent.as_deref() == Some("p1"))
            .collect();
        assert_eq!(nested.len(), 1);
        assert_eq!(nested[0].id, "s1");
    }

    /// The one line every surface shows. `next` is the step being done when one is, and the first
    /// step still to do when none is — the two answers a person actually asks the line for.
    #[test]
    fn the_summary_names_the_progress_and_the_step_to_do_next() {
        let plan = Plan {
            revision: 3,
            items: vec![
                item("550", Status::Done),
                Item::new("551", "#551 the writer", Status::InProgress),
                item("552", Status::Pending),
            ],
        };
        assert_eq!(plan.summary(), "plan 1/3 · next #551");

        // Nothing in progress: the first step still to do is the next one.
        let mut waiting = plan.clone();
        waiting.items[1].status = Status::Pending;
        assert_eq!(waiting.summary(), "plan 1/3 · next #551");

        // Finished: the two numbers and nothing invented.
        let done = Plan {
            revision: 4,
            items: vec![item("a", Status::Done)],
        };
        assert_eq!(done.summary(), "plan 1/1");
        assert_eq!(Plan::default().summary(), "plan 0/0");
    }

    /// An all-digit id is an issue number, so it is shown with the `#` a person would type; an id
    /// the model made up is shown as written.
    #[test]
    fn an_id_reads_as_itself_unless_it_is_a_number() {
        assert_eq!(Item::new("550", "x", Status::Pending).label(), "#550");
        assert_eq!(Item::new("tests", "x", Status::Pending).label(), "tests");
        assert_eq!(Item::new("#550", "x", Status::Pending).label(), "#550");
        assert_eq!(Item::new("", "x", Status::Pending).label(), "");
    }

    /// `/plan` prints the active steps and says how many it left out; `/plan --all` prints them
    /// all. The omission is counted, never silent — the same rule the handoff follows.
    #[test]
    fn the_printed_list_leaves_finished_steps_out_until_asked() {
        let plan = Plan {
            revision: 7,
            items: vec![
                item("550", Status::Done),
                Item::new("#551", "#551 the writer", Status::InProgress),
                item("552", Status::Cancelled),
                item("553", Status::Pending),
            ],
        };
        let short = plan.render_text(false);
        assert!(short.starts_with("plan 2/4 · next #551"), "{short}");
        assert!(short.contains("[~] #551"), "{short}");
        assert!(short.contains("#551 the writer"), "{short}");
        assert!(short.contains("[ ] #553"), "{short}");
        assert!(
            !short.contains("#550"),
            "a finished step is not listed: {short}"
        );
        assert!(
            short.contains("(2 finished step(s) left out; `/plan --all` shows them)"),
            "{short}"
        );
        assert!(short.ends_with("revision 7"), "{short}");

        let all = plan.render_text(true);
        assert!(all.contains("[x] #550"), "{all}");
        assert!(all.contains("[-] #552"), "{all}");
        assert!(!all.contains("left out"), "{all}");

        // An empty plan is a sentence, not a blank screen.
        assert!(Plan::default().render_text(false).contains("(no steps)"));
    }
}
