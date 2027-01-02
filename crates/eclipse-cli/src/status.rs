//! The two things that make a CLI feel alive: a panel that says what this agent is, and a
//! line under the prompt that says how the last turn went.
//!
//! Both are pure formatting over data the core already has, so they are testable without a
//! terminal and cost nothing when the output is not a TTY (colours off, same layout).
//!
//! What is shown is what is actually known. A server that reports no usage gets `--`, never a
//! made-up number: the whole point of this line is to be trusted at a glance.

use eclipse_core::router::{describe_hops, Hop, RoleRoute, RouteInfo};
use eclipse_core::usage::{TurnUsage, UsageTotals};
use std::time::Instant;

use crate::ui::Style;

/// Everything the status line and the panel render from.
pub struct Status {
    pub model: String,
    /// Where the requests go, trimmed to `host:port` — the scheme and path are noise here.
    pub endpoint: String,
    pub profile: Option<String>,
    pub workspace: String,
    pub session: Option<String>,
    pub budget: usize,
    /// The model's own window when it is known and different from the budget — the rail is
    /// a share of it, and `budget 278k` deserves to say it is 85% of 327k. 0 = unknown.
    pub window: usize,
    /// Turns kept verbatim at the tail by the compaction policy; 0 = not known here, and then
    /// the policy line leaves the clause out rather than inventing one.
    pub keep: usize,
    /// Whether `provider.context_budget_tokens` is the rail in force, so the context row can say
    /// that `context.compact_at` is not (`#1304`).
    pub rail_pinned: bool,
    /// The model's last reported cost for one request.
    pub last: Option<TurnUsage>,
    /// The runtime's estimate of the prompt it assembled last. A fallback for the bar when
    /// the server reports no usage; the server's own count always wins.
    pub context_tokens: Option<usize>,
    pub totals: UsageTotals,
    /// `#3007`: what the agent's own housekeeping spent — judgement passes, session titles, smart
    /// approvals. Separate from `totals` because it is not the turn's own spend: a session that
    /// used none of them leaves this at zero, and the row prints nothing at all.
    pub aux: UsageTotals,
    /// `#2932`: turns that were submitted and then interrupted before the server reported any
    /// usage — a Ctrl+D mid-stream, or a Ctrl+C on a run that had not answered yet. The shutdown
    /// summary read only `totals.turns`, which a cancelled run never increments: the goodbye said
    /// `no turns` on a session a question had plainly been asked in and streamed into.
    pub interrupted: u32,
    pub started: Instant,
    /// Whether the next turn answers every tool call itself — `--yes`, `[cli] approval =
    /// "auto"`, or `/yolo on`. Read per turn, because the composer can flip it mid-session.
    pub approvals: bool,
    /// The run budget in turns and the tool gate, as the loop will actually use them (0 =
    /// not known, and then the row is left out rather than guessed).
    pub max_iterations: usize,
    pub concurrency: usize,
    /// The chain a run tries, in order. Shown only when there is something to say: more than
    /// one route, or a pin. A lone `default` route is the ordinary case and stays unmentioned.
    pub routes: Vec<RouteInfo>,
    /// Whether `routes` is a pin (`--route`) rather than a fallback chain.
    pub pinned: bool,
    /// Which route each role uses. Only roles with a route of their own are shown: with `aux`
    /// unset every role uses the selected route, and saying so would be noise.
    pub roles: Vec<RoleRoute>,
    /// What hopped during the last run; empty when nothing did.
    pub last_hops: Vec<Hop>,
    /// The reasoning effort the next request will carry (`#264`). Read from the agent's dial, never
    /// re-derived from `config.toml` — `/reasoning` changes it mid-session, and a front end that
    /// read the file would keep reporting the old level.
    pub effort: Option<eclipse_core::reasoning::InForce>,
    /// `#340`: `[cli] approval = "smart"`, so a call can be settled by the aux route without a
    /// card. Shown on the same row as `/yolo` for the same reason: a mode that decides without
    /// asking has to be visible while it is deciding.
    pub judged: bool,
    /// `#657`: the steps of the job in hand, read from the store before each prompt. `None` when
    /// the session has no plan, and then the line says nothing — a session without a list is the
    /// ordinary case, not a gap to fill with `plan 0/0`.
    pub plan: Option<eclipse_core::plans::Plan>,
}

/// `summary → cheap, delegate → big`: the roles that have a route in effect, on one line;
/// `None` when none does. A pinned run shows its roles because the pin, not the config, is
/// what decided them.
pub fn roles_line(roles: &[RoleRoute]) -> Option<String> {
    let set: Vec<String> = roles
        .iter()
        .filter(|r| r.set || r.pinned)
        .map(|r| r.to_string())
        .collect();
    (!set.is_empty()).then(|| set.join(", "))
}

/// `local → big → cloud`, or `local (pinned)`: the chain on one line.
pub fn chain_line(routes: &[RouteInfo], pinned: bool) -> String {
    let names: Vec<String> = routes.iter().map(|r| r.label_line()).collect();
    let line = names.join(" \u{2192} ");
    if pinned {
        format!("{line} (pinned, no fallback)")
    } else {
        line
    }
}

impl Status {
    pub fn new(model: &str, endpoint: &str, budget: usize, workspace: String) -> Self {
        Self {
            model: model.to_string(),
            endpoint: endpoint.to_string(),
            profile: None,
            workspace,
            session: None,
            budget,
            window: 0,
            keep: 0,
            rail_pinned: false,
            last: None,
            context_tokens: None,
            totals: UsageTotals::default(),
            aux: UsageTotals::default(),
            interrupted: 0,
            started: Instant::now(),
            approvals: false,
            max_iterations: 0,
            concurrency: 1,
            routes: Vec::new(),
            pinned: false,
            roles: Vec::new(),
            last_hops: Vec::new(),
            effort: None,
            judged: false,
            plan: None,
        }
    }

    /// Record what hopped during a run and point the model and endpoint at the route that
    /// answered, so the line under the prompt names the server the last reply came from. A run
    /// that did not hop puts the first route back only if an earlier one had moved it, which
    /// leaves a model chosen with `/model` alone.
    pub fn record_hops(&mut self, hops: Vec<Hop>) {
        let moved = !self.last_hops.is_empty();
        let answered = match hops.last() {
            Some(h) => self.routes.iter().find(|r| r.name == h.to),
            None if moved => self.routes.first(),
            None => None,
        };
        if let Some(r) = answered {
            self.model = r.model.clone();
            self.endpoint = endpoint_host(&r.endpoint);
        }
        self.last_hops = hops;
    }

    /// Whether the chain is worth a row: a pin, or more than one route.
    fn shows_routes(&self) -> bool {
        self.pinned || self.routes.len() > 1
    }

    /// Fold in one request's cost.
    pub fn record(&mut self, usage: TurnUsage) {
        self.totals.add(&usage);
        self.last = Some(usage);
    }

    /// `#3007`: adopt what the agent's housekeeping has spent so far.
    ///
    /// Assigns rather than adds: the agent's own totals are cumulative for the life of the run, so
    /// adding them on every turn would count the first judgement pass once per turn afterwards.
    pub fn adopt_aux(&mut self, totals: UsageTotals) {
        self.aux = totals;
    }

    /// Fold in one request, adopting the runtime's own view of the prompt size and budget —
    /// those are measured after trimming, so they are better than anything the CLI can guess.
    /// The prompt size to show: the server's own count when it reported one, else the
    /// runtime's estimate. Never zero-filled — a missing figure stays missing.
    pub fn context_used(&self) -> Option<usize> {
        self.last
            .as_ref()
            .and_then(|u| u.prompt_tokens)
            .map(|t| t as usize)
            .or(self.context_tokens)
            .filter(|t| *t > 0)
    }

    pub fn record_with_context(
        &mut self,
        usage: TurnUsage,
        context_tokens: usize,
        budget_tokens: usize,
    ) {
        self.context_tokens = (context_tokens > 0).then_some(context_tokens);
        if budget_tokens > 0 {
            self.budget = budget_tokens;
        }
        self.record(usage);
    }

    /// The bar's denominator: the model's own window when anyone stated one, else the
    /// configured rail, which is all that is known then. 0 = nothing known to be a share of.
    pub fn denominator(&self) -> usize {
        if self.window > 0 {
            self.window
        } else {
            self.budget
        }
    }

    /// The bar as `eclipse_core::contextbar` reads it: what was used, out of what, and where the
    /// tripwire is. One shape for three surfaces.
    pub fn reading(&self) -> eclipse_core::contextbar::Reading {
        eclipse_core::contextbar::Reading::new(
            self.context_used().map(|c| c as u64),
            self.denominator(),
            self.marker_share(),
        )
    }

    /// Where compaction begins, as a share of the window — or `None` when there is no window
    /// to be a share of, when the threshold is off, or when it sits at the hard limit.
    pub fn marker_share(&self) -> Option<f64> {
        if self.window == 0 || self.budget == 0 || self.budget >= self.window {
            return None;
        }
        Some(self.budget as f64 / self.window as f64)
    }
}

/// `10 turns · tools one at a time`: the loop's two numbers, in the same words everywhere
/// they are shown (the panel, `/status`), so the CLI never says two things about one run.
///
/// `#2902`: no cap is `[agent] max_iterations = "unlimited"`, which the config parses to
/// `usize::MAX` — so the default install printed `18446744073709551615 turns` on the one row a
/// person reads to find out how long a run may go. The sentinel means *unlimited* and is named
/// that, the way `/status` already names the other settings that are not numbers.
pub fn loop_line(turns: usize, concurrency: usize) -> String {
    let turns = if turns == usize::MAX {
        "unlimited".to_string()
    } else {
        format!("{turns} turn{}", if turns == 1 { "" } else { "s" })
    };
    format!(
        "{turns} · tools {}",
        match concurrency {
            0 | 1 => "one at a time".to_string(),
            n => format!("{n} at a time"),
        }
    )
}

/// Session ids are long; the tail is the part that differs between two sessions started in the
/// same second, so that is the part worth the columns.
pub fn short_session(id: &str) -> String {
    let tail: String = id
        .chars()
        .rev()
        .take(8)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    if id.chars().count() > 8 {
        format!("…{tail}")
    } else {
        id.to_string()
    }
}

/// `budget 279K of 328K window · compacts at 85% · keeps last 20 turns verbatim`, the one line
/// the panel, `/status` and the banner share so no two surfaces describe one run differently.
///
/// `0` budget with a known window means the threshold is off (`compact_at = 0`), which is a
/// policy worth naming rather than an absence to hide behind "no budget set".
pub fn budget_line(budget: usize, window: usize, keep: usize) -> String {
    budget_line_with(budget, window, keep, false)
}

/// As [`budget_line`], for a rail pinned in `provider.context_budget_tokens` (`#1304`).
///
/// Such a rail is honoured whatever it says, so `context.compact_at` governs nothing — and a row
/// that printed `budget 328K of 328K window` left a person to conclude the tripwire at 85% was
/// there and had failed. This names the rail, its share, and what is no longer in force.
pub fn budget_line_pinned(budget: usize, window: usize, keep: usize) -> String {
    budget_line_with(budget, window, keep, true)
}

fn budget_line_with(budget: usize, window: usize, keep: usize, pinned: bool) -> String {
    let tail = match keep {
        0 => String::new(),
        1 => " · keeps the newest turn verbatim".to_string(),
        n => format!(" · keeps last {n} turns verbatim"),
    };
    match (budget, window) {
        (0, 0) => "no budget set".to_string(),
        (0, w) => format!("window {} · compaction off", short_tokens(w as u64)),
        (b, 0) if pinned => format!(
            "rail {} from provider.context_budget_tokens · window unknown — no percentage \
             can be drawn from a window nobody stated{tail}",
            short_tokens(b as u64)
        ),
        (b, w) if pinned => format!(
            "rail {} of {} window from provider.context_budget_tokens · compacts at {:.0}% \
             of the window; compact_at is not in force{tail}",
            short_tokens(b as u64),
            short_tokens(w as u64),
            b as f64 / w as f64 * 100.0
        ),
        (b, w) if w > b => format!(
            "budget {} of {} window · compacts at {:.0}%{tail}",
            short_tokens(b as u64),
            short_tokens(w as u64),
            b as f64 / w as f64 * 100.0
        ),
        (b, 0) => format!("budget {} · window unknown", short_tokens(b as u64)),
        (b, w) => format!(
            "budget {} of {} window",
            short_tokens(b as u64),
            short_tokens(w as u64)
        ),
    }
}

/// The bar's arithmetic is `eclipse_core::contextbar`'s, and so is the wording of the read-out:
/// the terminal, the full-screen interface and the dashboard all draw one shape, so a percentage
/// means the same thing on every screen. What stays here is the colouring, because a `Style` is
/// this crate's idea and not the core's.
pub use eclipse_core::contextbar::{bar_marked, short_tokens, MARKER};

/// The marked bar with the tripwire painted apart from the fill. `status` returns text, so the
/// caller owns colour — here and in the TUI, so both surfaces colour it the same way.
/// The context bar with its compaction tripwire marked: the fill, the marker, the rest.
///
/// `#3053`: the fill was amber on every row, whatever the reading, while the pane's own readout
/// (`view::readout`) draws it dim until the prompt has actually gone past the tripwire and only
/// then turns it warm — two surfaces of one release disagreeing about what the same number looks
/// like. `passed` is the same `Reading::passed()` the pane reads, so the two bars now warm at the
/// same moment. The marker stays red either way: it is where compaction starts, not a warning.
fn marked_bar(style: &Style, share: f64, marker: f64, width: usize, passed: bool) -> String {
    let bar = bar_marked(share, marker, width);
    let mut out = String::new();
    for (i, piece) in bar.split(MARKER).enumerate() {
        if i > 0 {
            out.push_str(&style.red(&MARKER.to_string()));
        }
        out.push_str(&if passed {
            style.amber(piece)
        } else {
            style.dim(piece)
        });
    }
    out
}

/// `8330` → `8.3s`, `95_000` → `1m35s`, `3_600_000` → `1h00m`.
pub fn short_duration(ms: u64) -> String {
    match ms {
        0..=9_999 => format!("{:.1}s", ms as f64 / 1000.0),
        10_000..=59_999 => format!("{:.0}s", ms as f64 / 1000.0),
        60_000..=3_599_999 => {
            let secs = ms / 1000;
            format!("{}m{:02}s", secs / 60, secs % 60)
        }
        _ => {
            let mins = ms / 60_000;
            format!("{}h{:02}m", mins / 60, mins % 60)
        }
    }
}

fn opt<T: std::fmt::Display>(v: Option<T>) -> String {
    v.map(|x| x.to_string()).unwrap_or_else(|| "--".to_string())
}

impl Status {
    /// The line above the prompt: identity, context fill, and what the last request cost.
    pub fn line(&self, style: &Style) -> String {
        let mut parts: Vec<String> = Vec::new();
        parts.push(style.bold(&self.model));

        // Context fill: the last assembled prompt as a share of the model's window, with the
        // compaction threshold marked. The bar's end is the model's limit, not the rail. The
        // numbers, the bar and the percentage are `contextbar`'s; the colour is this surface's.
        let reading = self.reading();
        let piece = reading.pieces(12);
        let mut ctx = format!("ctx {}", style.dim(&piece.numbers));
        if !piece.bar.is_empty() {
            ctx.push(' ');
            ctx.push_str(&marked_bar(
                style,
                reading.share().unwrap_or(0.0),
                reading.marker.unwrap_or(0.0),
                12,
                reading.passed(),
            ));
        }
        if let Some(percent) = &piece.percent {
            ctx.push(' ');
            ctx.push_str(&style.dim(percent));
        }
        // No `· no budget` here. This line is reprinted under every prompt, and the case it
        // explains is the plain `ctx --` of a session with nothing configured — `--` is already
        // the truth, and `/status` and the dashboard say the rest in words.
        if reading.passed() {
            ctx.push_str(&style.dim(&format!(
                " · compacts at {:.0}%",
                reading.marker.unwrap_or(0.0) * 100.0
            )));
        } else if reading.rail_at_the_end() {
            // `#1304`: a rail at the window's end has no mark to draw, so the line says it.
            ctx.push_str(&style.dim(" · compacts at 100% of the window"));
        }
        parts.push(ctx);

        // `#657`: where the job is, on the line that is reprinted under every prompt — `plan 3/8 ·
        // next #550`. The same string the full-screen panel and the dashboard draw, from
        // `Plan::summary`, so the three cannot disagree about which step is being done.
        if let Some(plan) = &self.plan {
            if !plan.items.is_empty() {
                parts.push(style.dim(&plan.summary()));
            }
        }

        // The effort the next request will carry, every frame (#264). Before this, a session
        // could have `/reasoning high` in force with nothing on screen saying so once the note
        // had scrolled away — the one knob whose state is invisible until the bill arrives.
        if let Some(effort) = &self.effort {
            // Amber only while the session is the reason: the ordinary case is the file's level,
            // and a read-out that shouts every frame says nothing.
            parts.push(if effort.session {
                style.amber(&format!("effort {}", effort.label))
            } else {
                style.dim(&format!("effort {}", effort.label))
            });
        }

        if let Some(last) = &self.last {
            if let Some(ms) = last.ttft_ms {
                parts.push(style.dim(&format!("first {}", short_duration(ms))));
            }
            parts.push(style.dim(&short_duration(last.latency_ms)));
            if let Some(tps) = last.tokens_per_sec() {
                // `#3046`: no arrow — `↑` a few fields later meant prompt tokens, so one glyph
                // read as two unrelated quantities on one line. The TUI readout dropped it first.
                parts.push(style.dim(&format!("{tps:.0} t/s")));
            }
            // Cache: the tokens the server did not have to prefill.
            match (last.cached_tokens, last.prompt_tokens) {
                (Some(c), Some(p)) if p > 0 => parts.push(style.dim(&format!(
                    "↺{} ({})",
                    short_tokens(c),
                    // `#2439`: one rounding rule for every surface, and `100%` only for a turn
                    // that really prefilled nothing — a 99.6 % hit used to print as `(100%)`.
                    eclipse_core::usage::cache_share_text(c, p).unwrap_or_default()
                ))),
                (Some(c), _) => parts.push(style.dim(&format!("↺{}", short_tokens(c)))),
                _ => {}
            }
        }

        // `#3046`: a provider that sends no `usage` object used to print `Σ ↑0 · ↓0` here, which
        // says nothing was consumed rather than nothing was reported. The TUI chip (`#2903`)
        // already guards it, and the totals are `prompt/completion` there, so the two rows cannot
        // read one glyph as two quantities.
        if self.totals.turns > 1
            && (self.totals.prompt_tokens > 0 || self.totals.completion_tokens > 0)
        {
            parts.push(style.dim(&format!(
                "Σ {}/{}",
                short_tokens(self.totals.prompt_tokens),
                short_tokens(self.totals.completion_tokens)
            )));
        }
        // `#3007`: a judgement pass, a session title and a smart approval are provider requests
        // with a model behind them, and a session's totals could not see them. Named `aux` so it
        // is not mistaken for the turn's own spend, and printed only when something was spent —
        // a session that used none of the three reads exactly as it did before.
        if let Some(aux) = self.aux.aux_text() {
            parts.push(style.dim(&aux));
        }
        parts.push(style.dim(&short_duration(self.started.elapsed().as_millis() as u64)));
        // Only while it is on: the readout's job is to say what is unusual about this session,
        // and `ask` is the ordinary answer the config already gave. `smart` is the same kind of
        // unusual — nothing asks — so it is named too (`#593`).
        if self.approvals {
            parts.push(style.amber("approvals: auto"));
        } else if self.judged {
            parts.push(style.amber("approvals: smart"));
        }
        parts.push(style.dim(&self.workspace_short()));
        parts.join(&style.dim(" · "))
    }

    fn workspace_short(&self) -> String {
        match std::env::var_os("HOME").and_then(|h| h.into_string().ok()) {
            // The same boundary rule as the header's (`#777`): a home is a directory, not a
            // string prefix.
            Some(home) if crate::tui::app::abbreviates_to_home(&self.workspace, &home) => {
                format!("~{}", &self.workspace[home.len()..])
            }
            _ => self.workspace.clone(),
        }
    }

    /// The `/status` read-out: everything known, nothing repeated from the line above.
    pub fn detail(&self, style: &Style) -> String {
        let mut out = String::new();
        let mut row = |k: &str, v: String| {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&format!("  {} {v}", style.dim(&format!("{k:<13}"))));
        };
        row("model", style.bold(&self.model));
        row("endpoint", self.endpoint.clone());
        if self.shows_routes() {
            row("routes", chain_line(&self.routes, self.pinned));
            for r in &self.routes {
                row(
                    "",
                    format!(
                        "{}: {} @ {}",
                        r.label_line(),
                        r.model,
                        endpoint_host(&r.endpoint)
                    ),
                );
            }
        }
        if let Some(roles) = roles_line(&self.roles) {
            row("roles", roles);
        }
        if let Some(hops) = describe_hops(&self.last_hops) {
            row("last hop", hops.trim_start_matches("route: ").to_string());
        }
        row(
            "profile",
            self.profile.clone().unwrap_or_else(|| "default".into()),
        );
        row(
            "context",
            if self.rail_pinned {
                budget_line_pinned(self.budget, self.window, self.keep)
            } else {
                budget_line(self.budget, self.window, self.keep)
            },
        );
        // `#657`: `/status` and the line under the prompt say the same thing about the list; the
        // long form names the revision the client would be applying.
        if let Some(plan) = &self.plan {
            if !plan.items.is_empty() {
                row(
                    "plan",
                    format!("{} · revision {}", plan.summary(), plan.revision),
                );
            }
        }
        // `#264`: what the *next* request will ask for, and what that becomes on the route in
        // force. The long form is the point — `high (this session; config.toml says low)` is the
        // sentence a person needs when the level they set is not the level the file names.
        if let Some(effort) = &self.effort {
            row("reasoning", effort.sentence());
        }
        if self.max_iterations > 0 {
            row("loop", loop_line(self.max_iterations, self.concurrency));
        }
        row(
            "session",
            self.session.clone().unwrap_or_else(|| "new".into()),
        );
        row("workspace", self.workspace.clone());
        let t = &self.totals;
        row(
            "this process",
            format!(
                "{} request(s) · ↑{} prompt · ↓{} generated{}",
                t.turns,
                short_tokens(t.prompt_tokens),
                short_tokens(t.completion_tokens),
                match t.cache_share_text() {
                    // `#2439`: the same rounding the row prints, so `/status` cannot round a
                    // 99.6 % session up to a full hit either.
                    Some(r) => format!(" · cache {r}"),
                    None => String::new(),
                }
            ),
        );
        // `#3186`: surface auxiliary housekeeping spend (judge, titles, smart approvals) in
        // `/status` just as `Status::line` renders it.
        if let Some(aux) = self.aux.aux_text() {
            row("aux", aux);
        }
        if let Some(last) = &self.last {
            row(
                "last request",
                format!(
                    "prompt {} ({} cached) · {} generated · {} prefill · {} decode · {} wall{}",
                    opt(last.prompt_tokens),
                    opt(last.cached_tokens),
                    opt(last.completion_tokens),
                    last.prompt_ms
                        .map(short_duration)
                        .unwrap_or_else(|| "--".into()),
                    last.completion_ms
                        .map(short_duration)
                        .unwrap_or_else(|| "--".into()),
                    short_duration(last.latency_ms),
                    // `#3060`: this row printed `25.0 t/s` while the line above the prompt printed
                    // `25 t/s` — one measurement, two roundings. Both now round the same way, and
                    // the TUI bar (`tokens_per_sec_text`) already did.
                    match (last.tokens_per_sec(), last.ttft_ms) {
                        (Some(tps), Some(ttft)) => {
                            format!(" · {tps:.0} t/s · first token {}", short_duration(ttft))
                        }
                        (Some(tps), None) => format!(" · {tps:.0} t/s"),
                        _ => String::new(),
                    }
                ),
            );
        }
        out
    }
}

/// `https://user:pass@host:port/v1` → `host:port` (`#3188`: strip embedded URL userinfo).
fn endpoint_host(url: &str) -> String {
    let authority = url
        .split("://")
        .last()
        .unwrap_or(url)
        .split('/')
        .next()
        .unwrap_or(url);
    authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host)
        .to_string()
}

/// The width the panel's rule is drawn at, and the cells its label column spends (`#3052`).
///
/// One number for both, so a value cannot be wrapped to more cells than the row it is printed on.
const PANEL_WIDTH: usize = 72;
const PANEL_LABEL: usize = 13;

/// One row of the panel: a label column plus a value.
///
/// The prefix `emit` prints is `  ` + the ten-cell label + one space, which is [`PANEL_LABEL`] — the
/// same number the tools wrap gives up, so the two cannot drift apart (`#3052`).
fn emit(out: &mut String, style: &Style, label: &str, value: &str) {
    out.push_str(&format!(
        "  {} {value}\n",
        style.amber(&format!("{label:<10}"))
    ));
}

/// Break `text` on commas into lines of at most `width` characters, so a long tool list
/// stays readable instead of running off the edge of the terminal.
///
/// `#3052`: a single piece longer than `width` was pushed whole, so one over-long name put its
/// line past the edge anyway — the wrap only ever broke *between* pieces. A piece that will not
/// fit on a line of its own is cut here rather than left to run.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = String::new();
    for piece in text.split(", ") {
        if !line.is_empty() && line.chars().count() + 2 + piece.chars().count() > width {
            lines.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push_str(", ");
        }
        if piece.chars().count() > width {
            // Too long for a row of its own: the head fills this one and the rest continues on the
            // next, so nothing is dropped and nothing runs past the edge.
            let mut rest: Vec<char> = piece.chars().collect();
            while rest.len() > width {
                let head: String = rest.drain(..width).collect();
                if line.is_empty() {
                    lines.push(head);
                } else {
                    line.push_str(&head);
                    lines.push(std::mem::take(&mut line));
                }
            }
            if !rest.is_empty() {
                line = rest.iter().collect();
            }
            continue;
        }
        line.push_str(piece);
    }
    if !line.is_empty() {
        lines.push(line);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

/// The startup panel: what this process is, what it can do, and where it is pointed.
///
/// Sections are omitted when empty rather than shown as `(none)` — an empty plugin list is
/// not news, and a panel full of empty sections hides the parts that matter.
pub struct Panel {
    pub version: String,
    pub model: String,
    pub endpoint: String,
    pub profile: Option<String>,
    pub workspace: String,
    pub session: Option<String>,
    pub budget: usize,
    /// The model's own window when it is known and different from the budget — the rail is
    /// a share of it, and `budget 278k` deserves to say it is 85% of 327k. 0 = unknown.
    pub window: usize,
    /// Turns kept verbatim at the tail by the compaction policy; 0 = not known here, and then
    /// the policy line leaves the clause out rather than inventing one.
    pub keep: usize,
    /// `#2280`: whether `provider.context_budget_tokens` is the rail in force. Such a rail is
    /// honoured whatever `context.compact_at` says, so this row has to name it the way `/status`
    /// does — the panel called it a compaction budget and contradicted the other surface.
    pub rail_pinned: bool,
    /// The loop's own two numbers: how many turns a run gets and how many tool calls may
    /// run at once (0 turns = not known, and the row is omitted).
    pub max_iterations: usize,
    pub concurrency: usize,
    pub stream: bool,
    /// Whether the next turn answers every tool call itself (`--yes`, `[cli] approval = "auto"`,
    /// or `/yolo on`). On the panel because a session that has been answering everything for an
    /// hour must not look like one that has not.
    pub approvals: bool,
    /// `#593`: `[cli] approval = "smart"` — the aux route decides instead of a person. The row
    /// printed `ask` for it, so the one mode that settles calls *without* asking was the one mode
    /// the panel said was asking.
    pub judged: bool,
    /// The route chain, as [`Status::routes`].
    pub routes: Vec<RouteInfo>,
    pub pinned: bool,
    /// The role table, as [`Status::roles`].
    pub roles: Vec<RoleRoute>,
    pub tools: Vec<String>,
    pub plugins: Vec<String>,
    pub plugin_problems: Vec<String>,
}

impl Panel {
    pub fn render(&self, style: &Style) -> String {
        let rule = style.dim(&"─".repeat(72));
        let mut out = String::new();
        out.push_str(&format!(
            "\n  {} {}\n",
            style.amber("◐"),
            style.bold(&format!("eclipse {}", self.version))
        ));
        out.push_str(&format!(
            "  {}\n\n",
            style.dim(&format!(
                "{} · {} · {}{}",
                self.model,
                self.endpoint,
                if self.stream { "stream" } else { "no stream" },
                match &self.profile {
                    Some(p) => format!(" · profile {p}"),
                    None => String::new(),
                }
            ))
        ));
        out.push_str(&format!("{rule}\n"));

        if self.pinned || self.routes.len() > 1 {
            emit(
                &mut out,
                style,
                "routes",
                &chain_line(&self.routes, self.pinned),
            );
            for r in &self.routes {
                out.push_str(&format!(
                    "  {}{}: {}\n",
                    " ".repeat(11),
                    r.label_line(),
                    r.model
                ));
            }
        }
        if let Some(roles) = roles_line(&self.roles) {
            emit(&mut out, style, "roles", &roles);
        }
        if !self.tools.is_empty() {
            let body = format!("({}) {}", self.tools.len(), self.tools.join(", "));
            // `#3052`: the list was wrapped to 76 cells and drawn behind a 13-cell prefix (`  `, the
            // ten-cell label column and its space), so a long tool list ran 17 cells past the
            // seventy-two-cell rule above it. The wrap is what is left of the rule, not a number
            // picked beside it.
            let mut lines = wrap(&body, PANEL_WIDTH - PANEL_LABEL);
            let head = lines.remove(0);
            emit(&mut out, style, "tools", &head);
            for extra in lines {
                out.push_str(&format!("  {}{extra}\n", " ".repeat(PANEL_LABEL - 2)));
            }
        }
        if !self.plugins.is_empty() {
            emit(&mut out, style, "plugins", &self.plugins.join(", "));
        }
        for problem in &self.plugin_problems {
            emit(&mut out, style, "", &style.yellow(problem));
        }
        // `#2280`: the same sentence `/status` uses, so a provider-pinned rail is not printed as a
        // compaction budget on the one surface a session starts with.
        let context = if self.rail_pinned {
            budget_line_pinned(self.budget, self.window, self.keep)
        } else {
            budget_line(self.budget, self.window, self.keep)
        };
        emit(&mut out, style, "context", &context);
        if self.max_iterations > 0 {
            emit(
                &mut out,
                style,
                "loop",
                &loop_line(self.max_iterations, self.concurrency),
            );
        }
        // Amber while it is on, and the plain word while it is not: the state that skips a
        // dangerous call is the one that has to catch the eye.
        let approvals = if self.approvals {
            style.amber("auto")
        } else if self.judged {
            style.amber("smart")
        } else {
            "ask".to_string()
        };
        emit(&mut out, style, "approvals", &approvals);
        emit(&mut out, style, "workspace", &self.workspace);
        emit(
            &mut out,
            style,
            "session",
            self.session.as_deref().unwrap_or("new"),
        );
        out.push_str(&format!("{rule}\n"));

        out.push_str(&format!(
            "  {}\n\n",
            style.dim(&format!(
                "{} tools{} · /help for commands · Ctrl-C stops a run, Ctrl-D exits",
                self.tools.len(),
                if self.plugins.is_empty() {
                    String::new()
                } else {
                    format!(" · {} plugins", self.plugins.len())
                }
            ))
        ));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain() -> Style {
        Style::plain()
    }

    /// `#3053`: the plain-CLI context bar painted its fill amber on every reading while the pane's
    /// own readout draws it dim until the prompt has gone past the tripwire and only then turns it
    /// warm — the same number, two surfaces of one release, disagreeing about what it looks like.
    /// `passed` is now the same `Reading::passed()` the pane reads.
    #[test]
    fn the_context_bar_warms_only_once_the_prompt_is_past_the_tripwire() {
        let style = Style::coloured();
        // A quiet reading: the fill is dim, the tripwire marker is still red — it is where
        // compaction starts, not a warning.
        let cool = marked_bar(&style, 0.1, 0.8, 20, false);
        assert!(
            cool.contains("\x1b[2m"),
            "the fill below the tripwire is not dim: {cool:?}"
        );
        assert!(
            !cool.contains("38;5;214"),
            "the fill below the tripwire is amber: {cool:?}"
        );
        assert!(
            cool.contains("\x1b[31m"),
            "the tripwire marker is gone: {cool:?}"
        );

        // Past it: the fill is amber, exactly as before.
        let warm = marked_bar(&style, 0.95, 0.8, 20, true);
        assert!(
            warm.contains("38;5;214"),
            "the fill past the tripwire is not amber: {warm:?}"
        );
        assert!(
            warm.contains("\x1b[31m"),
            "the tripwire marker is gone: {warm:?}"
        );

        // With no colour at all both are the bare bar: the marker is not lost, it is a character.
        let no_colour = marked_bar(&plain(), 0.95, 0.8, 20, true);
        assert!(
            !no_colour.contains('\x1b'),
            "a plain style emitted escapes: {no_colour:?}"
        );
        assert!(
            no_colour.contains(MARKER),
            "the tripwire marker is not in the plain bar: {no_colour:?}"
        );
    }

    /// Labels are padded to a column, so assertions about `label value` pairs collapse runs
    /// of spaces first rather than hard-coding the padding.
    fn flat(s: &str) -> String {
        s.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    fn chain() -> Vec<RouteInfo> {
        ["local", "big", "cloud"]
            .iter()
            .map(|n| RouteInfo {
                name: (*n).to_string(),
                label: (*n).to_string(),
                model: format!("{n}-model"),
                endpoint: format!("http://{n}:8080/v1"),
            })
            .collect()
    }

    /// `#264`: the effort the next request carries is on the line, it comes from the dial, and it
    /// shouts only while the session is the reason — a read-out that is always bright says nothing.
    #[test]
    fn the_effort_in_force_is_on_the_line_and_is_read_from_the_dial() {
        use eclipse_core::reasoning::Dial;

        let style = Style::plain();
        let mut s = Status::new("m", "h:1", 1000, "/w".into());
        assert!(
            !s.line(&style).contains("effort"),
            "nothing known, nothing claimed: {}",
            s.line(&style)
        );

        // The file's level: on the line, quiet.
        let dial = Dial::new(Some("low".into()));
        s.effort = Some(dial.in_force_report(None));
        let line = flat(&s.line(&style));
        assert!(line.contains("effort low"), "{line}");

        // `/reasoning high` moves the dial under a running status line, and the line follows — the
        // whole point of reading it here rather than from `[provider] reasoning_effort`.
        dial.set_session(Some("high".into()));
        s.effort = Some(dial.in_force_report(None));
        let line = flat(&s.line(&style));
        assert!(line.contains("effort high"), "{line}");
        assert!(
            s.effort.as_ref().unwrap().session,
            "and the line knows the session is why"
        );

        // `/status` says the same thing in words, including what the file wanted.
        let detail = flat(&s.detail(&style));
        assert!(
            detail.contains("reasoning high (this session; config.toml says low)"),
            "{detail}"
        );
    }

    #[test]
    fn status_shows_the_chain_with_the_model_each_route_serves() {
        let mut s = Status::new("local-model", "local:8080", 1000, "/w".into());
        s.routes = chain();
        let detail = flat(&s.detail(&plain()));
        assert!(
            detail.contains("routes local \u{2192} big \u{2192} cloud"),
            "{detail}"
        );
        assert!(detail.contains("big: big-model @ big:8080"), "{detail}");
    }

    #[test]
    fn status_says_what_hopped_after_a_run_and_nothing_before_one() {
        let mut s = Status::new("m", "h:1", 1000, "/w".into());
        s.routes = chain();
        assert!(!s.detail(&plain()).contains("last hop"));
        s.last_hops = vec![Hop {
            from: "local".into(),
            to: "big".into(),
            reason: "timeout".into(),
        }];
        let detail = flat(&s.detail(&plain()));
        assert!(
            detail.contains("last hop local \u{2192} big (timeout)"),
            "{detail}"
        );
    }

    #[test]
    fn a_lone_default_route_is_not_worth_a_row() {
        let mut s = Status::new("m", "h:1", 1000, "/w".into());
        s.routes = chain().into_iter().take(1).collect();
        assert!(!s.detail(&plain()).contains("routes"));
    }

    #[test]
    fn a_pinned_route_is_shown_as_pinned_with_no_fallback() {
        let mut s = Status::new("m", "h:1", 1000, "/w".into());
        s.routes = chain().into_iter().take(1).collect();
        s.pinned = true;
        let detail = flat(&s.detail(&plain()));
        assert!(
            detail.contains("routes local (pinned, no fallback)"),
            "{detail}"
        );
    }

    fn roles(aux: Option<&str>) -> Vec<RoleRoute> {
        eclipse_core::router::role_table(aux, None, None, None, None, "local", false)
    }

    /// `#226`: the panel is where a `--yes` run admits it, and `ask` is said plainly while `auto`
    /// is the one that catches the eye.
    #[test]
    fn the_panel_names_the_approval_mode_and_the_readout_only_mentions_auto() {
        let mut s = Status::new("m", "h:1", 1000, "/w".into());
        assert!(
            !s.line(&plain()).contains("approvals"),
            "an ordinary session stays as quiet as it was: {}",
            s.line(&plain())
        );
        s.approvals = true;
        assert!(
            s.line(&plain()).contains("approvals: auto"),
            "{}",
            s.line(&plain())
        );
        s.approvals = false;
        assert!(!s.line(&plain()).contains("approvals"));

        let mut panel = Panel {
            version: "0".into(),
            model: "m".into(),
            endpoint: "h:1".into(),
            profile: None,
            workspace: "/w".into(),
            session: None,
            budget: 1000,
            window: 0,
            keep: 0,
            rail_pinned: false,
            max_iterations: 0,
            concurrency: 0,
            stream: true,
            approvals: true,
            judged: false,
            routes: vec![],
            pinned: false,
            roles: vec![],
            tools: vec![],
            plugins: vec![],
            plugin_problems: vec![],
        };
        assert!(
            flat(&panel.render(&plain())).contains("approvals auto"),
            "{}",
            panel.render(&plain())
        );
        // `auto` is the state that skips a dangerous call; amber is how the panel says so. The
        // colour is forced on: a captured stdout is a pipe, and `for_stdout` would drop it.
        let coloured = Style::coloured();
        assert!(
            panel.render(&coloured).contains("\u{1b}[38;5;214mauto"),
            "amber while automatic: {:?}",
            panel.render(&coloured)
        );
        panel.approvals = false;
        let said = panel.render(&plain());
        assert!(flat(&said).contains("approvals ask"), "{said}");
        assert!(!said.contains("\u{1b}[38;5;214mauto"), "{said}");

        // `#593`: `smart` decides without a card, so it is named — the panel used to print `ask`
        // for it, which is the one thing it must never do.
        panel.judged = true;
        let said = panel.render(&plain());
        assert!(flat(&said).contains("approvals smart"), "{said}");
        assert!(
            panel.render(&coloured).contains("\u{1b}[38;5;214msmart"),
            "amber while a judge decides: {:?}",
            panel.render(&coloured)
        );
        panel.judged = false;
        assert!(flat(&panel.render(&plain())).contains("approvals ask"));
    }

    #[test]
    fn status_and_the_panel_name_the_roles_that_have_a_route_and_say_nothing_when_none_does() {
        let mut s = Status::new("m", "h:1", 1000, "/w".into());
        s.routes = chain();
        s.roles = roles(Some("cheap"));
        assert!(
            flat(&s.detail(&plain())).contains(
                "roles approver \u{2192} cheap, title \u{2192} cheap, judgement \u{2192} cheap"
            ),
            "{}",
            s.detail(&plain())
        );
        s.roles = roles(None);
        assert!(!s.detail(&plain()).contains("roles"));

        let mut panel = Panel {
            version: "0".into(),
            model: "m".into(),
            endpoint: "h:1".into(),
            profile: None,
            workspace: "/w".into(),
            session: None,
            budget: 0,
            window: 0,
            keep: 0,
            rail_pinned: false,
            max_iterations: 10,
            concurrency: 1,
            stream: true,
            approvals: false,
            judged: false,
            routes: chain(),
            pinned: false,
            roles: roles(Some("cheap")),
            tools: Vec::new(),
            plugins: Vec::new(),
            plugin_problems: Vec::new(),
        };
        assert!(
            flat(&panel.render(&plain())).contains(
                "roles approver \u{2192} cheap, title \u{2192} cheap, judgement \u{2192} cheap"
            ),
            "{}",
            panel.render(&plain())
        );
        panel.roles = roles(None);
        assert!(!panel.render(&plain()).contains("roles"));
    }

    #[test]
    fn the_roles_row_lists_only_the_roles_with_a_route_of_their_own() {
        // `#799`: one row per job. `aux` is the fallback for the three that can have a key of
        // their own, so a config that sets only `aux` says all three go there — which is true, and
        // is the fact a person needs before splitting them.
        let both = eclipse_core::router::role_table(
            Some("cheap"),
            Some("big"),
            None,
            None,
            None,
            "local",
            false,
        );
        assert_eq!(
            roles_line(&both).unwrap(),
            "approver \u{2192} cheap, title \u{2192} cheap, judgement \u{2192} cheap, delegate \u{2192} big"
        );
        // A split: the verdicts stay on the housekeeping route, titles go somewhere cheaper.
        let split = eclipse_core::router::role_table(
            Some("cheap"),
            Some("big"),
            None,
            Some("tiny"),
            None,
            "local",
            false,
        );
        assert_eq!(
            roles_line(&split).unwrap(),
            "approver \u{2192} cheap, title \u{2192} tiny, judgement \u{2192} cheap, delegate \u{2192} big"
        );
        let delegate_only =
            eclipse_core::router::role_table(None, Some("big"), None, None, None, "local", false);
        assert_eq!(roles_line(&delegate_only).unwrap(), "delegate \u{2192} big");
        assert_eq!(roles_line(&roles(None)), None);
    }

    #[test]
    fn a_pinned_run_says_its_roles_are_pinned_rather_than_configured() {
        // The config asks for `cheap` and `big`; `--route local` wins, and the line must say so
        // rather than quietly reporting the routes that were overruled.
        let pinned = eclipse_core::router::role_table(
            Some("cheap"),
            Some("big"),
            None,
            None,
            None,
            "local",
            true,
        );
        assert_eq!(
            roles_line(&pinned).unwrap(),
            "approver \u{2192} local (pinned), title \u{2192} local (pinned), judgement \u{2192} local (pinned), delegate \u{2192} local (pinned)"
        );
        assert!(pinned.iter().all(|r| !r.set && r.pinned));
    }

    #[test]
    fn the_startup_panel_shows_the_chain_when_there_is_one() {
        let panel = Panel {
            version: "0".into(),
            model: "local-model".into(),
            endpoint: "http://local:8080/v1".into(),
            profile: None,
            workspace: "/w".into(),
            session: None,
            budget: 0,
            window: 0,
            keep: 0,
            rail_pinned: false,
            max_iterations: 10,
            concurrency: 1,
            stream: true,
            approvals: false,
            judged: false,
            routes: chain(),
            pinned: false,
            roles: Vec::new(),
            tools: Vec::new(),
            plugins: Vec::new(),
            plugin_problems: Vec::new(),
        };
        let shown = flat(&panel.render(&plain()));
        assert!(
            shown.contains("routes local \u{2192} big \u{2192} cloud"),
            "{shown}"
        );
        assert!(shown.contains("cloud: cloud-model"), "{shown}");
    }

    #[test]
    fn the_model_follows_the_route_that_answered_and_returns_when_a_run_does_not_hop() {
        let mut s = Status::new("local-model", "local:8080", 1000, "/w".into());
        s.routes = chain();
        s.record_hops(vec![Hop {
            from: "local".into(),
            to: "big".into(),
            reason: "timeout".into(),
        }]);
        assert_eq!(
            (s.model.as_str(), s.endpoint.as_str()),
            ("big-model", "big:8080")
        );
        s.record_hops(Vec::new());
        assert_eq!(
            (s.model.as_str(), s.endpoint.as_str()),
            ("local-model", "local:8080")
        );
        assert!(s.last_hops.is_empty());
    }

    #[test]
    fn the_policy_line_names_the_threshold_and_what_is_kept() {
        assert_eq!(
            budget_line(278_528, 327_680, 20),
            "budget 279K of 328K window · compacts at 85% · keeps last 20 turns verbatim"
        );
        assert_eq!(
            budget_line(0, 327_680, 20),
            "window 328K · compaction off",
            "compact_at = 0 says so rather than hiding behind `no budget set`"
        );
        assert_eq!(budget_line(0, 0, 0), "no budget set");
        assert_eq!(
            budget_line(200_000, 0, 0),
            "budget 200K · window unknown",
            "a rail with no window is stated as such"
        );
        assert_eq!(
            budget_line(131_072, 131_072, 1),
            "budget 131K of 131K window"
        );
    }

    #[test]
    fn durations_read_like_a_person_wrote_them() {
        assert_eq!(short_duration(0), "0.0s");
        assert_eq!(short_duration(8330), "8.3s");
        assert_eq!(short_duration(42_000), "42s");
        assert_eq!(short_duration(95_000), "1m35s");
        assert_eq!(short_duration(3_700_000), "1h01m");
    }

    #[test]
    fn a_fresh_status_admits_it_knows_nothing() {
        let s = Status::new("m", "h/v1", 1000, "/w".into());
        let line = s.line(&plain());
        // `#3027`: nothing measured, so no gauge and no denominator — just `ctx --`.
        assert!(line.contains("ctx --"), "{line}");
        assert!(
            !line.contains("--/1.0K"),
            "no denominator against a count nobody measured: {line}"
        );
        assert!(!line.contains("t/s"), "no speed before a turn: {line}");
        assert!(!line.contains("↺"), "no cache claim before a turn: {line}");
    }

    #[test]
    fn the_line_shows_context_fill_speed_and_cache() {
        let mut s = Status::new("inkling-2-mini", "127.0.0.1:18045", 327_680, "/w".into());
        s.record(TurnUsage {
            prompt_tokens: Some(23_100),
            completion_tokens: Some(120),
            total_tokens: Some(23_220),
            cached_tokens: Some(19_000),
            prompt_ms: Some(400),
            completion_ms: Some(8_000),
            latency_ms: 8_400,
            ttft_ms: Some(900),
        });
        let line = s.line(&plain());
        assert!(line.contains("23.1K/328K"), "{line}");
        let percent = format!(
            "{}%",
            (23100.0_f64 / 327_680.0_f64 * 100.0_f64).round() as i64
        );
        assert!(line.contains(&percent), "expected {percent} in {line}");
        assert!(line.contains("8.4s"), "{line}");
        assert!(line.contains("15 t/s"), "120 tokens in 8 s: {line}");
        assert!(!line.contains('↑'), "`↑` means one thing per line: {line}");
        assert!(line.contains("↺19.0K (82%)"), "{line}");
        assert!(line.contains("first 0.9s"), "{line}");
    }

    /// `#2439`: the row printed `(100%)` for a cache that was 546 tokens short, because the share
    /// was rounded to whole percent. `100%` here means nothing was prefilled.
    #[test]
    fn a_nearly_warm_cache_does_not_print_as_a_full_hit() {
        let mut s = Status::new("m", "h:1", 327_680, "/w".into());
        s.record(TurnUsage {
            prompt_tokens: Some(128_674),
            completion_tokens: Some(537),
            total_tokens: Some(129_211),
            cached_tokens: Some(128_128),
            prompt_ms: Some(400),
            completion_ms: Some(6_000),
            latency_ms: 6_400,
            ttft_ms: Some(900),
        });
        let line = s.line(&plain());
        assert!(line.contains("↺128K (99.6%)"), "{line}");
        assert!(
            !line.contains("(100%)"),
            "546 prompt tokens were prefilled fresh: {line}"
        );

        // The whole prompt from the cache is the one case that prints `100%`.
        let mut warm = Status::new("m", "h:1", 327_680, "/w".into());
        warm.record(TurnUsage {
            prompt_tokens: Some(1000),
            cached_tokens: Some(1000),
            latency_ms: 100,
            ..Default::default()
        });
        let line = warm.line(&plain());
        assert!(line.contains("↺1.0K (100%)"), "{line}");

        // And the panel's session row uses the same arithmetic, not a rounding of its own.
        let detail = flat(&s.detail(&plain()));
        assert!(detail.contains("cache 99.6%"), "{detail}");
    }

    #[test]
    fn a_silent_server_shows_dashes_not_zeros() {
        let mut s = Status::new("m", "h", 0, "/w".into());
        s.record(TurnUsage {
            latency_ms: 1200,
            ..Default::default()
        });
        let line = s.line(&plain());
        assert!(line.contains("ctx --"), "{line}");
        assert!(line.contains("1.2s"), "{line}");
        assert!(!line.contains("0 t/s"), "no invented speed: {line}");
    }

    #[test]
    fn totals_appear_once_there_is_more_than_one_turn() {
        let mut s = Status::new("m", "h", 1000, "/w".into());
        let u = TurnUsage {
            prompt_tokens: Some(100),
            completion_tokens: Some(10),
            ..Default::default()
        };
        s.record(u.clone());
        assert!(!s.line(&plain()).contains("Σ"));
        s.record(u);
        let line = s.line(&plain());
        assert!(line.contains("Σ 200/20"), "{line}");
    }

    /// `#3007`: a judgement pass, a session title and a smart approval are provider requests with
    /// a model behind them. Their tokens were spent and reported nowhere — the aux provider's
    /// usage slot was never drained. Now they reach the same readout, named so they are not
    /// mistaken for the turn's own spend, and a session that spent nothing on its own behalf is
    /// byte-identical to before.
    #[test]
    fn the_housekeeping_spend_is_named_separately_and_only_when_there_is_some() {
        let mut s = Status::new("m", "h", 1000, "/w".into());
        // Nothing on the agent's own behalf: no clause at all.
        let before = s.line(&plain());
        assert!(
            !before.contains("aux"),
            "no aux clause with no spend: {before}"
        );

        // A run that spent a judgement pass and a title: both are reported, named `aux`.
        let mut aux = eclipse_core::usage::UsageTotals::default();
        aux.add(&TurnUsage {
            prompt_tokens: Some(1_200),
            completion_tokens: Some(400),
            ..Default::default()
        });
        aux.add(&TurnUsage {
            prompt_tokens: Some(300),
            completion_tokens: Some(20),
            ..Default::default()
        });
        s.adopt_aux(aux);
        let line = s.line(&plain());
        assert!(line.contains("aux 1.5K/420"), "{line}");
        assert!(
            s.totals.turns == 0,
            "the housekeeping spend is not the turn's own: {}",
            s.totals.turns
        );

        // An aux route that measured nothing adds no clause and no zero.
        let mut silent = eclipse_core::usage::UsageTotals::default();
        silent.add(&TurnUsage::default());
        s.adopt_aux(silent);
        let line = s.line(&plain());
        assert!(
            !line.contains("aux"),
            "a silent aux route prints nothing: {line}"
        );
    }

    /// `#3046`: a server that reports an explicit zero usage left `Σ ↑0 · ↓0` on the line, which
    /// says nothing was consumed rather than nothing was reported — the TUI chip guards this
    /// since `#2903`, and the plain line did not.
    #[test]
    fn a_zero_reported_usage_prints_no_totals() {
        let mut s = Status::new("m", "h", 1000, "/w".into());
        let zeros = TurnUsage {
            prompt_tokens: Some(0),
            completion_tokens: Some(0),
            latency_ms: 800,
            ..Default::default()
        };
        s.record(zeros.clone());
        s.record(zeros);
        assert_eq!(s.totals.turns, 2, "two turns were counted");
        let line = s.line(&plain());
        assert!(
            line.contains("0.8s"),
            "the turn is still on the line: {line}"
        );
        assert!(
            !line.contains('Σ'),
            "no zero totals from a server that counted nothing: {line}"
        );
    }

    /// `#3039`: the pinned-rail sentences carried the source indentation of the literal they were
    /// written in, so `/status` printed a 14-space hole mid-sentence.
    #[test]
    fn a_pinned_rail_sentence_has_no_embedded_gap() {
        for line in [
            budget_line_pinned(131_072, 0, 1),
            budget_line_pinned(131_072, 131_072, 1),
            budget_line_pinned(100_000, 200_000, 3),
        ] {
            assert!(!line.contains("  "), "unexpected gap in: {line:?}");
            // `#3050`: the key name was wrapped in markdown backticks on a plain-text row.
            assert!(!line.contains('`'), "no markdown on a status row: {line:?}");
        }
    }

    #[test]
    fn the_panel_lists_tools_plugins_and_problems() {
        let panel = Panel {
            version: "0.1.0".into(),
            model: "m".into(),
            endpoint: "127.0.0.1:18045/v1".into(),
            profile: Some("work".into()),
            workspace: "/w".into(),
            session: None,
            budget: 327_680,
            window: 0,
            keep: 0,
            rail_pinned: false,
            max_iterations: 10,
            concurrency: 3,
            stream: true,
            approvals: false,
            judged: false,
            routes: vec![],
            roles: vec![],
            pinned: false,
            tools: vec!["read_file".into(), "shell".into()],
            plugins: vec!["git-tools 0.1.0".into()],
            plugin_problems: vec!["plugin `broken`: api 99".into()],
        };
        let text = panel.render(&plain());
        assert!(text.contains("eclipse 0.1.0"), "{text}");
        assert!(text.contains("profile work"), "{text}");
        assert!(text.contains("(2) read_file, shell"), "{text}");
        assert!(text.contains("git-tools 0.1.0"), "{text}");
        assert!(
            text.contains("api 99"),
            "problems are shown, not hidden: {text}"
        );
        assert!(flat(&text).contains("budget 328K"), "{text}");
        assert!(flat(&text).contains("session new"), "{text}");
    }

    /// `#3052`: the tools list was wrapped to 76 cells and then drawn behind a 13-cell prefix, so a
    /// long list ran past the seventy-two-cell rule above it — and a single name longer than the
    /// wrap was pushed whole, so one over-long tool put its row past the edge on its own.
    #[test]
    fn no_line_of_the_panel_runs_past_its_rule() {
        let panel = Panel {
            version: "0.41.21".into(),
            model: "m".into(),
            endpoint: "h".into(),
            profile: None,
            workspace: "/w".into(),
            session: None,
            budget: 131_072,
            window: 0,
            keep: 0,
            rail_pinned: false,
            max_iterations: 0,
            concurrency: 1,
            stream: true,
            approvals: false,
            judged: false,
            routes: vec![],
            roles: vec![],
            pinned: false,
            // Twenty-five long names, one of them longer than a whole row on its own.
            tools: (0..25)
                .map(|i| format!("a_tool_with_a_rather_long_name_{i:02}"))
                .chain(std::iter::once(
                    "an_unreasonably_long_tool_name_that_cannot_fit_any_row_at_all_no_matter_what"
                        .to_string(),
                ))
                .collect(),
            plugins: vec![],
            plugin_problems: vec![],
        };
        let text = panel.render(&plain());
        // The rule itself is the measure: every other row has to fit inside it.
        let rule = text
            .lines()
            .find(|l| l.trim().chars().all(|c| c == '─') && !l.trim().is_empty())
            .expect("the panel draws its rule");
        let width = rule.trim().chars().count();
        assert_eq!(width, PANEL_WIDTH, "the rule's own width");
        for line in text.lines() {
            let cells = line.trim_end().chars().count();
            assert!(
                cells <= width,
                "{cells} cells past a {width}-cell rule: {line:?}"
            );
        }
        // Nothing is dropped either: the long name is still there, just cut across two rows.
        assert!(
            flat(&text).contains("an_unreasonably_long_tool_name"),
            "{text}"
        );
    }

    /// `#2280`/`#1304`: one run, one sentence. A budget pinned in `provider.context_budget_tokens`
    /// is honoured whatever `compact_at` says, so the startup panel printed `budget 131K of 131K
    /// window` for a rail `/status` was already calling a rail — the two surfaces describing one
    /// run differently, which is exactly what [`budget_line`]'s doc comment forbids.
    #[test]
    fn the_panel_describes_a_pinned_rail_the_way_status_does() {
        let panel = Panel {
            version: "0.1.0".into(),
            model: "m".into(),
            endpoint: "h".into(),
            profile: None,
            workspace: "/w".into(),
            session: None,
            budget: 131_072,
            window: 131_072,
            keep: 1,
            rail_pinned: true,
            max_iterations: 0,
            concurrency: 1,
            stream: true,
            approvals: false,
            judged: false,
            routes: vec![],
            roles: vec![],
            pinned: false,
            tools: vec![],
            plugins: vec![],
            plugin_problems: vec![],
        };
        let row = budget_line_pinned(panel.budget, panel.window, panel.keep);
        let shown = flat(&panel.render(&plain()));
        assert!(
            shown.contains(&flat(&format!("context {row}"))),
            "the panel prints the pinned sentence: {shown}"
        );
        assert!(
            !shown.contains("budget 131K of 131K window"),
            "and never the compaction wording: {shown}"
        );
    }

    #[test]
    fn the_panel_omits_empty_sections() {
        let panel = Panel {
            version: "0.1.0".into(),
            model: "m".into(),
            endpoint: "h".into(),
            profile: None,
            workspace: "/w".into(),
            session: Some("s1".into()),
            budget: 0,
            window: 0,
            keep: 0,
            rail_pinned: false,
            max_iterations: 0,
            concurrency: 1,
            stream: false,
            approvals: false,
            judged: false,
            routes: vec![],
            roles: vec![],
            pinned: false,
            tools: vec![],
            plugins: vec![],
            plugin_problems: vec![],
        };
        let text = panel.render(&plain());
        assert!(!text.contains("plugins"), "{text}");
        assert!(text.contains("no stream"), "{text}");
        assert!(text.contains("no budget set"), "{text}");
        assert!(
            !text.contains("loop"),
            "an unknown budget is left out, never invented: {text}"
        );
        assert!(flat(&text).contains("session s1"), "{text}");
    }

    #[test]
    fn the_detail_view_reports_timings_it_actually_has() {
        let mut s = Status::new("m", "h/v1", 1000, "/w".into());
        s.record(TurnUsage {
            prompt_tokens: Some(1000),
            completion_tokens: Some(50),
            total_tokens: Some(1050),
            cached_tokens: Some(900),
            prompt_ms: Some(250),
            completion_ms: Some(2000),
            latency_ms: 2400,
            ttft_ms: Some(300),
        });
        let text = s.detail(&plain());
        assert!(text.contains("prompt 1000 (900 cached)"), "{text}");
        assert!(text.contains("cache 90%"), "session cache ratio: {text}");
        assert!(
            text.contains("25 t/s"),
            "one rounding for one measurement: {text}"
        );
        assert!(text.contains("first token 0.3s"), "{text}");
    }

    #[test]
    fn the_workspace_is_home_relative() {
        let home = std::env::var("HOME").unwrap_or_default();
        let mut s = Status::new("m", "h", 0, format!("{home}/projects/x"));
        s.record(TurnUsage::default());
        if !home.is_empty() {
            assert!(
                s.line(&plain()).contains("~/projects/x"),
                "{}",
                s.line(&plain())
            );
        }
    }

    #[test]
    fn the_loop_line_names_the_budget_and_the_gate() {
        // One wording, used by the panel and `/status`, so the two can never disagree.
        assert_eq!(loop_line(10, 1), "10 turns · tools one at a time");
        assert_eq!(loop_line(1, 4), "1 turn · tools 4 at a time");
        assert_eq!(loop_line(3, 0), "3 turns · tools one at a time");
        // `#2902`: `[agent] max_iterations = "unlimited"` is `usize::MAX` all the way down to here,
        // and the row printed the sentinel as a turn count.
        assert_eq!(loop_line(usize::MAX, 1), "unlimited · tools one at a time");
        assert_eq!(loop_line(usize::MAX, 2), "unlimited · tools 2 at a time");
    }

    /// `#657`: the list is a segment of the line under the prompt — `plan 3/8 · next #550` — and a
    /// session that has no plan, or a plan with nothing in it, says nothing at all there.
    #[test]
    fn the_plan_is_a_segment_of_the_line_and_a_session_without_one_says_nothing() {
        use eclipse_core::plans::{Item, Plan, Status as Step};

        let style = plain();
        let mut s = Status::new("m", "h:1", 1000, "/w".into());
        assert!(
            !s.line(&style).contains("plan"),
            "no list, no word: {}",
            s.line(&style)
        );
        assert!(!s.detail(&style).contains("plan"));

        s.plan = Some(Plan {
            revision: 5,
            items: vec![
                Item::new("550", "#550 the array header", Step::Done),
                Item::new("551", "#551 the writer", Step::InProgress),
                Item::new("552", "#552 the panel", Step::Pending),
            ],
        });
        let line = flat(&s.line(&style));
        assert!(
            line.contains("plan 1/3 \u{00b7} next #551"),
            "the same words the panel and the dashboard use: {line}"
        );
        let detail = flat(&s.detail(&style));
        assert!(
            detail.contains("plan 1/3 \u{00b7} next #551 \u{00b7} revision 5"),
            "{detail}"
        );

        // A cleared plan is a plan with no rows: the line goes back to saying nothing.
        s.plan = Some(Plan::default());
        assert!(!s.line(&style).contains("plan"), "{}", s.line(&style));
    }
}
