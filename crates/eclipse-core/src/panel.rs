//! The region above the composer: one stack of five sections (`#723`, `#1166`).
//!
//! `#657` put the plan there and gave it the rule that makes it a read-out rather than a second
//! transcript. Everything else a run is doing — the background runs, the flare runs, the words
//! typed while it works, the children it delegated — lived in places a person had to go and look.
//! This module is the one place that says what those five sections are, in what order they appear,
//! what a header says, how much of the stack a frame can hold, and which row a front can stop;
//! both fronts draw from it, so the terminal and the page cannot disagree about a count or invent a
//! second spelling for a state.
//!
//! Four rules hold the shape together:
//!
//! - **The order is fixed** — plan, background, flares, queued, delegates. Not by recency: a panel
//!   that reorders itself is a panel nobody learns to read, and the plan is already laid out
//!   absolutely.
//! - **An empty section draws nothing.** A session with no plan, an install that has never used
//!   `/bg`, a run that delegated nothing: none of them gains a line.
//! - **One budget for the stack, never one per section.** A section gives up its rows before it
//!   gives up its header, and a stack that still does not fit says `+N more in /activity`.
//! - **A row can name what would stop it.** Fired work — a background run, a flare run — carries
//!   the id a front posts its stop control with, so cancelling what you fired is one gesture on the
//!   row rather than a tab in one front and a command in the other (`#1166`).
//!
//! One budget for the stack is also why the fifth section is cheap: an idle install pays nothing
//! for it, because a section with no rows draws no line at all.

use crate::plans::Plan;
use crate::session::FlareRunRow;
use crate::tasks::Row as Task;
use crate::tools_delegate::ChildRun;

/// How many plan steps a section lists before the count takes over. The full list is what `/plan`
/// is for; two or three lines of list is a panel, not a second transcript.
pub const PLAN_ROWS: usize = 3;

/// The five sections, in the one order they are drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Plan,
    Background,
    /// `#1166`: the flare runs — fired work that is not a background task and has no session of
    /// its own, so it had no home in this region until it became a section like any other.
    Flare,
    Queued,
    Delegates,
}

/// The stack, in order. Every front iterates this and nothing else, so a fifth section would be a
/// change here rather than in two drawing routines that could disagree.
///
/// The flare section sits beside the background one because both are fired work: a person asking
/// "what did I set going" reads them together, and the queued words and the children belong after
/// them, where they always were.
pub const ORDER: [Kind; 5] = [
    Kind::Plan,
    Kind::Background,
    Kind::Flare,
    Kind::Queued,
    Kind::Delegates,
];

impl Kind {
    /// The word the header carries and that `/activity` accepts. Lower case, one word, the same
    /// word in the interface and in the page.
    pub fn word(self) -> &'static str {
        match self {
            Kind::Plan => "plan",
            Kind::Background => "background",
            Kind::Flare => "flares",
            Kind::Queued => "queued",
            Kind::Delegates => "delegates",
        }
    }

    /// The section a word names, for `/activity <section>`.
    pub fn parse(word: &str) -> Option<Kind> {
        ORDER.into_iter().find(|k| k.word() == word.trim())
    }

    /// Where the section sits in [`ORDER`],which is also where a front keeps its collapse state.
    pub fn index(self) -> usize {
        match self {
            Kind::Plan => 0,
            Kind::Background => 1,
            Kind::Flare => 2,
            Kind::Queued => 3,
            Kind::Delegates => 4,
        }
    }
}

/// One row of a section, as columns rather than a formatted line: a terminal pads them and the
/// page joins them with a separator, and neither has to re-parse a string to find out which cell
/// is which.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PanelRow {
    pub cells: Vec<String>,
    /// The session this row opens, when it names one — a background run's session, a child's.
    /// `None` for a row that is only text.
    pub session: Option<String>,
    /// `#1166`: the flare run this row can be cancelled, when it names one. A run is not a
    /// session — its children are — so this is the id the front posts to, not something `enter`
    /// opens.
    pub run: Option<String>,
    /// Whether this row is the reason its section opened itself: a task that `died` or `failed`,
    /// a child that `failed`.
    pub bad: bool,
    /// The one row the eye should land on — the step being done. A hint for the front's colour,
    /// not a second state.
    pub current: bool,
}

impl PanelRow {
    fn text(cells: Vec<String>) -> Self {
        Self {
            cells,
            session: None,
            run: None,
            bad: false,
            current: false,
        }
    }

    /// What would stop this row's work, if it is the kind of work a front can stop (`#1166`). The
    /// section it belongs to is what says how the id is spent — see [`Section::stop_of`], which is
    /// the reader both fronts go through.
    pub fn stoppable(&self) -> Option<&str> {
        self.run.as_deref().or(self.session.as_deref())
    }

    /// The row as one line, for surfaces with no columns of their own: the page's rows and the
    /// tests that read a frame.
    pub fn line(&self) -> String {
        self.cells.join("  ")
    }
}

/// One section, built from what already exists. `rows` is the whole section — how many of them
/// fit is [`stack`]'s decision, not this one's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    pub kind: Kind,
    /// The one line the section costs when it is collapsed: the count and the worst state, in the
    /// words the surfaces already use.
    pub header: String,
    pub rows: Vec<PanelRow>,
    /// Whether the section has news that opens it without a keystroke: a task that died, a child
    /// that failed, a message still waiting to be read. The plan never has news — it is open at
    /// rest, which is what `#657` built it for.
    pub news: bool,
}

impl Section {
    pub fn has_news(&self) -> bool {
        self.news
    }

    /// `#1166`: what would stop this row, when the section is one whose rows are stoppable fired
    /// work. The id is what a front spends — the page posts it to `POST /api/flares/<run>/cancel`
    /// or `POST /api/tasks/<session>/kill` depending on `kind`, and the terminal's `/cancel` takes
    /// either. One reader, so the page and the command line cannot disagree about which run a row
    /// is talking about, and a section that cannot be stopped (the plan, the queued words, the
    /// children) never grows a control that would do nothing.
    pub fn stop_of<'r>(&self, row: &'r PanelRow) -> Option<&'r str> {
        // Only a row that is still going can be stopped: `current` is the registry's `alive` for a
        // background run and "the ledger says running" for a flare run, so a task that died and a
        // run that finished are read-outs, not controls.
        if !row.current {
            return None;
        }
        match self.kind {
            Kind::Flare => row.run.as_deref(),
            Kind::Background => row.session.as_deref(),
            Kind::Plan | Kind::Queued | Kind::Delegates => None,
        }
    }
}

/// The five counts a session's panel carries, computed once for both fronts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Counts {
    /// `(finished, total)` — the plan's own two numbers, which its header prints as `3/8`.
    pub plan: (usize, usize),
    pub background: usize,
    pub queued: usize,
    pub delegates: usize,
    /// `#1166`: the flare runs the ledger is holding, at the same limit the section was built from.
    pub flares: usize,
}

/// The plan, as a section: its summary, then the steps still to do.
///
/// The words are `Plan::summary`'s and `Item`'s, the same strings `/plan` and the dashboard already
/// print, so no surface can name a different step as the one in progress.
pub fn plan_section(plan: Option<&Plan>, limit: Option<usize>) -> Option<Section> {
    let plan = plan?;
    // `#1337`: a plan with nothing left to do is not a section. `items.is_empty()` used to be the
    // whole test, so a plan whose every step was `done` still drew — a header reading `plan 5/5`
    // with no rows under it, above the composer, for the rest of the session. An empty plan already
    // drew nothing and a finished one is the same fact from the reader's side: nothing is left.
    if plan.is_finished() {
        return None;
    }
    let shown = limit.unwrap_or(usize::MAX);
    let mut rows: Vec<PanelRow> = plan
        .active()
        .take(shown)
        .map(|item| {
            let mut row = PanelRow::text(vec![
                item.status.mark().to_string(),
                format!("{} {}", item.label(), item.content),
            ]);
            row.current = item.status == crate::plans::Status::InProgress;
            row
        })
        .collect();
    let hidden = plan.active().count().saturating_sub(shown);
    if hidden > 0 {
        rows.push(PanelRow::text(vec![format!(
            "+{hidden} more step(s) · /plan lists them"
        )]));
    }
    Some(Section {
        kind: Kind::Plan,
        header: plan.summary(),
        rows,
        news: false,
    })
}

/// The background runs, as a section: what the registry says, in `tasks::State`'s own words.
///
/// The header counts by state rather than listing a total, because "3 running · 1 died" is the
/// question a background run makes a person ask. `died` is derived by the registry (a file that
/// says it is running whose process is gone), so it is the one state a read-out is the only place
/// to see.
pub fn background_section(tasks: &[Task]) -> Option<Section> {
    if tasks.is_empty() {
        return None;
    }
    let mut header = format!("background · {}", tasks.len());
    for state in [
        "starting", "running", "waiting", "done", "failed", "stopped", "died",
    ] {
        let n = tasks.iter().filter(|t| t.state == state).count();
        if n > 0 {
            header.push_str(&format!(" · {n} {state}"));
        }
    }
    let rows: Vec<PanelRow> = tasks
        .iter()
        .map(|t| {
            let mut row = PanelRow {
                cells: vec![
                    t.session.clone(),
                    t.state.to_string(),
                    t.age.clone(),
                    t.last.clone(),
                ],
                session: Some(t.session.clone()),
                run: None,
                bad: t.state == "died" || t.state == "failed",
                current: t.alive,
            };
            if row.bad {
                // The one row the section opened itself for has to be nameable: its last words
                // are often why it ended, and the row is the line a person reads.
                if !t.detail.is_empty() {
                    row.cells.push(t.detail.clone());
                }
            }
            row
        })
        .collect();
    let news = rows.iter().any(|r| r.bad);
    Some(Section {
        kind: Kind::Background,
        header,
        rows,
        news,
    })
}

/// The words typed while the run works that it has not read yet, as a section — the text of each
/// one, not a count (`#723`). A message leaves this list exactly when the run drains the queue it
/// came from; nothing here keeps a second copy of the list.
pub fn queued_section(queued: &[String]) -> Option<Section> {
    if queued.is_empty() {
        return None;
    }
    Some(Section {
        kind: Kind::Queued,
        header: format!("queued · {}", queued.len()),
        // A message the run has not read is news in the plainest sense: somebody typed it and is
        // waiting to see that it was taken.
        news: true,
        rows: queued
            .iter()
            .map(|text| {
                // A steer is a paragraph; the row is the first line of it. The whole message is in
                // the transcript above, which is where it was typed.
                let first = text.lines().next().unwrap_or("").trim().to_string();
                PanelRow::text(vec![first])
            })
            .collect(),
    })
}

/// The children a run delegated, as a section: route, session and tokens, in `ChildRun`'s own
/// words, with `failed` on the row that failed and `at budget` on the one that stopped at its
/// iteration cap (`#2431`: a partial child is neither of those — it is a summary to judge).
///
/// A row names its session, which is what `enter` in the children list opens and what
/// `eclipse sessions` already lists — a child is a session, not a footnote.
pub fn delegates_section(children: &[ChildRun]) -> Option<Section> {
    if children.is_empty() {
        return None;
    }
    let failed = children.iter().filter(|c| c.failed).count();
    let partial = children.iter().filter(|c| c.partial && !c.failed).count();
    let mut header = format!("delegates · {}", children.len());
    if failed > 0 {
        header.push_str(&format!(" · {failed} failed"));
    }
    if partial > 0 {
        header.push_str(&format!(" · {partial} at its budget"));
    }
    let rows: Vec<PanelRow> = children
        .iter()
        .map(|c| {
            let tokens = match (c.prompt_tokens, c.completion_tokens) {
                (None, None) => "tokens ?".to_string(),
                (p, q) => format!("{} tok", p.unwrap_or(0) + q.unwrap_or(0)),
            };
            let mut cells = vec![c.route.clone(), c.session_id.clone(), tokens];
            if c.failed {
                cells.push("failed".to_string());
            } else if c.partial {
                cells.push("at budget".to_string());
            }
            PanelRow {
                cells,
                session: Some(c.session_id.clone()),
                run: None,
                bad: c.failed,
                current: false,
            }
        })
        .collect();
    let news = rows.iter().any(|r| r.bad);
    Some(Section {
        kind: Kind::Delegates,
        header,
        rows,
        news,
    })
}

/// Whose rows a panel may draw, and whose failures are news (`#1183`).
///
/// The terminal's panel belongs to one screen and one session; the dashboard's belongs to the box
/// and shows the whole ledger. That difference is a property of the *caller*, not of a row, which
/// is why it is named here rather than guessed at the draw site.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope<'a> {
    /// The whole ledger: every failure this panel draws is one of its own (the dashboard).
    All,
    /// One session (`None` — one that does not exist yet, so it owns nothing).
    Session(Option<&'a str>),
}

impl Scope<'_> {
    /// Whether this run belongs to the panel asking.
    ///
    /// `parent` is the session that fired the run (`begin_flare_run`): the ledger has no
    /// `session_id` column, and the run's children are sessions of their own.
    fn owns(&self, run: &FlareRunRow) -> bool {
        match self {
            Self::All => true,
            Self::Session(Some(me)) => !me.is_empty() && run.parent.as_deref() == Some(*me),
            Self::Session(None) => false,
        }
    }
}

/// The flare runs, as a section (`#1166`): one row per run, in [`FlareRunRow`]'s own words.
///
/// A flare run is fired work with no session of its own — the run is a parent and its children are
/// the sessions — so the row carries `run`, which is the id the page's stop control posts to
/// `POST /api/flares/<run>/cancel` and the terminal's `/cancel` spends on the same call. The row
/// reads `cancelled`/`failed` because the *ledger* says so: the flag is a request the run hears at
/// its next boundary, and a button that printed `cancelled` over a child still reading files would
/// be lying about what it did (the rule `#713` set for background).
///
/// The header counts by state rather than listing a total, for the same reason the background one
/// does: "2 running · 1 failed" is the question a fired run makes a person ask.
///
/// `#1183`: what is drawn and what is news both follow [`Scope`]. A run still going is drawn
/// wherever it was started — that is `#1166`'s argument, and it is about a run that has not
/// finished — while a run that has finished is drawn only for the session that fired it, and only
/// that session's failure opens the section. Another session's old failure is history, and a header
/// that pops itself open over it is a screen that looks broken on a clean start.
pub fn flare_section(runs: &[FlareRunRow], scope: Scope<'_>) -> Option<Section> {
    let shown: Vec<&FlareRunRow> = runs
        .iter()
        .filter(|r| r.state == "running" || scope.owns(r))
        .collect();
    if shown.is_empty() {
        return None;
    }
    let mut header = format!("flares · {}", shown.len());
    for state in ["running", "done", "cancelled", "failed"] {
        let n = shown.iter().filter(|r| r.state == state).count();
        if n > 0 {
            header.push_str(&format!(" · {n} {state}"));
        }
    }
    let rows: Vec<PanelRow> = shown
        .iter()
        .map(|r| {
            let routes = if r.routes.is_empty() {
                "no routes".to_string()
            } else {
                r.routes.join(", ")
            };
            let tokens = match (r.prompt_tokens, r.completion_tokens) {
                (None, None) => "tokens ?".to_string(),
                (p, q) => format!("{} tok", p.unwrap_or(0) + q.unwrap_or(0)),
            };
            PanelRow {
                cells: vec![
                    r.id.clone(),
                    r.state.clone(),
                    format!("{} flare(s)", r.jobs),
                    routes,
                    tokens,
                ],
                session: None,
                run: Some(r.id.clone()),
                bad: scope.owns(r) && (r.state == "failed" || r.state == "cancelled"),
                current: !r.finished(),
            }
        })
        .collect();
    let news = rows.iter().any(|r| r.bad);
    Some(Section {
        kind: Kind::Flare,
        header,
        rows,
        news,
    })
}

/// Every section with content, in [`ORDER`]. Empty ones are simply absent — that is the rule an
/// empty plan and an empty registry already followed.
pub fn sections(
    plan: Option<&Plan>,
    tasks: &[Task],
    queued: &[String],
    children: &[ChildRun],
    flares: &[FlareRunRow],
    scope: Scope<'_>,
) -> Vec<Section> {
    build(
        plan,
        tasks,
        queued,
        children,
        flares,
        scope,
        Some(PLAN_ROWS),
    )
}

/// The same stack with the plan whole.
///
/// The terminal's region has thirteen rows for four sections, so it lists three steps and counts
/// the rest. A page section is bounded by CSS instead, and `/activity` promises every row — so both
/// of those ask for this, and the count of steps is the same either way because it is `Plan`'s.
pub fn sections_whole(
    plan: Option<&Plan>,
    tasks: &[Task],
    queued: &[String],
    children: &[ChildRun],
    flares: &[FlareRunRow],
    scope: Scope<'_>,
) -> Vec<Section> {
    build(plan, tasks, queued, children, flares, scope, None)
}

fn build(
    plan: Option<&Plan>,
    tasks: &[Task],
    queued: &[String],
    children: &[ChildRun],
    flares: &[FlareRunRow],
    scope: Scope<'_>,
    plan_rows: Option<usize>,
) -> Vec<Section> {
    [
        plan_section(plan, plan_rows),
        background_section(tasks),
        flare_section(flares, scope),
        queued_section(queued),
        delegates_section(children),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// The five counts, from the same five sources and the same functions the sections are built
/// from. Both fronts show these numbers; neither computes its own.
///
/// `#1393`: the flare count is `flare_section`'s own filter, not `flares.len()` — a finished run
/// belonging to another session is drawn nowhere under `Scope::Session`, so counting it left a
/// header saying `flares 1` above a section that was not there.
pub fn counts(
    plan: Option<&Plan>,
    tasks: &[Task],
    queued: &[String],
    children: &[ChildRun],
    flares: &[FlareRunRow],
    scope: Scope<'_>,
) -> Counts {
    Counts {
        // `#1337`: the panel's own count, so it cannot disagree with the section: no section, nothing
        // to count. `Plan::progress` still answers the plan's own numbers for `/plan`.
        plan: plan
            .filter(|p| !p.is_finished())
            .map(Plan::progress)
            .unwrap_or((0, 0)),
        background: tasks.len(),
        queued: queued.len(),
        delegates: children.len(),
        flares: flares
            .iter()
            .filter(|r| r.state == "running" || scope.owns(r))
            .count(),
    }
}

/// One section after the height budget: which of its rows are drawn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Drawn {
    pub kind: Kind,
    pub header: String,
    pub rows: Vec<PanelRow>,
    /// Whether the section is drawn with its rows. A closed section is its header and nothing
    /// else — one line at rest.
    pub open: bool,
}

/// What fits, and what a front should say about the rest.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Stack {
    pub drawn: Vec<Drawn>,
    /// Sections that did not fit at all, or — when every header fitted — rows that did not.
    /// Either way the line is `+N more in /activity`, which is the list of everything.
    pub hidden: usize,
    /// Whether the `+N more` line is drawn. A frame with one line to spare spends it on the row
    /// that has news rather than on a count: the headers already carry the counts, and a section
    /// that opened for a `died` task has to name it.
    pub more: bool,
}

impl Stack {
    /// The rows the stack occupies, the `+N more` line included.
    pub fn lines(&self) -> usize {
        let mut n = self.drawn.iter().map(|d| 1 + d.rows.len()).sum::<usize>();
        if self.more {
            n += 1;
        }
        n
    }

    /// The line under the stack, when something did not fit.
    pub fn more_line(&self) -> Option<String> {
        self.more
            .then(|| format!("+{} more in /activity", self.hidden))
    }
}

/// The whole stack as text: every section, every row — what `+N more in /activity` promises, and
/// what the plain REPL's `/activity` prints. One renderer, so the list the panel truncates and the
/// list a person reads are the same list.
pub fn render_text(sections: &[Section]) -> String {
    if sections.is_empty() {
        return "nothing is running, queued or delegated: no plan, no background runs, no flares, \
                no waiting messages"
            .to_string();
    }
    let mut out = String::new();
    for s in sections {
        out.push_str(&s.header);
        out.push('\n');
        for row in &s.rows {
            out.push_str("  ");
            out.push_str(&row.line());
            out.push('\n');
        }
    }
    out
}

/// Lay the stack out in `budget` lines.
///
/// `open` is the front's own collapse state, one answer per section — the region is a read-out and
/// owns no keys, so this is the only way a front tells it what the reader asked for. A section with
/// news opens itself regardless.
///
/// The order of giving way is the point: every section keeps its header while any header is still
/// being drawn, so the stack at rest costs one line per section; rows are then handed out one at a
/// time, news first and then in fixed order, so no section can starve another. Only when the
/// headers themselves do not fit are whole sections dropped, and the stack says how many.
pub fn stack(sections: Vec<Section>, open: impl Fn(Kind) -> bool, budget: usize) -> Stack {
    let n = sections.len();
    if n == 0 || budget == 0 {
        return Stack {
            drawn: Vec::new(),
            hidden: n,
            more: n > 0,
        };
    }
    if budget < n {
        // Not even the headers fit: keep whole sections (they are already the smallest unit) and
        // spend the last line saying how many are not drawn.
        let keep = budget.saturating_sub(1);
        let drawn = sections
            .iter()
            .take(keep)
            .map(|s| Drawn {
                kind: s.kind,
                header: s.header.clone(),
                rows: Vec::new(),
                open: false,
            })
            .collect();
        return Stack {
            drawn,
            hidden: n - keep,
            more: n > keep,
        };
    }

    let is_open: Vec<bool> = sections
        .iter()
        .map(|s| open(s.kind) || s.has_news())
        .collect();
    let mut left = budget - n;
    // When the rows cannot all fit, one of the remaining lines belongs to `+N more in /activity`:
    // a stack that drew rows to the last line and said nothing would be lying about the rest.
    let wanted: usize = sections
        .iter()
        .enumerate()
        .filter(|(i, _)| is_open[*i])
        .map(|(_, s)| s.rows.len())
        .sum();
    let reserve = wanted > left && left > 1;
    if reserve {
        left -= 1;
    }
    // One row each first, news sections ahead of the rest; then the rest of the rows in fixed
    // order. A section that is closed gets none of either.
    let mut alloc = vec![0usize; n];
    let mut first_pass: Vec<usize> = (0..n).collect();
    first_pass.sort_by_key(|&i| (!sections[i].has_news(), i));
    for i in first_pass {
        if left == 0 {
            break;
        }
        if is_open[i] && !sections[i].rows.is_empty() {
            alloc[i] = 1;
            left -= 1;
        }
    }
    while left > 0 {
        let mut moved = false;
        for i in 0..n {
            if left == 0 {
                break;
            }
            if is_open[i] && alloc[i] < sections[i].rows.len() {
                alloc[i] += 1;
                left -= 1;
                moved = true;
            }
        }
        if !moved {
            break;
        }
    }

    let mut hidden = 0;
    let drawn = sections
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let rows = rows_drawn(&s.rows, alloc[i]);
            hidden += s.rows.len() - rows.len();
            Drawn {
                kind: s.kind,
                header: s.header.clone(),
                rows,
                open: is_open[i],
            }
        })
        .collect();
    Stack {
        drawn,
        hidden,
        more: reserve,
    }
}

/// The rows a section draws when only `k` of them fit: the ones that opened it first, then the
/// rest in the section's own order.
///
/// A section that opened itself for a `died` task or a `failed` child has to *name* that row — a
/// panel that opened on news and then drew the three rows above it would be worse than one that
/// stayed shut. So the news rows are kept first and the rest fill what is left; what is not drawn
/// is counted in `+N more in /activity` either way.
fn rows_drawn(rows: &[PanelRow], k: usize) -> Vec<PanelRow> {
    if k >= rows.len() {
        return rows.to_vec();
    }
    let mut chosen: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, row)| row.bad)
        .map(|(i, _)| i)
        .take(k)
        .collect();
    for i in 0..rows.len() {
        if chosen.len() >= k {
            break;
        }
        if !chosen.contains(&i) {
            chosen.push(i);
        }
    }
    chosen.sort_unstable();
    chosen.into_iter().map(|i| rows[i].clone()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plans::{Item, Status};
    use crate::session::FlareRunRow;
    use crate::tasks::Row as Task;

    fn step(id: &str, status: Status) -> Item {
        Item {
            id: id.to_string(),
            content: format!("step {id}"),
            status,
            parent: None,
        }
    }

    fn plan_with(n: usize, done: usize) -> Plan {
        Plan {
            revision: 1,
            items: (0..n)
                .map(|i| {
                    step(
                        &format!("#{}", 550 + i),
                        if i < done {
                            Status::Done
                        } else {
                            Status::Pending
                        },
                    )
                })
                .collect(),
        }
    }

    fn task(session: &str, state: &'static str) -> Task {
        Task {
            session: session.to_string(),
            state,
            alive: state == "running",
            pid: 1,
            age: "2m".into(),
            last: "tool shell".into(),
            prompt: "watch the build".into(),
            detail: String::new(),
        }
    }

    fn child(route: &str, session: &str, failed: bool) -> ChildRun {
        ChildRun {
            route: route.to_string(),
            session_id: session.to_string(),
            prompt_tokens: Some(100),
            completion_tokens: Some(10),
            iterations: 2,
            failed,
            partial: false,
        }
    }

    /// A flare run as the ledger keeps it: an id, a state, the routes its children named.
    fn flare(id: &str, state: &'static str) -> FlareRunRow {
        FlareRunRow {
            id: id.to_string(),
            task: "audit the docs".into(),
            state: state.to_string(),
            routes: vec!["fast".into(), "slow".into()],
            jobs: 2,
            parent: Some("999-9-0".into()),
            started_ms: 1,
            finished_ms: (state != "running").then_some(2),
            prompt_tokens: Some(400),
            completion_tokens: Some(40),
            iterations: 3,
        }
    }

    /// The order is the stack's, not the caller's: whatever order the four sources are handed in,
    /// the sections come out plan, background, flares, queued, delegates, and an empty one is
    /// absent.
    #[test]
    fn the_sections_come_in_the_fixed_order_and_an_empty_one_draws_nothing() {
        let plan = plan_with(3, 1);
        let tasks = vec![task("111-1-0", "running")];
        let queued = vec!["check the tests first".to_string()];
        let children = vec![child("fast", "222-2-0", false)];
        let flares = vec![flare("run-1", "running")];
        let all = sections(Some(&plan), &tasks, &queued, &children, &flares, Scope::All);
        let kinds: Vec<Kind> = all.iter().map(|s| s.kind).collect();
        assert_eq!(kinds, ORDER.to_vec());
        assert_eq!(
            kinds,
            vec![
                Kind::Plan,
                Kind::Background,
                Kind::Flare,
                Kind::Queued,
                Kind::Delegates
            ],
            "the flare section sits beside the other fired work"
        );

        // A session with nothing but a plan draws one section, and the other four are not empty
        // lines with nothing in them.
        let only_plan = sections(Some(&plan), &[], &[], &[], &[], Scope::All);
        assert_eq!(only_plan.len(), 1);
        assert_eq!(only_plan[0].kind, Kind::Plan);
        assert!(sections(None, &[], &[], &[], &[], Scope::All).is_empty());
    }

    /// A flare row is the run's own id, state and cost, and the id is what a front stops it by:
    /// the page posts it to `/api/flares/<run>/cancel`, the terminal's `/cancel` takes the same
    /// word. The ledger is the only thing that says `cancelled`.
    #[test]
    fn a_flare_row_names_the_run_a_front_can_cancel() {
        let runs = vec![flare("run-1", "running"), flare("run-2", "failed")];
        let section = flare_section(&runs, Scope::All).expect("one run is a section");
        assert_eq!(section.kind, Kind::Flare);
        assert_eq!(section.header, "flares · 2 · 1 running · 1 failed");
        assert_eq!(section.rows.len(), 2);
        let row = &section.rows[0];
        assert_eq!(
            section.stop_of(row),
            Some("run-1"),
            "the section is what says the id is a run to cancel"
        );
        assert_eq!(
            row.session, None,
            "a run is not a session — its children are"
        );
        assert!(row.current, "a run the ledger says is running is the row");
        assert!(!row.bad, "running is not news");
        let line = row.line();
        for want in ["run-1", "running", "2 flare(s)", "fast, slow", "440 tok"] {
            assert!(line.contains(want), "{want:?} is not on {line:?}");
        }
        let ended = &section.rows[1];
        assert!(ended.bad, "a failed run is the reason the section opens");
        assert!(!ended.current);
        assert!(
            section.has_news(),
            "a failed or cancelled run opens the section itself"
        );

        // A cancelled run is news for the same reason a failed one is: it is the answer to "what
        // happened to what I fired".
        assert!(flare_section(&[flare("run-3", "cancelled")], Scope::All)
            .expect("one run")
            .has_news());
        assert!(
            !flare_section(&[flare("run-4", "done")], Scope::All)
                .expect("one run")
                .has_news(),
            "a run that finished cleanly is not news"
        );
        assert!(flare_section(&[], Scope::All).is_none(), "no runs, no line");
    }

    /// `#1183`: whose failure is news. The terminal's panel is drawn on a screen that belongs to
    /// one session, so another session's finished failure is history there — and it must not pop
    /// the section open — while a run still going anywhere is worth the row, because it is still
    /// going.
    #[test]
    fn another_sessions_finished_flares_are_neither_rows_nor_news() {
        let mut theirs = flare("run-theirs", "failed");
        theirs.parent = Some("other".into());
        let mut mine = flare("run-mine", "failed");
        mine.parent = Some("me".into());
        let mut going = flare("run-going", "running");
        going.parent = Some("other".into());
        let runs = vec![mine, theirs, going];

        let section = flare_section(&runs, Scope::Session(Some("me"))).expect("a section");
        assert_eq!(
            section.rows.len(),
            2,
            "mine and the running one: {:#?}",
            section.rows
        );
        assert_eq!(section.header, "flares · 2 · 1 running · 1 failed");
        let ids: Vec<&str> = section
            .rows
            .iter()
            .filter_map(|r| r.run.as_deref())
            .collect();
        assert_eq!(ids, ["run-mine", "run-going"]);
        assert!(section.has_news(), "a failure of mine opens the section");
        assert!(!section.rows[1].bad, "a run still going is never news");

        // A session that does not exist yet owns nothing: it sees only what is going now, and
        // nothing that opens the section. That is what makes a new screen clean.
        let fresh = flare_section(&runs, Scope::Session(None)).expect("the running one");
        assert_eq!(fresh.rows.len(), 1);
        assert!(
            !fresh.has_news(),
            "someone else's failure does not pop a clean screen open"
        );

        // The dashboard draws the whole ledger, so every failure it draws is its own.
        assert!(flare_section(&runs, Scope::All)
            .expect("all three")
            .has_news());
    }

    /// The headers are the existing words: `Plan::summary`'s `3/8`, `tasks::State`'s own state
    /// words, the count of what is queued, `describe_children`'s `failed`, and the flare ledger's
    /// own states.
    #[test]
    fn a_header_says_the_count_and_the_worst_state_in_the_words_the_surfaces_already_use() {
        let plan = plan_with(8, 3);
        let tasks = vec![
            task("a", "running"),
            task("b", "running"),
            task("c", "died"),
        ];
        let queued = vec!["one".to_string(), "two".to_string()];
        let children = vec![child("fast", "s-1", false), child("fast", "s-2", true)];
        let flares = vec![flare("run-1", "running"), flare("run-2", "cancelled")];
        let all = sections(Some(&plan), &tasks, &queued, &children, &flares, Scope::All);
        assert_eq!(all[0].header, plan.summary());
        assert_eq!(all[0].header, "plan 3/8 · next #553");
        assert_eq!(all[1].header, "background · 3 · 2 running · 1 died");
        assert_eq!(all[2].header, "flares · 2 · 1 running · 1 cancelled");
        assert_eq!(all[3].header, "queued · 2");
        assert_eq!(all[4].header, "delegates · 2 · 1 failed");
    }

    /// `#2431`: a child that spent its iteration budget is neither done nor failed, and the panel
    /// says so — the header counts it beside the failures and the row carries `at budget` instead
    /// of a bare token count. It is not `bad`: nothing about it wants attention, it is work to
    /// judge.
    #[test]
    fn a_child_that_stopped_at_its_budget_is_counted_and_marked_in_the_panel() {
        let spent = ChildRun {
            route: "slow".into(),
            session_id: "s-3".into(),
            prompt_tokens: Some(80),
            completion_tokens: Some(8),
            iterations: 6,
            failed: false,
            partial: true,
        };
        let section =
            delegates_section(&[child("fast", "s-1", false), spent]).expect("two children");
        assert_eq!(section.header, "delegates · 2 · 1 at its budget");
        assert!(
            section.rows[1].cells.iter().any(|c| c == "at budget"),
            "the row says which child stopped: {:?}",
            section.rows[1].cells
        );
        assert!(!section.rows[1].bad, "a partial child is not a failure");
        assert!(!section.news, "and it is not news the section opened for");
        // A child that is both is a failure: the harder of the two facts is the one to say.
        let both = ChildRun {
            partial: true,
            ..child("fast", "s-4", true)
        };
        let section = delegates_section(&[both]).expect("one child");
        assert_eq!(section.header, "delegates · 1 · 1 failed");
        assert!(
            section.rows[0].cells.iter().any(|c| c == "failed"),
            "the failure is what the row says: {:?}",
            section.rows[0].cells
        );
    }

    /// The rows carry the facts each section is for: a queued row is the message's own text (not
    /// a count), and a child row names route, session and tokens and marks the failure.
    #[test]
    fn a_queued_row_is_the_message_and_a_child_row_names_route_session_and_tokens() {
        let queued = vec!["check the tests first\nand then the changelog".to_string()];
        let section = queued_section(&queued).expect("one message is a section");
        assert_eq!(section.rows.len(), 1);
        assert_eq!(
            section.rows[0].line(),
            "check the tests first",
            "the row is the text, and the first line of it"
        );

        let kids = vec![child("fast", "222-2-0", true)];
        let section = delegates_section(&kids).expect("one child is a section");
        let row = &section.rows[0];
        assert_eq!(row.session.as_deref(), Some("222-2-0"));
        let line = row.line();
        for want in ["fast", "222-2-0", "110 tok", "failed"] {
            assert!(line.contains(want), "{want:?} is not on {line:?}");
        }
        assert!(
            row.bad,
            "a failed child is the reason the section opens itself"
        );
    }

    /// The plan lists at most `PLAN_ROWS` steps and counts the rest, the rule `#657` set.
    #[test]
    fn the_plan_lists_three_steps_and_counts_the_rest() {
        let plan = plan_with(8, 0);
        let section = plan_section(Some(&plan), Some(PLAN_ROWS)).expect("a plan");
        assert_eq!(
            section.rows.len(),
            PLAN_ROWS + 1,
            "three steps and the count"
        );
        assert!(
            section
                .rows
                .last()
                .unwrap()
                .line()
                .contains("+5 more step(s)"),
            "{}",
            section.rows.last().unwrap().line()
        );
    }

    /// `#1337`: a plan whose steps are all finished is not a section. Its header was `plan 5/5`
    /// and its rows were the steps still to do — none of them — so the panel kept a bare count
    /// above the composer for the rest of the session's life, and a reload drew the same thing.
    /// The plan itself still answers `5/5` to `/plan`: it is the *panel* that has nothing to say.
    #[test]
    fn a_plan_with_every_step_finished_draws_no_section_and_counts_nothing() {
        let finished = plan_with(5, 5);
        assert_eq!(finished.progress(), (5, 5), "the plan's own numbers stand");
        assert!(
            plan_section(Some(&finished), Some(PLAN_ROWS)).is_none(),
            "nothing is left to do, so there is no section to draw"
        );
        let c = counts(Some(&finished), &[], &[], &[], &[], Scope::All);
        assert_eq!(c.plan, (0, 0), "and the count agrees with the section");
        // A cancelled step is finished too: the plan is over, not merely done well.
        let mut cancelled = plan_with(2, 0);
        cancelled.items[0].status = Status::Cancelled;
        cancelled.items[1].status = Status::Cancelled;
        assert!(plan_section(Some(&cancelled), Some(PLAN_ROWS)).is_none());
        // The line either side of it: one step left draws, and the numbers keep moving.
        let running = plan_with(5, 4);
        let section = plan_section(Some(&running), Some(PLAN_ROWS)).expect("a plan with one step");
        assert_eq!(section.header, "plan 4/5 · next #554");
        assert_eq!(section.rows.len(), 1, "the step still to do");
    }

    /// One budget for the stack: every section keeps its header while any header is drawn, then
    /// the rows come one at a time — the news section first, so a `died` task is named even when
    /// the frame is tight. With the flare section in the stack as well, the arithmetic is one line
    /// per section and no starvation (`#1166`).
    #[test]
    fn the_budget_is_one_stack_and_a_died_task_gets_the_first_row() {
        let plan = plan_with(8, 0);
        let tasks = vec![task("a", "running"), task("b", "died")];
        let queued = vec!["hello".to_string()];
        let children = vec![child("fast", "s", false)];
        let all = sections(Some(&plan), &tasks, &queued, &children, &[], Scope::All);

        // Four headers, one row and the count of the rest: the row belongs to the section with
        // news, not to the plan.
        let tight = stack(all.clone(), |_| false, 6);
        assert_eq!(tight.drawn.len(), 4, "all four headers fit");
        assert_eq!(tight.lines(), 6, "and it spends exactly its budget");
        let with_rows: Vec<Kind> = tight
            .drawn
            .iter()
            .filter(|d| !d.rows.is_empty())
            .map(|d| d.kind)
            .collect();
        assert_eq!(
            with_rows,
            vec![Kind::Background],
            "the died task is the row that got the line"
        );
        assert!(
            tight.drawn[1].rows[0].bad,
            "and it is the bad row, so the front can colour it"
        );

        // Headers only: one line per section, nothing dropped — and no `+N more` line, because
        // every header is already on screen and each carries its own count.
        let headers = stack(all.clone(), |_| false, 4);
        assert!(headers.drawn.iter().all(|d| d.rows.is_empty()));
        assert!(!headers.more, "the headers themselves fit");
        assert_eq!(headers.lines(), 4, "four sections, four lines");

        // Fewer lines than sections: whole sections are dropped and counted.
        let tiny = stack(all, |_| false, 3);
        assert_eq!(tiny.drawn.len(), 2);
        assert_eq!(tiny.more_line().as_deref(), Some("+2 more in /activity"));

        // A closed section is its header and no rows, even with budget to spare.
        let closed = stack(
            sections(Some(&plan_with(8, 0)), &[], &[], &[], &[], Scope::All),
            |_| false,
            8,
        );
        assert!(closed.drawn[0].rows.is_empty());
        assert_eq!(closed.hidden, 4, "three steps and their count are counted");
    }

    /// The fifth section costs one line at rest and shares the one budget: five headers in a
    /// ten-line region leave five lines for rows, and the stack still spends no more than it has
    /// (`#1166`).
    #[test]
    fn a_fifth_section_still_fits_one_budget() {
        let plan = plan_with(8, 0);
        let tasks = vec![task("a", "running")];
        let queued = vec!["hello".to_string()];
        let children = vec![child("fast", "s", false)];
        let flares = vec![flare("run-1", "running"), flare("run-2", "failed")];
        let all = sections(Some(&plan), &tasks, &queued, &children, &flares, Scope::All);
        assert_eq!(all.len(), 5);

        // Headers only, five lines: nothing dropped, nothing to say about the rest.
        let headers = stack(all.clone(), |_| false, 5);
        assert_eq!(headers.drawn.len(), 5);
        assert!(!headers.more);
        assert!(headers.drawn.iter().all(|d| d.rows.is_empty()));

        // Ten lines with the sections open: five headers, four rows and the `+N more` line — the
        // budget is the whole stack's, and the section that got no row is counted rather than
        // silently short.
        let ten = stack(all.clone(), |_| true, 10);
        assert_eq!(ten.lines(), 10, "and it spends exactly its budget");
        assert_eq!(ten.drawn.len(), 5, "every header still fits");
        assert!(
            ten.more,
            "rows that did not fit are the `+N more` line, not silence"
        );
        assert_eq!(
            ten.drawn.iter().filter(|d| !d.rows.is_empty()).count(),
            4,
            "one row each for four sections, news first"
        );

        // A failed flare run opens its own section and gets the first row of it.
        let tight = stack(all, |k| k == Kind::Flare, 6);
        let flare_rows = tight
            .drawn
            .iter()
            .find(|d| d.kind == Kind::Flare)
            .map(|d| d.rows.clone())
            .unwrap_or_default();
        assert_eq!(flare_rows.len(), 1, "one row fits, the rest is counted");
        assert!(
            flare_rows[0].bad,
            "the failed run is the row that opened the section"
        );
    }

    /// The counts are one function's answer, and they are the numbers the headers print.
    #[test]
    fn the_counts_are_the_same_numbers_the_headers_print() {
        let plan = plan_with(8, 3);
        let tasks = vec![task("a", "running"), task("b", "died")];
        let queued = vec!["one".to_string()];
        let children = vec![child("fast", "s", false)];
        let flares = vec![flare("run-1", "running")];
        let c = counts(Some(&plan), &tasks, &queued, &children, &flares, Scope::All);
        assert_eq!(c.plan, (3, 8));
        assert_eq!(c.background, 2);
        assert_eq!(c.queued, 1);
        assert_eq!(c.delegates, 1);
        assert_eq!(c.flares, 1);
        let headers: Vec<(Kind, String)> =
            sections(Some(&plan), &tasks, &queued, &children, &flares, Scope::All)
                .into_iter()
                .map(|s| (s.kind, s.header))
                .collect();
        let header = |kind: Kind| {
            headers
                .iter()
                .find(|(k, _)| *k == kind)
                .map(|(_, h)| h.clone())
                .unwrap_or_default()
        };
        assert!(header(Kind::Plan).contains("3/8"));
        assert!(header(Kind::Background).contains(&c.background.to_string()));
        assert!(header(Kind::Flare).contains(&c.flares.to_string()));
        assert!(header(Kind::Queued).contains(&c.queued.to_string()));
        assert!(header(Kind::Delegates).contains(&c.delegates.to_string()));
    }

    /// `#1393`: the count is the section's own filter, not the ledger's length. A finished run that
    /// fired from another session is drawn nowhere in a terminal panel, so counting it left a
    /// `flares 1` header over a section that was not there.
    #[test]
    fn a_finished_flare_from_another_session_is_not_counted_where_it_is_not_drawn() {
        let mine = flare("run-mine", "done");
        let mut theirs = flare("run-theirs", "done");
        theirs.parent = Some("111-1-0".to_string());
        let mut going = flare("run-going", "running");
        going.parent = Some("111-1-0".to_string());
        let flares = vec![mine, theirs, going];

        let scope = Scope::Session(Some("999-9-0"));
        let c = counts(None, &[], &[], &[], &flares, scope);
        let drawn = flare_section(&flares, scope)
            .map(|s| s.rows.len())
            .unwrap_or(0);
        assert_eq!(
            drawn, 2,
            "mine, and the run still going wherever it started"
        );
        assert_eq!(
            c.flares, drawn,
            "the count and the section say the same number"
        );
        // The dashboard owns the whole ledger, so it still counts all three.
        assert_eq!(counts(None, &[], &[], &[], &flares, Scope::All).flares, 3);
    }
}
