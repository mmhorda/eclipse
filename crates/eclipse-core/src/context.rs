//! Context-window management: bound what is sent to the model per request.
//!
//! Sizes are **estimates** (characters / 4, rounded up, plus a few tokens of per-message
//! framing). Real tokenizers differ by model and language (CJK text and code are usually
//! far more tokens per character), so treat the budget as a coarse safety rail, not a
//! guarantee that the endpoint will accept the request.
//!
//! Trimming drops whole *turns* (a user message and everything the agent did in answer,
//! tool calls and their results included) from the oldest end, so a tool call is never
//! separated from its result. The system prompt and the tool definitions are always
//! sent, and the latest turn is always kept, even if it alone exceeds the budget. The
//! stored session is not modified; only the request is shortened.
//!
//! What replaces the dropped turns in the system prompt is the compiled handoff
//! ([`crate::compact`]) and, under it, [`compiled_tail`]'s note about what was left out. The
//! budget itself uses a character heuristic, so it is a rail rather than a promise: the
//! handoff's own size is bounded separately by `[context] handoff_chars`.

use crate::message::{Message, Role};

/// Rough per-message overhead (role, separators) in tokens.
const MESSAGE_OVERHEAD: usize = 4;

/// What one picture costs, before its description is counted.
///
/// A picture is not characters. The wire carries a data URL whose base64 length says nothing about
/// the tokens a model spends on the pixels — a 2 MB JPEG is 2.7 M characters and roughly a thousand
/// tokens — so counting the URL would overcharge by three orders of magnitude while counting nothing
/// (which is what this did) lets a native turn grow the window past the budget with no compaction
/// planned. A flat charge is coarse on purpose and errs high: the estimate only has to plan a
/// compaction before a request is refused.
const PICTURE_TOKENS: usize = 900;

/// The largest tool result that stays whole inside the protected tail (`#1315`).
///
/// A count of turns is not a size: one `verify` run's output is ~90 000 characters (~22 000
/// estimated tokens) and six of those turns are the whole rail, so the tail is bounded by a token
/// budget as well. Past this ceiling a result is sent as its head and its tail with a marker
/// naming what was left out — still readable, and honest about being cut.
pub const TAIL_RESULT_CEILING_TOKENS: usize = 2_000;

pub fn estimate_text_tokens(text: &str) -> usize {
    text.chars().count().div_ceil(4)
}

pub fn estimate_message_tokens(m: &Message) -> usize {
    let mut chars = m.content.as_deref().map_or(0, |c| c.chars().count());
    for call in &m.tool_calls {
        chars += call.id.chars().count()
            + call.function.name.chars().count()
            + call.function.arguments.chars().count();
    }
    let mut tokens = chars.div_ceil(4) + MESSAGE_OVERHEAD;
    for picture in &m.images {
        tokens += PICTURE_TOKENS;
        // The name rides in the request beside the picture, and a stored description is re-sent as
        // text on a turn that reads it (`#346`) — both are charged where they are spent.
        tokens += estimate_text_tokens(&picture.name);
        if let Some(seen) = &picture.seen {
            tokens += estimate_text_tokens(seen);
        }
    }
    tokens
}

/// What [`trim_to_budget`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Trimmed {
    pub turns: usize,
    pub messages: usize,
}

/// The note placed in the system prompt in place of dropped turns.
pub fn trim_note(t: Trimmed) -> String {
    format!(
        "[trimmed {} older turn{} ({} message{}) to fit the context budget; \
         earlier conversation is not shown]",
        t.turns,
        if t.turns == 1 { "" } else { "s" },
        t.messages,
        if t.messages == 1 { "" } else { "s" },
    )
}

/// The line under a compiled handoff: how much it stands in for, and that the handoff itself is
/// what replaced it — "earlier conversation is not shown" would be a lie once it is.
pub fn compiled_tail(t: Trimmed) -> String {
    format!(
        "[compiled {} older turn{} ({} message{}) into the handoff above; every [#N] row is still \
         in the session and one session_search away]",
        t.turns,
        if t.turns == 1 { "" } else { "s" },
        t.messages,
        if t.messages == 1 { "" } else { "s" },
    )
}

/// How many turns stay verbatim at the tail when a request has to be shortened. A turn is a user
/// message and everything the agent did in answer — and one turn can be a tool marathon — so this
/// is a ceiling on live state, not a guess at its size.
///
/// Twenty was too many to ship as a default: on a session that filled the rail on 2026-12-09 the
/// newest twenty turns measured 175 519 estimated tokens of a 278 528 rail, so a `/compress` that
/// promised to shrink the context left it at 87% and had nothing left it was allowed to drop. Six
/// is the recency window a person holds in their head, and it leaves the rest of the rail to the
/// handoff and to the turn that has not been written yet.
pub const DEFAULT_PROTECT_LAST_N: usize = 6;

/// Which parts of the history a request keeps once it no longer fits: the first turn
/// (the ask, verbatim — it is the goal, and a summary of it is a guess), the last
/// `protect_last_n` turns (the live state) and at most `tail_budget_tokens` of them, and
/// nothing in between.
///
/// `history[..head_end]` and `history[tail_start..]` are sent; `history[head_end..tail_start]`
/// is what does not fit — dropped by [`trim_to_budget`], compiled by the compaction pass.
/// Nothing is dropped when `tail_start == head_end` (including both zero, which is how "the
/// whole history fits" is spelled).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Windows {
    pub head_end: usize,
    pub tail_start: usize,
    /// Estimated tokens kept verbatim at the tail, the newest turn included (`#1315`).
    pub tail_tokens: usize,
    /// The token budget the tail was planned against: 0 is "no budget", and then the tail is
    /// bounded by `protect_last_n` alone, exactly as it was before `#1315`.
    pub tail_budget_tokens: usize,
    pub dropped: Trimmed,
}

impl Windows {
    /// True when a request would leave something out.
    pub fn drops_anything(&self) -> bool {
        self.tail_start > self.head_end
    }

    /// The turns that are not sent verbatim.
    pub fn dropped(&self) -> std::ops::Range<usize> {
        self.head_end..self.tail_start
    }
}

/// Turn starts: the index of every user message, and 0 if the history does not begin with
/// one (anything before the first user message belongs to the first turn).
fn turn_starts(history: &[Message]) -> Vec<usize> {
    let mut starts: Vec<usize> = history
        .iter()
        .enumerate()
        .filter(|(_, m)| m.role == Role::User)
        .map(|(i, _)| i)
        .collect();
    if starts.first() != Some(&0) {
        starts.insert(0, 0);
    }
    starts
}

fn turn_cost(history: &[Message], starts: &[usize], n: usize) -> usize {
    let end = starts.get(n + 1).copied().unwrap_or(history.len());
    history[starts[n]..end]
        .iter()
        .map(estimate_message_tokens)
        .sum()
}

/// Plan the three windows for one request. Pure arithmetic, no messages are built.
///
/// A `budget_tokens` of 0 disables it all; `fixed_tokens` (the tool definitions) counts
/// against the budget. A history that fits is sent untouched. Past the budget the tail is
/// filled newest-first — at most `protect_last_n` turns — and the first turn is kept when
/// there is room for both.
///
/// The tail has priority, with one reservation: when the first turn costs no more than half
/// the budget it is paid for first, so a conversation with slack keeps its goal instead of
/// spending the last of it on one more recent turn. A first turn that costs more than half
/// the budget is not reserved for — an enormous pasted prompt is not worth starving the live
/// state for — and the tail then takes what it can, which is the oldest-turns-go behaviour
/// this replaced. A turn is never split, so a tool call cannot be separated from its result.
/// The plan a manual compaction asks for: keep the first turn and the newest `protect_last_n`
/// turns verbatim and replace everything between them with the handoff, whether or not the
/// request would have fitted. It is the same calculation with the *rail* taken out of the
/// decision, which is why it cannot drift from [`plan_windows`].
///
/// `tail_budget_tokens` still applies, and that is deliberate (`#1315`): `/compress` is asked for
/// when the tail is what does not fit, so a forced compaction that kept every one of
/// `protect_last_n` turns regardless of what they cost would be the very failure it is called to
/// fix. The newest turn is always kept, whatever it costs.
pub fn plan_forced(
    system: &Message,
    history: &[Message],
    protect_last_n: usize,
    tail_budget_tokens: usize,
) -> Windows {
    // No rail at all, rather than an enormous one: the planner answers "drop nothing" when the
    // history fits, and half of `usize::MAX` is a number no real history reaches — which is how a
    // forced compaction came to be a no-op (`#562`).
    plan(
        system,
        history,
        0,
        0,
        protect_last_n,
        tail_budget_tokens,
        true,
    )
}

pub fn plan_windows(
    system: &Message,
    history: &[Message],
    budget_tokens: usize,
    fixed_tokens: usize,
    protect_last_n: usize,
    tail_budget_tokens: usize,
) -> Windows {
    plan(
        system,
        history,
        budget_tokens,
        fixed_tokens,
        protect_last_n,
        tail_budget_tokens,
        false,
    )
}

/// The one planner, with `forced` as the only difference between the two callers.
///
/// `forced` is a manual compaction: the person asked for it, so the budget does not get a vote —
/// the head and the newest `protect_last_n` turns are kept and everything between them goes,
/// whatever the history costs. Everything else (which turns count as a turn, that a turn is never
/// split, that a `protect_last_n` of 0 still keeps one) is shared, which is what keeps the two
/// paths from drifting.
fn plan(
    system: &Message,
    history: &[Message],
    budget_tokens: usize,
    fixed_tokens: usize,
    protect_last_n: usize,
    tail_budget_tokens: usize,
    forced: bool,
) -> Windows {
    let nothing = Windows::default();
    if history.is_empty() || (!forced && budget_tokens == 0) {
        return nothing;
    }
    let used = estimate_message_tokens(system) + fixed_tokens;
    let total: usize = history.iter().map(estimate_message_tokens).sum();
    if !forced && used + total <= budget_tokens {
        return nothing;
    }
    let starts = turn_starts(history);
    // One turn is the whole conversation: the latest turn is never sacrificed, so there is
    // nothing to choose between.
    if starts.len() < 2 {
        return nothing;
    }

    let first_end = starts[1];
    let head_cost: usize = history[..first_end]
        .iter()
        .map(estimate_message_tokens)
        .sum();
    // The ask is paid for first only when it is not the whole point of the budget — and always,
    // when a person asked for the compaction instead of the budget.
    let reserve = if forced || head_cost * 2 <= budget_tokens {
        head_cost
    } else {
        0
    };

    let mut tail_start = history.len();
    let mut tail_used = used;
    let mut tail_spend = 0usize;
    let keep = protect_last_n.max(1);
    for n in (0..starts.len()).rev() {
        if starts.len() - n > keep {
            break;
        }
        let cost = turn_cost(history, &starts, n);
        // The newest turn is kept unconditionally; older ones only while they fit — in the
        // request's rail, and in the tail's own token budget (`#1315`), whichever ends first.
        if tail_start != history.len() {
            if tail_budget_tokens > 0 && tail_spend + cost > tail_budget_tokens {
                break;
            }
            if !forced && tail_used + cost + reserve > budget_tokens {
                break;
            }
        }
        tail_used += cost;
        tail_spend += cost;
        tail_start = starts[n];
    }

    let head_end = if reserve > 0
        && first_end <= tail_start
        && (forced || head_cost + tail_used <= budget_tokens)
    {
        first_end
    } else {
        0
    };
    if head_end >= tail_start {
        return nothing;
    }
    Windows {
        head_end,
        tail_start,
        tail_tokens: tail_spend,
        tail_budget_tokens,
        dropped: Trimmed {
            turns: starts
                .iter()
                .filter(|&&s| s >= head_end && s < tail_start)
                .count(),
            messages: tail_start - head_end,
        },
    }
}

/// The request messages: `system` (with `note` appended when given), the head of the history
/// and then the tail, with the dropped middle left out.
pub fn assemble(
    system: &Message,
    history: &[Message],
    windows: Windows,
    note: Option<&str>,
) -> Vec<Message> {
    let mut sys = system.clone();
    if let Some(note) = note {
        sys.content = Some(match sys.content.take() {
            Some(c) if !c.is_empty() => format!("{c}\n\n{note}"),
            _ => note.to_string(),
        });
    }
    let head = &history[..windows.head_end.min(history.len())];
    let tail = &history[windows.tail_start.min(history.len())..];
    let mut v = Vec::with_capacity(1 + head.len() + tail.len());
    v.push(sys);
    v.extend_from_slice(head);
    // `#1315`: inside the protected tail one tool result can be most of the window. Past the
    // ceiling it is sent as its head and its tail with a marker naming the omission. Only when a
    // tail budget is in force — `protect_last_tokens = 0` has to mean exactly what 0.27.0 did.
    let demote = windows.tail_budget_tokens > 0 && windows.drops_anything();
    for message in tail {
        if demote && message.role == Role::Tool && message.images.is_empty() {
            v.push(demoted_tool_result(message));
        } else {
            v.push(message.clone());
        }
    }
    v
}

/// One tool result, cut to its head and its tail, with a marker naming what was left out.
///
/// The ceiling is charged the way the planner charges, so a result that only just fits is
/// untouched. The marker is paid for out of the same ceiling: a trim larger than the thing it
/// trims is not a trim.
fn demoted_tool_result(message: &Message) -> Message {
    let Some(text) = message.content.as_deref() else {
        return message.clone();
    };
    if estimate_message_tokens(message) <= TAIL_RESULT_CEILING_TOKENS {
        return message.clone();
    }
    let budget_chars = TAIL_RESULT_CEILING_TOKENS * 4;
    let total = text.chars().count();
    // Room for the marker, which names both counts; the head keeps three quarters of what is left.
    // Generous on purpose: the estimate adds a per-message overhead, and a trim that lands two
    // tokens over its own ceiling is not a bound.
    const MARKER_CHARS: usize = 256;
    let keep_chars = budget_chars.saturating_sub(MARKER_CHARS);
    let head_len = keep_chars * 3 / 4;
    let tail_len = keep_chars - head_len;
    let head: String = text.chars().take(head_len).collect();
    let tail: String = text
        .chars()
        .rev()
        .take(tail_len)
        .collect::<Vec<char>>()
        .into_iter()
        .rev()
        .collect();
    let marker = format!(
        "\n…[tool result cut to fit the verbatim tail: kept the first {head_len} and the last \
         {tail_len} of {total} characters; the middle is in the session transcript — re-read it \
         with read_file or a narrower command]…\n"
    );
    let mut out = message.clone();
    out.content = Some(format!("{head}{marker}{tail}"));
    out
}

/// Build the request messages: `system`, then as many of the most recent turns of
/// `history` as fit in `budget_tokens` (after `fixed_tokens`, e.g. the tool definitions).
/// A `budget_tokens` of 0 disables trimming. When turns are dropped the system message
/// gets a [`trim_note`] appended, so the model knows the conversation is incomplete.
pub fn trim_to_budget(
    system: &Message,
    history: &[Message],
    budget_tokens: usize,
    fixed_tokens: usize,
) -> (Vec<Message>, Trimmed) {
    let windows = plan_windows(
        system,
        history,
        budget_tokens,
        fixed_tokens,
        DEFAULT_PROTECT_LAST_N,
        0,
    );
    let note = windows.drops_anything().then(|| trim_note(windows.dropped));
    (
        assemble(system, history, windows, note.as_deref()),
        windows.dropped,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::{FunctionCall, ToolCall};

    fn call(id: &str) -> Message {
        Message::assistant_tool_calls(
            None,
            vec![ToolCall {
                id: id.into(),
                kind: "function".into(),
                function: FunctionCall {
                    name: "shell".into(),
                    arguments: "{}".into(),
                },
            }],
        )
    }

    /// `n` turns of user / tool call / tool result / assistant, each text 40 chars.
    fn history(n: usize) -> Vec<Message> {
        let pad = "x".repeat(40);
        (0..n)
            .flat_map(|i| {
                [
                    Message::user(format!("q{i} {pad}")),
                    call(&format!("c{i}")),
                    Message::tool_result(format!("c{i}"), format!("r{i} {pad}")),
                    Message::assistant(format!("a{i} {pad}")),
                ]
            })
            .collect()
    }

    fn total(msgs: &[Message]) -> usize {
        msgs.iter().map(estimate_message_tokens).sum()
    }

    /// `#562`: a manual compaction was a no-op. `plan_forced` handed the planner a budget of
    /// `usize::MAX / 2`, and the planner answers "drop nothing" when the history fits — which every
    /// real history does at half of `usize::MAX` — so `/compress` and the dashboard's compaction
    /// threw nothing away. There was no test on the forced path at all, which is why the gate could
    /// not see it.
    #[test]
    fn a_forced_plan_drops_the_middle_of_a_history_that_fits_any_budget() {
        let history = history(4);
        let system = Message::system("sys");

        // The ordinary plan on a budget this history fits: nothing to do.
        assert!(!plan_windows(&system, &history, 1_000_000, 0, 2, 0).drops_anything());

        // Forced: the first turn and the newest two are kept, the turn between them goes.
        let forced = plan_forced(&system, &history, 2, 0);
        assert!(forced.drops_anything(), "a forced plan drops: {forced:?}");
        assert_eq!(forced.head_end, 4, "the first turn is kept whole");
        assert_eq!(forced.tail_start, 8, "the newest two turns are kept");
        assert_eq!(forced.dropped.turns, 1);
        assert_eq!(forced.dropped.messages, 4, "one turn is four messages");

        let kept = assemble(&system, &history, forced, None);
        assert_eq!(kept.len(), 1 + 4 + 8, "system, head, tail");
        assert!(kept[1].content.as_deref().unwrap_or("").starts_with("q0"));
        assert!(kept[5].content.as_deref().unwrap_or("").starts_with("q2"));
    }

    /// A forced plan on a history with nothing between the head and the tail has nothing to do, and
    /// says so rather than reporting a compaction that did not happen.
    #[test]
    fn a_forced_plan_of_two_turns_drops_nothing() {
        let history = history(2);
        let system = Message::system("sys");
        let forced = plan_forced(&system, &history, 2, 0);
        assert!(!forced.drops_anything(), "{forced:?}");
        assert_eq!(assemble(&system, &history, forced, None).len(), 1 + 8);
    }

    #[test]
    fn a_forced_plan_of_an_empty_history_is_empty() {
        let system = Message::system("sys");
        assert!(!plan_forced(&system, &[], 3, 0).drops_anything());
    }

    #[test]
    fn estimate_is_chars_over_four() {
        assert_eq!(estimate_text_tokens(""), 0);
        assert_eq!(estimate_text_tokens("abcd"), 1);
        assert_eq!(estimate_text_tokens("abcde"), 2);
        assert_eq!(estimate_text_tokens("ééééé"), 2, "counts chars, not bytes");
        let m = Message::user("a".repeat(40));
        assert_eq!(estimate_message_tokens(&m), 10 + MESSAGE_OVERHEAD);
        assert!(estimate_message_tokens(&call("c1")) > MESSAGE_OVERHEAD);
    }

    #[test]
    fn disabled_budget_sends_everything() {
        let h = history(5);
        let (msgs, t) = trim_to_budget(&Message::system("sys"), &h, 0, 0);
        assert_eq!(t, Trimmed::default());
        assert_eq!(msgs.len(), h.len() + 1);
        assert_eq!(msgs[0].content.as_deref(), Some("sys"));
    }

    #[test]
    fn within_budget_is_untouched() {
        let h = history(2);
        let (msgs, t) = trim_to_budget(&Message::system("sys"), &h, 100_000, 0);
        assert_eq!(t, Trimmed::default());
        assert_eq!(msgs[0].content.as_deref(), Some("sys"));
        assert_eq!(&msgs[1..], &h[..]);
    }

    /// Over budget, the middle goes: the ask stays (it is the goal), the newest turn stays
    /// (it is the live state), and the drops are named in the system prompt.
    #[test]
    fn the_middle_is_dropped_and_named_and_the_system_prompt_stays() {
        let h = history(6);
        let sys = Message::system("be helpful");
        let per_turn = total(&h[..4]);
        let budget = estimate_message_tokens(&sys) + per_turn * 2 + 5;
        let (msgs, t) = trim_to_budget(&sys, &h, budget, 0);
        assert_eq!(
            t,
            Trimmed {
                turns: 4,
                messages: 16
            }
        );
        assert_eq!(msgs.len(), 1 + 4 + 4, "the ask, then the newest turn");
        let sys_text = msgs[0].content.as_deref().unwrap();
        assert!(sys_text.starts_with("be helpful\n\n[trimmed 4 older turns (16 messages)"));
        assert_eq!(&msgs[1..5], &h[..4], "the ask, verbatim and whole");
        assert_eq!(&msgs[5..], &h[20..], "the newest turn, in order");
        assert_eq!(msgs[1].role, Role::User, "never starts mid-turn");
        assert_eq!(
            msgs[5].role,
            Role::User,
            "and never resumes mid-turn either"
        );
        assert!(total(&msgs[1..]) + estimate_message_tokens(&sys) <= budget);
    }

    #[test]
    fn tool_calls_stay_paired_with_their_results() {
        let h = history(8);
        for budget in (10..400).step_by(7) {
            let (msgs, _) = trim_to_budget(&Message::system("s"), &h, budget, 0);
            let calls: Vec<_> = msgs
                .iter()
                .flat_map(|m| m.tool_calls.iter().map(|c| c.id.clone()))
                .collect();
            let results: Vec<_> = msgs.iter().filter_map(|m| m.tool_call_id.clone()).collect();
            assert_eq!(calls, results, "budget {budget}");
        }
    }

    #[test]
    fn latest_turn_is_kept_even_when_over_budget() {
        let h = history(3);
        let (msgs, t) = trim_to_budget(&Message::system("s"), &h, 1, 0);
        assert_eq!(t.turns, 2);
        assert_eq!(&msgs[1..], &h[8..]);
        assert!(msgs[0]
            .content
            .as_deref()
            .unwrap()
            .contains("[trimmed 2 older turns"));
    }

    #[test]
    fn fixed_tokens_such_as_tool_specs_count_against_the_budget() {
        let h = history(4);
        let sys = Message::system("s");
        let budget = estimate_message_tokens(&sys) + total(&h) + 10;
        assert_eq!(trim_to_budget(&sys, &h, budget, 0).1, Trimmed::default());
        let (_, t) = trim_to_budget(&sys, &h, budget, total(&h[..8]));
        assert!(t.turns >= 2, "{t:?}");
    }

    #[test]
    fn single_turn_history_is_never_trimmed() {
        let h = history(1);
        let (msgs, t) = trim_to_budget(&Message::system("s"), &h, 1, 0);
        assert_eq!(t, Trimmed::default());
        assert_eq!(msgs.len(), 5);
    }

    #[test]
    fn plan_and_assemble_match_trim_to_budget() {
        let h = history(6);
        let sys = Message::system("s");
        let budget = estimate_message_tokens(&sys) + total(&h[..4]) * 2 + 5;
        let w = plan_windows(&sys, &h, budget, 0, DEFAULT_PROTECT_LAST_N, 0);
        assert_eq!(
            w,
            Windows {
                head_end: 4,
                tail_start: 20,
                tail_tokens: 52,
                tail_budget_tokens: 0,
                dropped: Trimmed {
                    turns: 4,
                    messages: 16
                }
            },
            "the ask and the newest turn; the middle pays"
        );
        let note = compiled_tail(w.dropped);
        let msgs = assemble(&sys, &h, w, Some(&note));
        assert_eq!(&msgs[1..5], &h[..4]);
        assert_eq!(&msgs[5..], &h[20..]);
        let text = msgs[0].content.as_deref().unwrap();
        assert!(
            text.starts_with("s\n\n[compiled 4 older turns (16 messages)")
                && text.contains("one session_search away"),
            "{text}"
        );
        assert!(
            text.contains("one session_search away"),
            "the note says how to reach what was left out: {text}"
        );
        let off = plan_windows(&sys, &h, 0, 0, DEFAULT_PROTECT_LAST_N, 0);
        assert_eq!(off, Windows::default());
        assert_eq!(assemble(&sys, &h, off, None)[0], sys);
        assert_eq!(assemble(&sys, &h, off, None).len(), h.len() + 1);
    }

    /// The ask survives when there is room for it: it is the goal, and a summary of a goal is
    /// a guess. The middle is what pays.
    #[test]
    fn the_first_turn_is_kept_when_the_tail_leaves_room_for_it() {
        let h = history(8);
        let sys = Message::system("s");
        // Room for the first turn plus four of the newest.
        let budget = estimate_message_tokens(&sys) + total(&h[..4]) * 5;
        let w = plan_windows(&sys, &h, budget, 0, DEFAULT_PROTECT_LAST_N, 0);
        assert_eq!(w.head_end, 4, "the first turn, whole");
        assert_eq!(w.tail_start, 16, "four of the newest turns: {w:?}");
        assert!(w.dropped.turns >= 1 && w.dropped.messages >= 4, "{w:?}");
        let msgs = assemble(&sys, &h, w, None);
        assert_eq!(&msgs[1..5], &h[..4], "the ask is verbatim");
        assert_eq!(&msgs[5..], &h[w.tail_start..], "then the tail");
        assert!(total(&msgs[1..]) + estimate_message_tokens(&sys) <= budget);
        // The drop is in the middle, never a prefix of what is sent.
        assert_eq!(msgs[1].content, h[0].content);
        assert_eq!(msgs.last().unwrap().content, h.last().unwrap().content);
    }

    /// `protect_last_n` bounds the tail even when the budget would pay for more.
    #[test]
    fn the_tail_is_at_most_protect_last_n_turns() {
        let h = history(10);
        let sys = Message::system("s");
        let budget = estimate_message_tokens(&sys) + total(&h) + 10; // everything fits
        let w = plan_windows(&sys, &h, budget, 0, 20, 0);
        assert_eq!(w, Windows::default(), "under budget nothing is dropped");

        let budget = estimate_message_tokens(&sys) + total(&h[..4]) * 5;
        let w = plan_windows(&sys, &h, budget, 0, 2, 0);
        assert_eq!(
            w.tail_start, 32,
            "two turns, whatever the budget could hold: {w:?}"
        );
    }

    /// When the head cannot be paid for, the old behaviour is what is left: drop the oldest
    /// turns and say so. Never a half turn.
    #[test]
    fn the_head_gives_way_rather_than_a_turn_being_split() {
        let h = history(4);
        let sys = Message::system("s");
        let budget = estimate_message_tokens(&sys) + total(&h[..4]) + 1;
        let w = plan_windows(&sys, &h, budget, 0, DEFAULT_PROTECT_LAST_N, 0);
        assert_eq!(w.head_end, 0, "{w:?}");
        assert_eq!(w.tail_start, 12, "one turn: the newest is never dropped");
        let calls: Vec<_> = assemble(&sys, &h, w, None)
            .iter()
            .flat_map(|m| m.tool_calls.iter().map(|c| c.id.clone()))
            .collect();
        let results: Vec<_> = assemble(&sys, &h, w, None)
            .iter()
            .filter_map(|m| m.tool_call_id.clone())
            .collect();
        assert_eq!(calls, results);
    }

    fn picture() -> crate::message::ImagePart {
        crate::message::ImagePart {
            name: "shot.png".into(),
            mime: "image/png".into(),
            url: "data:image/png;base64,AAAA".into(),
            seen: None,
        }
    }

    #[test]
    fn a_picture_is_charged_so_a_window_of_them_cannot_overflow_silently() {
        let mut with_picture = Message::user("q xxxx");
        let text_only = estimate_message_tokens(&with_picture);
        with_picture.images.push(picture());
        let charged = estimate_message_tokens(&with_picture);
        assert!(
            charged >= text_only + PICTURE_TOKENS,
            "a picture costs nothing, so a native turn full of them never plans a compaction: \
             {text_only} -> {charged}"
        );
        // A description that will be re-sent as text is charged on top of the pixels.
        let mut described = with_picture.clone();
        described.images[0].seen = Some("a screenshot of a dashboard ".repeat(10));
        assert!(estimate_message_tokens(&described) > charged);
    }

    #[test]
    fn a_history_of_pictures_plans_a_compaction_it_used_to_miss() {
        let mut h = history(16);
        for m in h.iter_mut().filter(|m| m.role == Role::User) {
            m.images.push(picture());
        }
        // The budget fits this history with the pictures free, which is what the estimator said
        // before: the plan was "send it all" and the request was refused instead of compacted.
        let text_chars: usize = total(&h) - 16 * PICTURE_TOKENS;
        let budget = text_chars + 200;
        let w = plan_windows(
            &Message::system("sys"),
            &h,
            budget,
            0,
            DEFAULT_PROTECT_LAST_N,
            0,
        );
        assert!(
            w.drops_anything(),
            "16 pictures were counted as free, so nothing was planned to be dropped"
        );
    }

    /// `turns` turns, each with one tool result of `result_chars` characters: the shape of a run
    /// that read a file and ran a gate every turn (`#1315`).
    fn turns_with_results(turns: usize, result_chars: usize) -> Vec<Message> {
        (0..turns)
            .flat_map(|i| {
                [
                    Message::user(format!("q{i}")),
                    call(&format!("c{i}")),
                    Message::tool_result(
                        format!("c{i}"),
                        format!("{}{i}", "r".repeat(result_chars)),
                    ),
                    Message::assistant(format!("a{i}")),
                ]
            })
            .collect()
    }

    /// `#1315`: six tool-heavy turns are not a size. Each result here is ~5 000 estimated tokens,
    /// so a 12 000-token tail budget can pay for two of them and the count of six stops meaning
    /// anything — which is exactly the case that used to overflow the rail before compaction ran.
    #[test]
    fn a_tail_of_heavy_turns_stops_at_its_token_budget() {
        let h = turns_with_results(8, 20_000);
        let w = plan_forced(&Message::system("s"), &h, 6, 12_000);
        assert!(w.drops_anything(), "{w:?}");
        assert_eq!(w.head_end, 4, "the ask is still kept whole");
        assert!(
            w.tail_tokens <= 12_000,
            "the tail spent {} of a 12 000 budget",
            w.tail_tokens
        );
        assert!(
            w.dropped.turns >= 3,
            "six heavy turns were kept regardless of what they cost: {w:?}"
        );
    }

    /// The other half: six small turns fit the same budget, so the count is what ends the tail and
    /// all six are planned — the budget must not shrink a tail that is cheap.
    #[test]
    fn a_tail_of_small_turns_keeps_all_six() {
        let h = turns_with_results(8, 200);
        let w = plan_forced(&Message::system("s"), &h, 6, 12_000);
        assert_eq!(w.tail_start, 8, "the newest six turns are the tail: {w:?}");
        assert_eq!(
            w.tail_tokens,
            total(&h[8..]),
            "the tail's spend is what those six turns cost"
        );
    }

    /// `#1315` item 3: inside the tail one result can be most of the window. Past the ceiling it
    /// is sent as its head and its tail with a marker naming the omission — still readable.
    #[test]
    fn a_tool_result_past_the_ceiling_is_demoted_with_a_marker() {
        let big = format!(
            "{}{}{}",
            "A".repeat(8_000),
            "B".repeat(52_000),
            "C".repeat(8_000)
        );
        let h = vec![
            Message::user("q0"),
            call("c0"),
            Message::tool_result("c0", "r0"),
            Message::assistant("a0"),
            Message::user("q1"),
            call("c1"),
            Message::tool_result("c1", "r1"),
            Message::assistant("a1"),
            Message::user("q2"),
            call("c2"),
            Message::tool_result("c2", big),
            call("c3"),
            Message::tool_result("c3", "a small result"),
            Message::assistant("a2"),
        ];
        let sys = Message::system("s");
        let w = plan_forced(&sys, &h, 1, 100_000);
        assert!(w.drops_anything(), "{w:?}");
        let sent = assemble(&sys, &h, w, None);
        let big_sent = sent
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some("c2"))
            .expect("the demoted result is still sent");
        let text = big_sent.content.as_deref().unwrap_or_default();
        assert!(
            text.contains("tool result cut to fit the verbatim tail"),
            "the marker must name the omission: {text:.200}"
        );
        assert!(
            text.contains("of 68000 characters"),
            "the marker names what was left out: {text:.200}"
        );
        assert!(
            text.starts_with('A') && text.ends_with('C'),
            "the head and the tail survive, so the result is still readable"
        );
        assert!(
            estimate_message_tokens(big_sent) <= TAIL_RESULT_CEILING_TOKENS + 8,
            "a demoted result costs {} tokens against a {TAIL_RESULT_CEILING_TOKENS} ceiling",
            estimate_message_tokens(big_sent)
        );
        let small_sent = sent
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some("c3"))
            .expect("the small result is sent");
        assert_eq!(
            small_sent.content.as_deref(),
            Some("a small result"),
            "a result under the ceiling is untouched"
        );
    }

    /// `protect_last_tokens = 0` is "no budget", and that has to mean *exactly* what 0.27.0 did:
    /// the count alone decides, and no result is demoted — an old config cannot get worse by
    /// being old.
    #[test]
    fn a_zero_tail_budget_plans_and_sends_what_the_turn_count_did() {
        let h = turns_with_results(8, 20_000);
        let sys = Message::system("s");
        let w = plan_forced(&sys, &h, 6, 0);
        assert_eq!(w.tail_start, 8, "six turns, whatever they cost: {w:?}");
        assert_eq!(w.tail_budget_tokens, 0);
        let sent = assemble(&sys, &h, w, None);
        let last = sent.last().expect("a message");
        assert!(
            !sent.iter().any(|m| m
                .content
                .as_deref()
                .is_some_and(|c| c.contains("tool result cut to fit"))),
            "no token budget must mean no demotion"
        );
        assert!(last.role == Role::Assistant);
    }
}
