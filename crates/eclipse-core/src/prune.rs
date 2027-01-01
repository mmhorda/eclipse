//! `#2683`: a deterministic prune stage between "the history fits" and "compile the whole middle
//! away".
//!
//! The only way a request got smaller was [`crate::context::plan_windows`] /
//! [`crate::context::plan_forced`], which picks a head and a tail and sends everything between them
//! to [`crate::compact::compile`]. That is a whole-range operation: the middle goes, a handoff
//! document replaces it, and the request's prefix is rewritten — so any warm server prefix cache is
//! lost and the handoff is then paid for on every later request of the session. A tool-heavy
//! session 30 000 estimated tokens over the rail paid all of that where 30 000 tokens of reclaim
//! were sitting in old tool results.
//!
//! So: a prune that costs no model call, runs before the planner, and hands the planner a smaller
//! history. Four passes, cheapest first, and every one of them spill-or-skip.
//!
//! **Nothing omitted is lost.** Eclipse's whole compaction design rests on "anything omitted is one
//! `[#N]` search away" (`crate::compact`), and a prune that cleared a result to a fixed sentence
//! would break that promise — so a shortened result's full original is written to a spill file
//! before the stub is committed, and the stub names the file **and** the row. A write that fails
//! leaves that result whole; the run does not fail.
//!
//! `#3005`: what stands in for the text is not a cut of it any more, when the call has a digest. A
//! result written by this build carries a one-line digest of what ran and how it went
//! (`crate::present::digest`, stored in `tool_digests`), and pass 3 replaces a shortened result with
//! that digest — still naming the spill file and the `[#N]` row, so the whole text is one read
//! away. A result with no digest, which is every session recorded before this build, is stubbed to
//! its head and its tail exactly as it was.
//!
//! Nothing here touches the store: this is the send-path copy, the same rule trimming and picture
//! eviction already follow.

use crate::context::{estimate_message_tokens, estimate_text_tokens};
use crate::message::{Message, Role};

/// The floors a prune commits on.
///
/// `min_reclaim_tokens` is the whole-prune gate: a prune that reclaims less than this changes the
/// request for no meaningful gain, so it does not happen. `pass_floor_tokens` is the per-pass gate:
/// a single pass that would reclaim less than this is skipped, so the prefix is not shuffled for a
/// marginal shortening.
///
/// There is no cross-turn "re-arm" state, and that is a consequence of `#2683`'s own shape: this
/// function is **pure and deterministic**, and it rewrites only the request. The same history
/// therefore produces the byte-identical request every turn, so re-running the prune is not a
/// prefix rewrite at all — there is nothing to re-commit. What *would* rewrite the prefix is a
/// partial prune whose gain is noise, and the per-pass floor is what stops that.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PruneConfig {
    /// Whether the prune runs at all. `false` is exactly today's behaviour.
    pub enabled: bool,
    /// Turns at the end of the history that are never touched, at any setting.
    pub protect_last_n: usize,
    /// Token ceiling for the protected tail (`#3254`): `0` = bound by `protect_last_n` alone
    /// (preserving legacy behavior); `> 0` caps protection at `protect_last_tokens` while always
    /// keeping the newest step (last assistant message + its tool results, or newest user turn).
    pub protect_last_tokens: usize,
    /// A tool result past this many estimated tokens is stubbed by pass 3 (`0` = no ceiling).
    pub tool_result_floor_tokens: usize,
    /// A `tool_calls[].function.arguments` past this many characters is cut by pass 2
    /// (`0` = off).
    pub arguments_ceiling_chars: usize,
    /// How many of the newest image-bearing tool results keep their pixels (pass 4).
    pub pictures_floor: usize,
    /// The whole-prune commit floor, in estimated tokens.
    pub min_reclaim_tokens: usize,
    /// The per-pass floor, in estimated tokens.
    pub pass_floor_tokens: usize,
}

impl Default for PruneConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            protect_last_n: crate::context::DEFAULT_PROTECT_LAST_N,
            protect_last_tokens: 0,
            tool_result_floor_tokens: 400,
            arguments_ceiling_chars: 2_000,
            pictures_floor: crate::context::PICTURE_FLOOR,
            min_reclaim_tokens: 500,
            pass_floor_tokens: 100,
        }
    }
}

/// What one prune did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Pruned {
    /// Estimated tokens the request lost.
    pub reclaimed: usize,
    /// Pass 1: older byte-identical tool results back-referenced to the newest copy.
    pub duplicates: usize,
    /// Pass 2: `tool_calls[].function.arguments` shortened.
    pub arguments_cut: usize,
    /// Pass 3: tool results stubbed to their head and tail.
    pub results_stubbed: usize,
    /// Pass 4: picture payloads retired from older tool results.
    pub pictures_retired: usize,
}

impl Pruned {
    /// True when nothing was shortened, so the caller can send the history as it stands.
    pub fn is_empty(&self) -> bool {
        self.duplicates == 0
            && self.arguments_cut == 0
            && self.results_stubbed == 0
            && self.pictures_retired == 0
    }
}

/// Where the whole text of something shortened goes: the caller owns the write, and answers the
/// file that holds it — `None` when the write failed, and then the caller leaves that message
/// whole.
///
/// A named type rather than a bare `&dyn Fn`, so the signature and the call site read as one thing.
pub type Spill<'a> = dyn Fn(&str, Option<u64>) -> Option<String> + 'a;

/// The digest each call's result was reduced to when it was produced, keyed by call id (`#3005`).
///
/// A map rather than a store handle: this file touches no I/O, and the same rule the spill follows
/// applies to it — the caller owns the read, the prune only consumes the answer. An empty map is a
/// session written before this build, and every pass then behaves exactly as it did before.
pub type Digests = std::collections::HashMap<String, String>;

/// Prune `history` for one request.
///
/// Returns the pruned history — a fresh `Vec`, the caller's slice untouched — and what was done.
/// `spill(text, seq)` writes `text` where a reader can find it and answers the path; `None` leaves
/// that message whole.
pub fn prune(history: &[Message], cfg: &PruneConfig, spill: &Spill<'_>) -> (Vec<Message>, Pruned) {
    prune_with_digests(history, cfg, spill, &Digests::new())
}

/// [`prune`], with each call's digest in hand (`#3005`).
///
/// The ONLY difference is what pass 3 writes in place of the text it shortened: a result that has
/// a digest is replaced by the digest, which is what ran and how it went, and the spill file and
/// the row are still named beside it. A result with no digest — a session recorded before this
/// build, a call whose digest could not be written — is stubbed to its head and tail exactly as it
/// was. Nothing else moves: the passes, their floors and the commit gate are the same.
pub fn prune_with_digests(
    history: &[Message],
    cfg: &PruneConfig,
    spill: &Spill<'_>,
    digests: &Digests,
) -> (Vec<Message>, Pruned) {
    let mut out: Vec<Message> = history.to_vec();
    if !cfg.enabled || out.is_empty() {
        return (out, Pruned::default());
    }
    let protected = protected_from_with_budget(&out, cfg.protect_last_n, cfg.protect_last_tokens);
    let before = total_tokens(&out);

    // Pass 1 — lossless, so no floor and no spill: two byte-identical tool results are one answer
    // printed twice, and the newest copy is the one that stays whole. It is the same words either
    // way, so it commits unconditionally — gating it would leave a duplicate standing in exchange
    // for no gain anybody had to pay for.
    let mut dedup = Pruned::default();
    dedup_tool_results(&mut out, protected, &mut dedup);
    let dedup_only = out.clone();

    // Passes 2–4 rewrite text, so each is gated on its own reclaim and each spills before it
    // commits. Together they are what the whole-prune commit floor is about: a prune that reclaims
    // less than the floor says so changes the request — and therefore any warm prefix cache — for
    // noise.
    let mut lossy = Pruned::default();
    if cfg.arguments_ceiling_chars > 0 {
        commit_pass(&mut out, &mut lossy, cfg.pass_floor_tokens, |h, d| {
            cut_arguments(h, protected, cfg.arguments_ceiling_chars, spill, d)
        });
    }
    if cfg.tool_result_floor_tokens > 0 {
        commit_pass(&mut out, &mut lossy, cfg.pass_floor_tokens, |h, d| {
            stub_results(
                h,
                protected,
                cfg.tool_result_floor_tokens,
                spill,
                digests,
                d,
            )
        });
    }
    commit_pass(&mut out, &mut lossy, cfg.pass_floor_tokens, |h, d| {
        retire_pictures(h, protected, cfg.pictures_floor, d)
    });

    let reclaimed = before.saturating_sub(total_tokens(&out));
    if reclaimed < cfg.min_reclaim_tokens {
        // Under the commit floor: the lossy passes did not earn the rewrite, and the lossless one
        // stands on its own because nothing was taken away.
        dedup.reclaimed = before.saturating_sub(total_tokens(&dedup_only));
        return (dedup_only, dedup);
    }
    let mut done = dedup;
    done.duplicates += lossy.duplicates;
    done.arguments_cut += lossy.arguments_cut;
    done.results_stubbed += lossy.results_stubbed;
    done.pictures_retired += lossy.pictures_retired;
    done.reclaimed = reclaimed;
    (out, done)
}

/// The index from which the history is protected: everything before it is prunable.
///
/// The same units the planner cuts at (`crate::context::plan_windows`), because a message the
/// planner keeps verbatim must not be one the prune rewrote underneath it. Two shapes, both
/// `#2582`'s:
///
/// - **A multi-turn history**: the newest `protect_last_n` turns, where a turn is a user message
///   and everything after it. A `protect_last_n` of 0 still keeps the newest turn — the rule the
///   planner follows.
/// - **One turn** (one user message and a marathon of tool calls): there is no turn boundary to cut
///   at, so the protection is the newest **step** — the last assistant message and the tool results
///   that answer it. The turn in progress is the live state, and stubbing the result the model has
///   just been handed is the one thing a prune must never do.
#[cfg(test)]
fn protected_from(history: &[Message], protect_last_n: usize) -> usize {
    protected_from_with_budget(history, protect_last_n, 0)
}

/// The newest step in progress: the last assistant message (and every tool result answering it),
/// or the newest user message if no assistant reply follows it. Never pruned (`#2847`, `#3254`).
fn newest_step_start(history: &[Message]) -> usize {
    let last_asst = history
        .iter()
        .enumerate()
        .rev()
        .find(|(_, m)| m.role == Role::Assistant)
        .map(|(i, _)| i);
    let last_user = history
        .iter()
        .enumerate()
        .rev()
        .find(|(_, m)| m.role == Role::User)
        .map(|(i, _)| i);
    match (last_asst, last_user) {
        (Some(a), Some(u)) => a.max(u),
        (Some(a), None) => a,
        (None, Some(u)) => u,
        (None, None) => history.len(),
    }
}

/// Like [`protected_from`], additionally capping the protected tail at `protect_last_tokens`
/// (`#3254`) so sessions with `<= protect_last_n` turns or a marathon turn inside the tail still
/// prune older tool steps while always keeping the live step in progress verbatim.
fn protected_from_with_budget(
    history: &[Message],
    protect_last_n: usize,
    protect_last_tokens: usize,
) -> usize {
    let mut starts: Vec<usize> = history
        .iter()
        .enumerate()
        .filter(|(_, m)| m.role == Role::User)
        .map(|(i, _)| i)
        .collect();
    if starts.first() != Some(&0) {
        starts.insert(0, 0);
    }
    let turn_bound = if starts.len() >= 2 {
        let keep = protect_last_n.max(1);
        starts
            .len()
            .checked_sub(keep)
            .and_then(|at| starts.get(at).copied())
            // `#2847`: fewer turns than `protect_last_n` protects **all** of them, so the index is
            // 0. Answering `history.len()` here said "the protected slice is empty" and left the
            // live turn in progress prunable — the one thing the doc above forbids.
            .unwrap_or(0)
    } else {
        // One turn: protect the newest step. Walk back from the end to the last assistant message —
        // that message and every tool result answering it are the step in progress.
        let newest_step = history
            .iter()
            .enumerate()
            .filter(|(_, m)| m.role == Role::Assistant)
            .map(|(i, _)| i)
            .next_back()
            .unwrap_or(history.len());
        // A history with no assistant message at all has nothing to protect but the ask: everything
        // after it is already the marathon, and there is no "newest step" to keep.
        newest_step.max(starts.len())
    };
    if protect_last_tokens == 0 {
        return turn_bound;
    }
    let floor = newest_step_start(history).max(turn_bound);
    let mut protected = floor;
    let mut spend: usize = history[floor..].iter().map(estimate_message_tokens).sum();
    // Walk backwards over step boundaries (`User` or `Assistant`) down to `turn_bound`, never
    // splitting an assistant tool-call message from its tool results.
    let step_starts: Vec<usize> = history
        .iter()
        .enumerate()
        .filter(|(i, m)| {
            *i >= turn_bound && *i < floor && matches!(m.role, Role::User | Role::Assistant)
        })
        .map(|(i, _)| i)
        .collect();
    for &idx in step_starts.iter().rev() {
        let step_cost: usize = history[idx..protected]
            .iter()
            .map(estimate_message_tokens)
            .sum();
        if spend + step_cost > protect_last_tokens {
            break;
        }
        spend += step_cost;
        protected = idx;
    }
    protected
}

/// Run one pass against a trial copy and commit it only when it reclaims at least `floor_tokens`.
///
/// A pass that would shorten the request by less than the floor is not a prune, it is a rewrite of
/// the prefix for noise — the one thing about a prune that really does cost, because it invalidates
/// a warm server cache. The counter fields are merged into `done` only when the pass commits, so a
/// skipped pass leaves nothing in the report either.
fn commit_pass(
    out: &mut Vec<Message>,
    done: &mut Pruned,
    floor_tokens: usize,
    pass: impl FnOnce(&mut [Message], &mut Pruned),
) {
    let before = total_tokens(out);
    let mut trial = out.clone();
    let mut local = Pruned::default();
    pass(&mut trial, &mut local);
    let saved = before.saturating_sub(total_tokens(&trial));
    if saved < floor_tokens.max(1) || local.is_empty() {
        return;
    }
    *out = trial;
    done.duplicates += local.duplicates;
    done.arguments_cut += local.arguments_cut;
    done.results_stubbed += local.results_stubbed;
    done.pictures_retired += local.pictures_retired;
}

fn total_tokens(history: &[Message]) -> usize {
    history.iter().map(estimate_message_tokens).sum()
}

/// Pass 1 — back-reference every older byte-identical tool result to the newest copy.
///
/// Lossless: the words are the same words, and the newest copy is still there to read. So there is
/// no floor and no tail-budget gate — only the protected turns are out of reach.
fn dedup_tool_results(out: &mut [Message], protected: usize, done: &mut Pruned) {
    use std::collections::HashMap;
    // One pass from the newest end, so the copy that stays is the newest one.
    let mut newest: HashMap<u64, usize> = HashMap::new();
    for i in (0..out.len()).rev() {
        if out[i].role != Role::Tool {
            continue;
        }
        let Some(text) = out[i].content.clone() else {
            continue;
        };
        if text.is_empty() || out[i].images.iter().any(|p| !p.url.is_empty()) {
            continue;
        }
        let key = crate::memory_bank::fingerprint(&text);
        match newest.get(&key) {
            None => {
                newest.insert(key, i);
            }
            // `#2848`: the guard was only `i < protected`, so two byte-identical results **both**
            // inside the prunable head left `out[i]` pointing at `out[at]` — which Pass 3
            // (`stub_results`) then cuts to its head and tail, a pointer to a stub rather than to
            // the full original. The comment below always claimed the kept copy was in the
            // protected tail; now the guard says so, and the reference names the session row
            // (`seq`) rather than a slice index.
            Some(&at) if i < protected && at >= protected => {
                // The kept copy is in the protected tail, the duplicate in the prunable head.
                let stub = format!(
                    "[this tool result is byte-identical to message {} later in this session — \
                     read it there]",
                    match out[at].seq {
                        Some(seq) => format!("#{seq}"),
                        None => format!("#{at}"),
                    }
                );
                let before = estimate_text_tokens(&text);
                out[i].content = Some(stub.clone());
                done.duplicates += 1;
                done.reclaimed += before.saturating_sub(estimate_text_tokens(&stub));
            }
            Some(_) => {}
        }
    }
}

/// Pass 2 — shorten an oversized `tool_calls[].function.arguments` on a prunable assistant
/// message.
///
/// One `write_file` of a 44 KB file is ~12k tokens for the rest of the session, and the *earlier*
/// rewrites are the ones worth shortening: the newest stays whole, and so does everything in the
/// protected turns.
fn cut_arguments(
    out: &mut [Message],
    protected: usize,
    ceiling_chars: usize,
    spill: &Spill<'_>,
    done: &mut Pruned,
) {
    for i in 0..protected.min(out.len()) {
        let mut changed = false;
        let mut saved = 0usize;
        for call in out[i].tool_calls.clone().iter() {
            let args = call.function.arguments.clone();
            if args.chars().count() <= ceiling_chars {
                continue;
            }
            // The full arguments are the row's own, so `[#N]` resolves in the store — and the
            // spill file is the second handle when the row cannot be reached.
            let Some(path) = spill(&args, out[i].seq) else {
                continue;
            };
            let head: String = args.chars().take(ceiling_chars / 2).collect();
            let tail: String = args
                .chars()
                .rev()
                .take(ceiling_chars / 2)
                .collect::<Vec<char>>()
                .into_iter()
                .rev()
                .collect();
            let marker = format!(
                "\n…[tool-call arguments cut by the context prune: kept the first {} and the last \
                 {} of {} characters; the unchanged arguments are in {}{}]…\n",
                head.chars().count(),
                tail.chars().count(),
                args.chars().count(),
                path,
                row_note(out[i].seq),
            );
            let cut = format!("{head}{marker}{tail}");
            let delta = estimate_text_tokens(&args).saturating_sub(estimate_text_tokens(&cut));
            if let Some(slot) = out[i]
                .tool_calls
                .iter_mut()
                .find(|c| c.id == call.id && c.function.name == call.function.name)
            {
                slot.function.arguments = cut;
                changed = true;
                saved += delta;
            }
        }
        if changed {
            done.arguments_cut += 1;
            done.reclaimed += saved;
        }
    }
}

/// The second half of the pointer a stub carries: the row, when the message knows its own.
fn row_note(seq: Option<u64>) -> String {
    match seq {
        Some(seq) => format!(" and row [#{seq}] is still in the session"),
        None => String::new(),
    }
}

/// Pass 3 — stub a prunable tool result past `floor_tokens` to its head and its tail, naming what
/// was left out and where the original is.
///
/// [`crate::context::demoted_tool_result`] already writes exactly this kind of marker, but
/// `assemble` only reaches it inside the protected tail and only when the tail budget is in force —
/// which is the reach this pass widens.
///
/// `#3005`: when the call has a digest, the digest is what stands in for the text. A head-and-tail
/// cut is a quotation of a result nobody can read any more; the digest says what ran and how it
/// went, and the spill file and the row are still named beside it so the whole text is one `[#N]`
/// or one `read_file` away.
fn stub_results(
    out: &mut [Message],
    protected: usize,
    floor_tokens: usize,
    spill: &Spill<'_>,
    digests: &Digests,
    done: &mut Pruned,
) {
    for i in 0..protected.min(out.len()) {
        if out[i].role != Role::Tool {
            continue;
        }
        let Some(text) = out[i].content.clone() else {
            continue;
        };
        // `#3204`: gate Pass 3 on text tokens alone, not `estimate_message_tokens`, so a tool
        // result carrying an image and short text (e.g. `"ok"`) is left for Pass 4 (`retire_pictures`)
        // instead of replacing `"ok"` with a longer text stub.
        if estimate_text_tokens(&text) <= floor_tokens {
            continue;
        }
        let Some(path) = spill(&text, out[i].seq) else {
            // A spill that cannot be written leaves that result whole, and the run does not fail.
            continue;
        };
        let digest = out[i]
            .tool_call_id
            .as_deref()
            .and_then(|call| digests.get(call));
        let total = text.chars().count();
        let stub = match digest {
            Some(digest) => format!(
                "…[tool result cut by the context prune — the digest stored with it: {digest}; the \
                 whole text is in {}{} — re-read it with read_file or a narrower command]…",
                path,
                row_note(out[i].seq),
            ),
            None => {
                // The marker is paid for out of the same floor it announces.
                let keep = (floor_tokens * 4).saturating_sub(220);
                let head_len = keep * 3 / 4;
                let tail_len = keep - head_len;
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
                    "\n…[tool result cut by the context prune: kept the first {head_len} and the \
                     last {tail_len} of {total} characters; the whole text is in {}{} — re-read it \
                     with read_file or a narrower command]…\n",
                    path,
                    row_note(out[i].seq),
                );
                format!("{head}{marker}{tail}")
            }
        };
        let before = estimate_text_tokens(&text);
        let after = estimate_text_tokens(&stub);
        out[i].content = Some(stub);
        done.results_stubbed += 1;
        done.reclaimed += before.saturating_sub(after);
    }
}

/// Pass 4 — retire the pixels of older image-bearing tool results, keeping the newest
/// `pictures_floor` of them whole.
///
/// The same rule [`crate::context::evict_older_pictures`] follows, on the token axis instead of the
/// byte one, and with the same reservation: a picture a **person** attached is never touched.
fn retire_pictures(
    out: &mut [Message],
    protected: usize,
    pictures_floor: usize,
    done: &mut Pruned,
) {
    let carriers: Vec<usize> = out
        .iter()
        .enumerate()
        .filter(|(i, m)| *i < protected && m.role == Role::Tool && !m.images.is_empty())
        .map(|(i, _)| i)
        .collect();
    let retire = carriers.len().saturating_sub(pictures_floor);
    for &i in &carriers[..retire] {
        let before = estimate_message_tokens(&out[i]);
        out[i].content = Some(out[i].text_with_pictures());
        out[i].images.clear();
        let after = estimate_message_tokens(&out[i]);
        done.pictures_retired += 1;
        done.reclaimed += before.saturating_sub(after);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(id: &str) -> Message {
        Message::assistant_tool_calls(
            None,
            vec![crate::message::ToolCall {
                id: id.into(),
                kind: "function".into(),
                function: crate::message::FunctionCall {
                    name: "shell".into(),
                    arguments: r#"{"command":"cargo test"}"#.into(),
                },
            }],
        )
    }

    fn tool(id: &str, text: &str) -> Message {
        Message::tool_result(id, text)
    }

    /// A history of `n` turns, each one call and one long result, so every pass has something to
    /// do and the protected turns are the newest.
    fn history(n: usize, body: &str) -> Vec<Message> {
        let mut h = Vec::new();
        for i in 0..n {
            h.push(Message::user(format!("turn {i}")));
            h.push(call(&format!("c{i}")));
            h.push(tool(&format!("c{i}"), &format!("result {i}: {body}")));
        }
        h
    }

    fn body() -> String {
        "the build ran and then a great deal of output arrived ".repeat(60)
    }

    /// A spill that always answers a path, so a stub can name it.
    fn always(path: &'static str) -> impl Fn(&str, Option<u64>) -> Option<String> {
        move |_text: &str, _seq: Option<u64>| Some(path.to_string())
    }

    /// `#2683`: a history that is over the rail but has reclaimable tokens in old tool results is
    /// served pruned, with no handoff compiled and no `ContextTrimmed` event. Asserted on the
    /// planner's own decision: the pruned history must fit a rail the unpruned one does not.
    #[test]
    fn a_history_over_the_rail_is_served_pruned_with_no_compaction_planned() {
        let cfg = PruneConfig::default();
        let h = history(12, &body());
        let rail = 8_000;
        let before = crate::context::plan_windows(
            &Message::system("sys"),
            &h,
            rail,
            0,
            crate::context::DEFAULT_PROTECT_LAST_N,
            0,
        );
        assert!(
            before.drops_anything(),
            "the unpruned history does not fit the rail this test is about: {} tokens",
            total_tokens(&h)
        );
        let (pruned, done) = prune(&h, &cfg, &always("/tmp/spill.txt"));
        assert!(done.reclaimed > 0, "the prune reclaimed nothing: {done:?}");
        assert!(done.results_stubbed > 0, "{done:?}");
        let after = crate::context::plan_windows(
            &Message::system("sys"),
            &pruned,
            rail,
            0,
            crate::context::DEFAULT_PROTECT_LAST_N,
            0,
        );
        assert!(
            !after.drops_anything(),
            "the pruned history still needs a compaction: {} tokens against {rail}",
            total_tokens(&pruned)
        );
    }

    /// `#2683`: the stub for every shortened result names the spill file **and** the row, and the
    /// name it carries is one the spill was actually asked to write.
    #[test]
    fn every_stub_names_the_spill_file_and_the_row() {
        let cfg = PruneConfig {
            min_reclaim_tokens: 1,
            ..PruneConfig::default()
        };
        let mut h = history(8, &body());
        // A row number on each result, so the `[#N]` half of the pointer can be asserted.
        for (n, m) in h.iter_mut().enumerate() {
            if m.role == Role::Tool {
                m.seq = Some(n as u64);
            }
        }
        let written = std::sync::Mutex::new(Vec::<String>::new());
        let spill = |text: &str, _seq: Option<u64>| -> Option<String> {
            written.lock().unwrap().push(text.to_string());
            Some("/spill/r.txt".to_string())
        };
        let (pruned, done) = prune(&h, &cfg, &spill);
        assert!(done.results_stubbed > 0, "{done:?}");
        let stubs: Vec<&Message> = pruned
            .iter()
            .filter(|m| {
                m.role == Role::Tool
                    && m.content
                        .as_deref()
                        .is_some_and(|t| t.contains("cut by the context prune"))
            })
            .collect();
        assert_eq!(stubs.len(), done.results_stubbed);
        for m in &stubs {
            let text = m.content.as_deref().unwrap();
            assert!(
                text.contains("/spill/r.txt"),
                "the file is named: {text:.200}"
            );
            assert!(
                text.contains(&format!("row [#{}]", m.seq.unwrap())),
                "the row is named: {text:.200}"
            );
        }
        // And the whole text really was handed to the spill, so the name is not a promise about a
        // file nothing wrote.
        let wrote = written.lock().unwrap();
        assert!(
            wrote.iter().any(|t| t.chars().count() > 1000),
            "the spill was given the whole text, not the stub: {wrote:?}"
        );
    }

    /// `#2683`: a spill write that fails leaves that result whole, and the run does not fail.
    #[test]
    fn a_spill_that_fails_leaves_the_result_whole() {
        let cfg = PruneConfig {
            min_reclaim_tokens: 1,
            ..PruneConfig::default()
        };
        let h = history(8, &body());
        let (pruned, done) = prune(&h, &cfg, &|_, _| None);
        assert_eq!(
            done.results_stubbed, 0,
            "nothing is stubbed when nothing was written: {done:?}"
        );
        assert_eq!(done.arguments_cut, 0, "{done:?}");
        // Every tool result is still its own whole text.
        for (before, after) in h.iter().zip(pruned.iter()) {
            if before.role == Role::Tool {
                assert_eq!(
                    before.content, after.content,
                    "a result was shortened with nowhere to point"
                );
            }
        }
    }

    /// `#2683`: dedup of two byte-identical tool results keeps the newest in full and
    /// back-references the older — and it is lossless, so it needs no tail-budget gate.
    #[test]
    fn dedup_keeps_the_newest_whole_and_back_references_the_older() {
        let same = format!("the same build output {}", "x".repeat(400));
        let mut h = Vec::new();
        for i in 0..6 {
            h.push(Message::user(format!("turn {i}")));
            h.push(call(&format!("c{i}")));
            h.push(tool(&format!("c{i}"), &same));
        }
        let cfg = PruneConfig {
            protect_last_n: 2,
            ..PruneConfig::default()
        };
        let (pruned, done) = prune(&h, &cfg, &always("/tmp/s.txt"));
        assert!(done.duplicates >= 1, "{done:?}");
        let newest = pruned
            .iter()
            .rev()
            .find(|m| m.role == Role::Tool)
            .unwrap()
            .content
            .clone()
            .unwrap();
        assert_eq!(newest, same, "the newest copy stays whole");
        let older = pruned[2].content.clone().unwrap();
        assert!(
            older.contains("byte-identical to message #"),
            "the older copy back-references it: {older}"
        );
        assert!(older.len() < same.len());
    }

    /// `#2848`: two byte-identical large results **both** in the prunable head used to leave the
    /// older one pointing at the newer one — which Pass 3 (`stub_results`) then cut to its head and
    /// tail, so the pointer named a stub rather than the full original, while the comment claimed
    /// the kept copy was in the protected tail. A back-reference must only ever name a copy the
    /// protected tail keeps whole.
    #[test]
    fn a_back_reference_never_points_at_a_copy_the_tail_would_stub() {
        let same = format!("the same build output {}", "x".repeat(400));

        // The head holds three copies of one result and the protected tail holds a *different*
        // one — so the newest copy of `same` is itself prunable, and Pass 3 would stub it.
        let mut h = Vec::new();
        for i in 0..6 {
            h.push(Message::user(format!("turn {i}")));
            h.push(call(&format!("c{i}")));
            let body = if i < 4 {
                &same
            } else {
                "tail result, unlike the head"
            };
            h.push(tool(&format!("c{i}"), body));
        }
        let cfg = PruneConfig {
            protect_last_n: 2,
            min_reclaim_tokens: 1,
            ..PruneConfig::default()
        };
        let (pruned, done) = prune(&h, &cfg, &always("/tmp/s.txt"));
        assert_eq!(
            done.duplicates, 0,
            "nothing in the prunable head may point at a copy the tail would stub: {done:?}"
        );
        assert!(
            !pruned.iter().any(|m| m
                .content
                .as_deref()
                .is_some_and(|t| t.contains("byte-identical"))),
            "no back-reference was made into a stubbed original"
        );

        // The other side: with a copy in the protected tail, the head copies still point at it —
        // the guard narrows the pointer, it does not remove the pass.
        let mut h = Vec::new();
        for i in 0..6 {
            h.push(Message::user(format!("turn {i}")));
            h.push(call(&format!("c{i}")));
            h.push(tool(&format!("c{i}"), &same));
        }
        let (pruned, done) = prune(&h, &cfg, &always("/tmp/s.txt"));
        assert!(done.duplicates >= 1, "{done:?}");
        let newest = pruned
            .iter()
            .rev()
            .find(|m| m.role == Role::Tool)
            .unwrap()
            .content
            .clone()
            .unwrap();
        assert_eq!(newest, same, "the newest copy — in the tail — stays whole");
    }

    /// `#2683`: the newest `protect_last_n` turns are never touched, at any setting — and a
    /// `protect_last_n` of 0 still keeps the newest turn.
    #[test]
    fn the_newest_turns_and_the_turn_in_progress_are_never_touched() {
        let h = history(10, &body());
        for keep in [0usize, 1, 3, 6] {
            let cfg = PruneConfig {
                protect_last_n: keep,
                min_reclaim_tokens: 1,
                ..PruneConfig::default()
            };
            let (pruned, _) = prune(&h, &cfg, &always("/tmp/s.txt"));
            let protected = protected_from(&h, keep);
            assert!(protected < h.len(), "something is always protected");
            for i in protected..h.len() {
                assert_eq!(
                    pruned[i], h[i],
                    "message {i} is inside protect_last_n = {keep} and was rewritten"
                );
            }
            assert!(
                pruned[..protected] != h[..protected],
                "nothing outside the tail was pruned at all with protect_last_n = {keep}"
            );
        }
    }

    /// `#2847`: a history with fewer turns than `protect_last_n` protects **all** of them. It used
    /// to answer `history.len()`, so the protected slice was empty and every pass rewrote the live
    /// turn in progress — the tool results the model had just been handed.
    #[test]
    fn a_history_shorter_than_protect_last_n_protects_every_turn() {
        let h = history(3, &body());
        for keep in [6usize, 10] {
            assert_eq!(
                protected_from(&h, keep),
                0,
                "with {keep} and three turns, nothing is prunable"
            );
            let cfg = PruneConfig {
                protect_last_n: keep,
                min_reclaim_tokens: 1,
                ..PruneConfig::default()
            };
            let (pruned, _) = prune(&h, &cfg, &always("/tmp/s.txt"));
            assert_eq!(
                pruned, h,
                "with protect_last_n = {keep} exceeding the turn count, the history is untouched"
            );
        }
        // And the boundary: exactly `protect_last_n` turns still protects all of them, one more
        // leaves the oldest prunable.
        assert_eq!(protected_from(&history(6, &body()), 6), 0);
        assert_eq!(protected_from(&history(7, &body()), 6), 3);
    }

    /// `#2683`: `context.prune = false` restores exactly today's behaviour, so the existing
    /// planner tests keep passing unchanged with it off.
    #[test]
    fn prune_off_restores_todays_behaviour_byte_for_byte() {
        let h = history(10, &body());
        let cfg = PruneConfig {
            enabled: false,
            ..PruneConfig::default()
        };
        let (pruned, done) = prune(&h, &cfg, &always("/tmp/s.txt"));
        assert_eq!(done, Pruned::default(), "{done:?}");
        assert_eq!(pruned, h, "an off prune changes nothing at all");
    }

    /// `#2683`: an oversized `tool_calls[].function.arguments` on an older assistant message is
    /// shortened, and the newest one stays whole.
    #[test]
    fn oversized_arguments_are_cut_on_older_messages_and_the_newest_stays_whole() {
        let cfg = PruneConfig {
            protect_last_n: 2,
            min_reclaim_tokens: 1,
            pass_floor_tokens: 1,
            ..PruneConfig::default()
        };
        let big = format!(r#"{{"path":"a.rs","content":"{}"}}"#, "x".repeat(20_000));
        let mut h = Vec::new();
        for i in 0..6 {
            h.push(Message::user(format!("write it {i}")));
            h.push(Message::assistant_tool_calls(
                None,
                vec![crate::message::ToolCall {
                    id: format!("c{i}"),
                    kind: "function".into(),
                    function: crate::message::FunctionCall {
                        name: "write_file".into(),
                        arguments: big.clone(),
                    },
                }],
            ));
            h.push(tool(&format!("c{i}"), "written"));
        }
        let (pruned, done) = prune(&h, &cfg, &always("/tmp/args.txt"));
        assert!(done.arguments_cut > 0, "{done:?}");
        let newest = pruned
            .iter()
            .rev()
            .find(|m| !m.tool_calls.is_empty())
            .unwrap();
        assert_eq!(
            newest.tool_calls[0].function.arguments, big,
            "the newest rewrite stays whole"
        );
        let older = pruned.iter().find(|m| !m.tool_calls.is_empty()).unwrap();
        let cut = &older.tool_calls[0].function.arguments;
        assert!(cut.chars().count() < big.chars().count());
        assert!(
            cut.contains("arguments cut by the context prune"),
            "{cut:.200}"
        );
        assert!(cut.contains("/tmp/args.txt"));
    }

    /// `#2683`: picture payloads are retired on all but the newest `pictures_floor` image-bearing
    /// tool results, and a picture a person attached is never touched.
    #[test]
    fn picture_payloads_are_retired_on_the_older_results_and_a_persons_is_never_touched() {
        let cfg = PruneConfig {
            protect_last_n: 1,
            min_reclaim_tokens: 1,
            pass_floor_tokens: 1,
            pictures_floor: 2,
            ..PruneConfig::default()
        };
        let mut h = vec![
            Message::user("look").with_image(crate::message::ImagePart::new(
                "poster.png",
                "image/png",
                "data:x",
            )),
        ];
        h.push(call("c0"));
        h.push(Message::tool_result_with(
            "c0",
            "shot 0",
            vec![crate::message::ImagePart::new(
                "v0.png",
                "image/png",
                "data:image/png;base64,AAAA",
            )],
        ));
        for i in 1..6 {
            h.push(Message::user(format!("next {i}")));
            h.push(call(&format!("c{i}")));
            h.push(Message::tool_result_with(
                format!("c{i}"),
                format!("shot {i}"),
                vec![crate::message::ImagePart::new(
                    format!("v{i}.png"),
                    "image/png",
                    "data:image/png;base64,AAAA",
                )],
            ));
        }
        let (pruned, done) = prune(&h, &cfg, &always("/tmp/s.txt"));
        assert_eq!(done.pictures_retired, 3, "{done:?}");
        assert_eq!(
            pruned[0].images.len(),
            1,
            "the person's picture is untouched"
        );
        let kept: Vec<&Message> = pruned.iter().filter(|m| !m.images.is_empty()).collect();
        assert_eq!(
            kept.len(),
            4,
            "the person's own, the newest two prunable carriers, and the protected turn's: {kept:?}"
        );
    }

    /// `#2683`: the commit floor is honoured — a prune that reclaims less than it does not happen
    /// at all, so the request is byte-identical to the one without the prune.
    #[test]
    fn a_prune_below_the_commit_floor_changes_nothing() {
        let h = history(8, "short body");
        let cfg = PruneConfig {
            min_reclaim_tokens: usize::MAX,
            ..PruneConfig::default()
        };
        let (pruned, done) = prune(&h, &cfg, &always("/tmp/s.txt"));
        assert_eq!(done, Pruned::default(), "{done:?}");
        assert_eq!(pruned, h);
    }

    /// `#3005`: a shortened result is replaced by the digest stored with it — what ran and how it
    /// went — rather than by a cut of a text the model can no longer read. The spill file and the
    /// row are still named, so the whole text is still one `[#N]` or one `read_file` away.
    #[test]
    fn a_stubbed_result_carries_its_digest_instead_of_a_cut_of_the_text() {
        let cfg = PruneConfig {
            protect_last_n: 2,
            min_reclaim_tokens: 1,
            pass_floor_tokens: 1,
            ..PruneConfig::default()
        };
        let mut h = history(8, &body());
        for (n, m) in h.iter_mut().enumerate() {
            if m.role == Role::Tool {
                m.seq = Some(n as u64);
            }
        }
        let mut digests = Digests::new();
        for i in 0..8 {
            digests.insert(
                format!("c{i}"),
                format!("Ran `cargo test` — exit 0 · {} lines", i + 1),
            );
        }
        let (pruned, done) = prune_with_digests(&h, &cfg, &always("/tmp/s.txt"), &digests);
        assert!(done.results_stubbed > 0, "{done:?}");
        let stubs: Vec<&Message> = pruned
            .iter()
            .filter(|m| {
                m.role == Role::Tool
                    && m.content
                        .as_deref()
                        .is_some_and(|t| t.contains("cut by the context prune"))
            })
            .collect();
        assert_eq!(stubs.len(), done.results_stubbed);
        for m in &stubs {
            let text = m.content.as_deref().unwrap();
            let call = m.tool_call_id.as_deref().unwrap();
            assert!(
                text.contains(digests[call].as_str()),
                "the stub says what ran and how it went: {text}"
            );
            assert!(
                !text.contains("kept the first"),
                "no cut of the text survives a digest: {text}"
            );
            assert!(text.contains("/tmp/s.txt"), "the file is named: {text}");
            assert!(
                text.contains(&format!("row [#{}]", m.seq.unwrap())),
                "the row is named: {text}"
            );
        }
    }

    /// `#3005`: a session recorded before this build has no digest, and it prunes **exactly** as it
    /// did before — the head-and-tail stub, byte for byte. A digest is what makes a stub lossless,
    /// not what makes it possible.
    #[test]
    fn a_result_with_no_digest_is_stubbed_the_way_it_always_was() {
        let cfg = PruneConfig {
            protect_last_n: 2,
            min_reclaim_tokens: 1,
            pass_floor_tokens: 1,
            ..PruneConfig::default()
        };
        let h = history(8, &body());
        let (before, _) = prune(&h, &cfg, &always("/tmp/s.txt"));
        let (after, done) = prune_with_digests(&h, &cfg, &always("/tmp/s.txt"), &Digests::new());
        assert!(done.results_stubbed > 0, "{done:?}");
        assert_eq!(before, after, "with no digests the prune is unchanged");
        assert!(
            after.iter().any(|m| m
                .content
                .as_deref()
                .is_some_and(|t| t.contains("kept the first"))),
            "the head-and-tail stub is still what an undigested result gets"
        );
    }

    /// `#3254`: with `protect_last_tokens > 0`, a multi-turn session with `<= protect_last_n`
    /// turns (e.g. 2 turns where turn 2 is a 20-tool-call marathon) prunes older tool steps while
    /// keeping the newest step verbatim.
    #[test]
    fn protect_last_tokens_prunes_older_steps_inside_marathon_multi_turn_sessions() {
        let big = body();
        let mut h = vec![
            Message::user("check status"),
            call("c0"),
            tool("c0", &format!("step-0: {big}")),
            Message::assistant("looks good"),
            Message::user("go"),
        ];
        for i in 1..=20 {
            h.push(call(&format!("c{i}")));
            h.push(tool(&format!("c{i}"), &format!("step-{i}: {big}")));
        }
        let cfg = PruneConfig {
            protect_last_n: 6,
            protect_last_tokens: 2_000,
            min_reclaim_tokens: 1,
            pass_floor_tokens: 1,
            ..PruneConfig::default()
        };
        let (pruned, done) = prune(&h, &cfg, &always("/tmp/s.txt"));
        assert!(
            done.results_stubbed > 10,
            "older steps inside the 2-turn marathon should be stubbed: {done:?}"
        );
        // The newest step (last assistant + its tool result) stays byte-identical.
        let n = h.len();
        assert_eq!(pruned[n - 2], h[n - 2]);
        assert_eq!(pruned[n - 1], h[n - 1]);
    }

    /// `#3204`: a prunable tool result with an image and short text (`"ok"`) must NOT be stubbed
    /// by Pass 3 (which would grow its text into a longer stub) — images belong to Pass 4 alone.
    #[test]
    fn stub_results_ignores_image_tokens_and_leaves_short_text_untouched() {
        let big = body();
        let mut h = vec![
            Message::user("turn 0"),
            call("c0"),
            Message::tool_result_with(
                "c0",
                "ok",
                vec![crate::message::ImagePart::new(
                    "shot.png",
                    "image/png",
                    "data:image/png;base64,AAAA",
                )],
            ),
            Message::user("turn 1"),
            call("c1"),
            tool("c1", &big),
            Message::user("turn 2"),
            call("c2"),
            tool("c2", "recent"),
        ];
        let cfg = PruneConfig {
            protect_last_n: 1,
            tool_result_floor_tokens: 400,
            min_reclaim_tokens: 1,
            pass_floor_tokens: 1,
            ..PruneConfig::default()
        };
        let (pruned, done) = prune(&h, &cfg, &always("/tmp/s.txt"));
        assert_eq!(
            done.results_stubbed, 1,
            "only the large text result (c1) is stubbed, not the short image result (c0): {done:?}"
        );
        assert_eq!(
            pruned[2].content.as_deref(),
            Some("ok"),
            "short text on image-bearing tool result stays intact"
        );
        // Keep `h` mut-free warning clean if needed.
        let _ = &mut h;
    }
}
