//! What one provider call cost, and what the session has cost so far.
//!
//! Two dialects report this, and both are worth reading because they say different things:
//!
//! - **OpenAI** puts `usage: {prompt_tokens, completion_tokens, total_tokens}`, and, when the
//!   server caches a prefix, `usage.prompt_tokens_details.cached_tokens`. It says nothing
//!   about time.
//! - **llama.cpp** adds `timings: {prompt_n, prompt_ms, predicted_n, predicted_ms, cache_n}`
//!   — the prefill cost, the decode cost, and how many prompt tokens were reused from the
//!   KV cache. `prompt_n` counts only the tokens actually processed, so the prompt size is
//!   `prompt_n + cache_n`; that `cache_n` is the number the status line shows, because a
//!   warm cache is the difference between a 1 s and a 20 s turn on a local server.
//!
//! Everything is optional on purpose. A server that reports nothing is normal, and the UI
//! then shows `--` rather than inventing a number.

use serde_json::Value;

/// What one provider call cost.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TurnUsage {
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
    /// Prompt tokens served from the server's KV/prefix cache (llama.cpp `cache_n`).
    pub cached_tokens: Option<u64>,
    /// Prefill time, when the server distinguishes it.
    pub prompt_ms: Option<u64>,
    /// Decode time.
    pub completion_ms: Option<u64>,
    /// Wall time of the whole call as this process measured it — always present.
    pub latency_ms: u64,
    /// Time to the first streamed character, when the provider streamed at all.
    pub ttft_ms: Option<u64>,
}

fn num(v: &Value, pointer: &str) -> Option<u64> {
    let n = v.pointer(pointer)?;
    if let Some(i) = n.as_u64() {
        Some(i)
    } else {
        n.as_f64()
            .filter(|f| f.is_finite() && *f >= 0.0)
            .map(|f| f.round() as u64)
    }
}

impl TurnUsage {
    /// Read a response body (or a stream's final chunk) plus the wall time we measured.
    pub fn from_body(body: &Value, latency_ms: u64) -> Self {
        let prompt = num(body, "/usage/prompt_tokens");
        let completion = num(body, "/usage/completion_tokens");
        let cached = num(body, "/usage/prompt_tokens_details/cached_tokens");

        // llama.cpp: prompt_n excludes the cached prefix, so the real prompt is their sum.
        let llm_prompt = num(body, "/timings/prompt_n");
        let llm_cached = num(body, "/timings/cache_n");
        let prompt_tokens = match (prompt, llm_prompt, llm_cached) {
            (Some(p), _, _) => Some(p),
            (None, Some(n), Some(c)) => Some(n.saturating_add(c)),
            (None, Some(n), None) => Some(n),
            _ => None,
        };
        let total_tokens = num(body, "/usage/total_tokens").or_else(|| {
            match (
                prompt_tokens,
                num(body, "/timings/predicted_n").or(completion),
            ) {
                (Some(p), Some(c)) => Some(p.saturating_add(c)),
                _ => None,
            }
        });

        Self {
            prompt_tokens,
            completion_tokens: completion.or_else(|| num(body, "/timings/predicted_n")),
            total_tokens,
            cached_tokens: cached.or(llm_cached),
            prompt_ms: num(body, "/timings/prompt_ms"),
            completion_ms: num(body, "/timings/predicted_ms"),
            latency_ms,
            ttft_ms: None,
        }
    }

    /// Decode speed. Prefers the server's own decode timing (it excludes prefill), else the
    /// whole wall time, which is a floor on the real speed rather than a fake precision.
    pub fn tokens_per_sec(&self) -> Option<f64> {
        let tokens = self.completion_tokens? as f64;
        if let Some(done) = self.completion_ms.filter(|m| *m > 0) {
            return Some(tokens * 1000.0 / done as f64);
        }
        (self.latency_ms > 0).then_some(tokens * 1000.0 / self.latency_ms as f64)
    }

    /// Prefill speed, when the server timed it.
    pub fn prefill_per_sec(&self) -> Option<f64> {
        match (self.prompt_tokens, self.prompt_ms) {
            (Some(tokens), Some(ms)) if ms > 0 => {
                // prompt_n is the prefill; when we only have prompt_n + cache_n, this is the
                // honest upper bound rather than a wrong claim.
                Some(tokens as f64 * 1000.0 / ms as f64)
            }
            _ => None,
        }
    }

    /// What a surface prints for `↺`: the share of the prompt the server served from its
    /// KV/prefix cache.
    pub fn cache_share_text(&self) -> Option<String> {
        cache_share_text(self.cached_tokens?, self.prompt_tokens?)
    }

    pub fn is_empty(&self) -> bool {
        self.prompt_tokens.is_none() && self.completion_tokens.is_none()
    }
}

/// Running totals for the whole process, so the status line can show more than the last turn.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsageTotals {
    pub turns: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cached_tokens: u64,
}

impl UsageTotals {
    /// How a surface prints the housekeeping spend `#3007`: `aux 1.2K/400`.
    ///
    /// `None` when nothing was spent on the agent's own behalf, which is what makes a session
    /// that used no judgement pass, no title and no smart approval byte-identical to before —
    /// the readout adds nothing rather than printing `aux 0/0`.
    pub fn aux_text(&self) -> Option<String> {
        if self.turns == 0 || (self.prompt_tokens == 0 && self.completion_tokens == 0) {
            return None;
        }
        Some(format!(
            "aux {}/{}",
            crate::contextbar::short_tokens(self.prompt_tokens),
            crate::contextbar::short_tokens(self.completion_tokens)
        ))
    }

    pub fn add(&mut self, u: &TurnUsage) {
        // `#2792`: a silent server reports nothing, and this counted it as a turn worth 0 tokens
        // — the goodbye said "3 turns, 0 tokens". A turn that reported no usage at all is not a
        // turn the totals know anything about.
        if u.is_empty() {
            return;
        }
        // Saturating, not `+=`: a garbled body can report `u64::MAX` (`num` rounds a huge float
        // there), and a counter that overflows is worse than one that stops at the ceiling.
        self.turns = self.turns.saturating_add(1);
        self.prompt_tokens = self
            .prompt_tokens
            .saturating_add(u.prompt_tokens.unwrap_or(0));
        self.completion_tokens = self
            .completion_tokens
            .saturating_add(u.completion_tokens.unwrap_or(0));
        // `#2792`: cached tokens are a *part of* the prompt, so they belong in the total only for
        // the turns that stated a prompt. Adding them on their own pushed `cache_ratio` past 1.0
        // and made `cache_share_text` claim a 100% hit.
        self.cached_tokens = self
            .cached_tokens
            .saturating_add(if u.prompt_tokens.is_some() {
                u.cached_tokens.unwrap_or(0)
            } else {
                0
            });
    }

    /// Share of prompt tokens that the server did not have to prefill, 0.0–1.0.
    pub fn cache_ratio(&self) -> Option<f64> {
        (self.prompt_tokens > 0).then_some(self.cached_tokens as f64 / self.prompt_tokens as f64)
    }

    /// What a surface prints for `↺` over the whole process, for the panel's `this process` row.
    pub fn cache_share_text(&self) -> Option<String> {
        cache_share_text(self.cached_tokens, self.prompt_tokens)
    }
}

/// The cache share as a surface prints it: `95%`, `99.5%` — and `100%` **only** when every
/// prompt token came from the cache (`#2439`).
///
/// The number is not cosmetic: it is the one figure that says whether the prefix is stable, and
/// `100%` is the answer that says "nothing was prefilled". Rounding to whole percent turned
/// `128128/128674` (99.58 %, 546 tokens prefilled fresh) into `100%`, and 497 of 1038 recorded
/// turns on the reporting install printed a full hit they had not had.
///
/// So below the whole thing the figure never rounds up to it: a share that would print `100%`
/// prints one decimal instead, and a share that would print `100.0%` (99.999 %, still not full)
/// is capped at `99.9%`. Above 1 % a fraction of a point is not worth the width, which is why the
/// ordinary case is still the whole number it always was.
pub fn cache_share_text(cached: u64, prompt: u64) -> Option<String> {
    if prompt == 0 {
        return None;
    }
    if cached >= prompt {
        return Some("100%".to_string());
    }
    let share = (cached as f64 / prompt as f64 * 100.0).clamp(0.0, 100.0);
    // `#2631`: `{share:.0}` rounds half to even, while the dashboard's `Math.round` rounds half
    // up — `197/200` printed `98%` here and `99%` there. Round explicitly so both surfaces agree.
    let whole = format!("{:.0}%", share.round());
    if whole != "100%" {
        return Some(whole);
    }
    // `99.5%` cached rounds to `100%` and did not fill the cache: one decimal, capped so the
    // next rounding step cannot lie either.
    Some(format!("{:.1}%", share.min(99.9)))
}

/// `#2684`: how much of the last request's prefix the server is still holding, and how long ago
/// that reading was taken.
///
/// `cached` is the last turn's `cached_tokens` and `prompt` its `prompt_tokens`: together they say
/// how much of the prefix the server still holds. `age_ms` is how long ago that turn was — a cache
/// older than the server's lifetime holds nothing, whatever the last reading said.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Warmth {
    pub cached: u64,
    pub prompt: u64,
    pub age_ms: u64,
}

/// Whether the prefix rewrite a compaction costs is worth paying now (`#2684`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Verdict {
    /// Nothing was cached, or the reading is older than the configured lifetime: there is no
    /// prefix to lose, so compact whenever the rail says so.
    Cold,
    /// The cache is warm and holding: compaction would pay for the whole prefix again.
    Warm { share: f64 },
    /// No reading: the provider reports no cache activity, or the gate is off. Compact as the
    /// rail says.
    Unknown,
}

/// `#2684`: the share of the prompt that has to come back from the server's cache before a prefix
/// rewrite counts as breaking a warm cache. Below it the server is holding a fragment, and
/// re-paying a fragment is no reason to send a request the endpoint will refuse.
pub const WARM_SHARE: f64 = 0.5;

/// The verdict on a cache reading (`#2684`). `lifetime_secs` is `[context] cache_window_secs`;
/// `0` turns the gate off, and an off gate answers [`Verdict::Unknown`] whatever the reading says
/// — which is how today's behaviour is restored exactly.
///
/// **No reading is not warmth.** A provider that never reports `cached_tokens` gives `None`, and
/// `None` is `Unknown`: compaction fires on the rail alone, as it always did. Reading a missing
/// number as "cold" would be right by accident and wrong the first time somebody inverted it.
///
/// **Age expires the reading.** Past the lifetime the entry is gone, so a reading that said
/// 99 % cached five minutes ago says [`Verdict::Cold`] now.
pub fn verdict(reading: Option<&Warmth>, lifetime_secs: u64) -> Verdict {
    if lifetime_secs == 0 {
        return Verdict::Unknown;
    }
    let Some(w) = reading else {
        return Verdict::Unknown;
    };
    // A share needs both numbers: `cached_tokens` without `prompt_tokens` is a reading nobody can
    // divide, and a guess is not a reason to defer a compaction.
    if w.prompt == 0 {
        return Verdict::Unknown;
    }
    if w.age_ms > lifetime_secs.saturating_mul(1_000) {
        return Verdict::Cold;
    }
    if w.cached == 0 {
        return Verdict::Cold;
    }
    let share = w.cached as f64 / w.prompt as f64;
    if share < WARM_SHARE {
        return Verdict::Cold;
    }
    Verdict::Warm { share }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// `#2684`: a provider that reports no `cached_tokens` is not "cold", it is *unknown*, and an
    /// unknown reading must not change what compaction does — the rail alone still decides.
    #[test]
    fn a_provider_that_reports_no_cache_at_all_is_unknown_and_not_cold() {
        assert_eq!(verdict(None, 300), Verdict::Unknown);
        // The gate off is the same answer whatever the reading says, which is what makes
        // `context.cache_window_secs = 0` the pre-#2684 behaviour exactly.
        let warm = Warmth {
            cached: 99_000,
            prompt: 100_000,
            age_ms: 1_000,
        };
        assert_eq!(verdict(Some(&warm), 0), Verdict::Unknown);
        // A reading nobody can divide is no reading.
        let no_prompt = Warmth {
            cached: 900,
            prompt: 0,
            age_ms: 0,
        };
        assert_eq!(verdict(Some(&no_prompt), 300), Verdict::Unknown);
    }

    /// `#2684`: a reading older than the configured lifetime is cold, because the entry is gone.
    #[test]
    fn a_reading_older_than_the_cache_window_is_cold() {
        let warm = Warmth {
            cached: 95_000,
            prompt: 100_000,
            age_ms: 299_000,
        };
        assert_eq!(
            verdict(Some(&warm), 300),
            Verdict::Warm { share: 0.95 },
            "one second inside the window is still warm"
        );
        let stale = Warmth {
            age_ms: 301_000,
            ..warm
        };
        assert_eq!(verdict(Some(&stale), 300), Verdict::Cold);
        // A lifetime long enough for the reading keeps it warm, however old it looks.
        assert!(matches!(verdict(Some(&stale), 600), Verdict::Warm { .. }));
    }

    /// `#2684`: a cache holding a small share is not worth a deferral; one holding most of the
    /// prompt is.
    #[test]
    fn a_cache_holding_a_fragment_is_cold_and_one_holding_most_of_it_is_warm() {
        let at = |cached: u64| {
            verdict(
                Some(&Warmth {
                    cached,
                    prompt: 100_000,
                    age_ms: 0,
                }),
                300,
            )
        };
        assert_eq!(at(0), Verdict::Cold, "nothing cached is cold");
        assert_eq!(at(49_999), Verdict::Cold, "just under the share");
        assert_eq!(
            at(50_000),
            Verdict::Warm { share: 0.5 },
            "half the prompt from the cache is warm"
        );
        assert!(matches!(at(100_000), Verdict::Warm { .. }));
    }

    #[test]
    fn reads_the_openai_shape() {
        let body = json!({"usage": {"prompt_tokens": 1200, "completion_tokens": 55,
                                    "total_tokens": 1255}});
        let u = TurnUsage::from_body(&body, 900);
        assert_eq!(u.prompt_tokens, Some(1200));
        assert_eq!(u.completion_tokens, Some(55));
        assert_eq!(u.total_tokens, Some(1255));
        assert_eq!(u.cached_tokens, None);
        assert_eq!(u.latency_ms, 900);
    }

    #[test]
    fn reads_the_cached_prompt_detail() {
        let body = json!({"usage": {"prompt_tokens": 2000, "completion_tokens": 10,
            "prompt_tokens_details": {"cached_tokens": 1920}}});
        assert_eq!(TurnUsage::from_body(&body, 1).cached_tokens, Some(1920));
    }

    #[test]
    fn reads_llamacpp_timings_and_adds_the_cached_prefix() {
        // prompt_n is what the server actually processed; cache_n was reused on top.
        let body = json!({"timings": {"prompt_n": 300, "prompt_ms": 250.0,
                                      "predicted_n": 40, "predicted_ms": 2000.0,
                                      "cache_n": 1700}});
        let u = TurnUsage::from_body(&body, 2400);
        assert_eq!(u.prompt_tokens, Some(2000), "300 processed + 1700 cached");
        assert_eq!(u.cached_tokens, Some(1700));
        assert_eq!(u.completion_tokens, Some(40));
        assert_eq!(u.total_tokens, Some(2040));
        assert_eq!(u.tokens_per_sec().unwrap().round(), 20.0, "40 tok in 2 s");
    }

    #[test]
    fn timings_win_only_where_usage_is_silent() {
        let body = json!({
            "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15},
            "timings": {"prompt_n": 1, "predicted_n": 999, "cache_n": 0}
        });
        let u = TurnUsage::from_body(&body, 100);
        assert_eq!(u.prompt_tokens, Some(10));
        assert_eq!(u.completion_tokens, Some(5));
        assert_eq!(u.total_tokens, Some(15));
    }

    #[test]
    fn a_silent_server_reports_nothing_and_says_so() {
        let u = TurnUsage::from_body(&json!({"choices": []}), 500);
        assert!(u.is_empty());
        assert_eq!(u.tokens_per_sec(), None);
        assert_eq!(u.latency_ms, 500);
    }

    #[test]
    fn decode_speed_falls_back_to_wall_time_without_timings() {
        let u = TurnUsage::from_body(&json!({"usage": {"completion_tokens": 50}}), 1000);
        assert_eq!(u.tokens_per_sec().unwrap(), 50.0);
    }

    /// `#2792`: a turn that reported no usage at all is not a turn the totals know anything
    /// about, and a cache figure with no prompt beside it must not push the ratio past 1.0.
    #[test]
    fn a_silent_turn_is_not_counted_and_a_lone_cache_figure_is_not_either() {
        let mut t = UsageTotals::default();
        // A server that sent no usage object at all.
        t.add(&TurnUsage::from_body(&json!({"choices": []}), 500));
        assert_eq!(
            t.turns, 0,
            "a silent turn is not a turn the totals can show"
        );
        assert_eq!(t.prompt_tokens, 0);

        // A real turn, then one that reports completion tokens but no prompt, plus a cache
        // figure. `is_empty()` does not skip it, so the cache guard is what keeps the ratio sane.
        t.add(&TurnUsage::from_body(
            &json!({"usage": {"prompt_tokens": 100}}),
            1000,
        ));
        t.add(&TurnUsage {
            prompt_tokens: None,
            completion_tokens: Some(5),
            cached_tokens: Some(900),
            latency_ms: 1000,
            ..Default::default()
        });
        assert_eq!(
            t.turns, 2,
            "the second one did report something, so it is a turn"
        );
        assert_eq!(t.prompt_tokens, 100);
        assert_eq!(t.completion_tokens, 5);
        assert_eq!(
            t.cached_tokens, 0,
            "a cache figure with no prompt beside it is not a cached prompt"
        );
        assert!(t.cache_ratio().unwrap() <= 1.0, "{:?}", t.cache_ratio());
    }

    #[test]
    fn totals_add_up_and_the_cache_ratio_is_honest() {
        let mut t = UsageTotals::default();
        t.add(&TurnUsage::from_body(
            &json!({"timings": {"prompt_n": 100, "cache_n": 900,
                                                        "predicted_n": 10}}),
            1000,
        ));
        t.add(&TurnUsage::from_body(
            &json!({"timings": {"prompt_n": 200, "cache_n": 800,
                                                        "predicted_n": 10}}),
            1000,
        ));
        assert_eq!(t.turns, 2);
        assert_eq!(t.prompt_tokens, 2000);
        assert_eq!(t.cached_tokens, 1700);
        assert_eq!(t.cache_ratio().unwrap(), 0.85);
    }

    /// `#2439`: `(100%)` was printed for 497 of 1038 recorded turns, because the share was rounded
    /// to whole percent. `100%` is the one answer that says "nothing was prefilled", so it is kept
    /// for the turn that really prefilled nothing.
    #[test]
    fn a_cache_share_never_rounds_up_to_a_full_hit() {
        // The row the report was written from: 128128/128674 = 99.58 %, 546 tokens fresh.
        assert_eq!(cache_share_text(128_128, 128_674).as_deref(), Some("99.6%"));
        // The worst row in the table: 234112/235163 = 99.55 %, 1051 tokens fresh.
        assert_eq!(cache_share_text(234_112, 235_163).as_deref(), Some("99.6%"));
        // Exactly 99.5 % is the boundary the rounding happens at, and it is not a full hit.
        assert_eq!(cache_share_text(995, 1000).as_deref(), Some("99.5%"));
        // Just below, and one token short of the whole thing. The cap is the point: 0.0001 % of the
        // prompt prefilled fresh is still not a full hit, and one decimal would have printed
        // `100.0%` for it.
        assert_eq!(cache_share_text(994, 1000).as_deref(), Some("99%"));
        assert_eq!(
            cache_share_text(999_999, 1_000_000).as_deref(),
            Some("99.9%")
        );
        assert_eq!(
            cache_share_text(999_999_999_999, 1_000_000_000_000).as_deref(),
            Some("99.9%")
        );
        // `cached == prompt` is the only full hit, and it prints as the whole number.
        assert_eq!(cache_share_text(1000, 1000).as_deref(), Some("100%"));
        assert_eq!(cache_share_text(128_674, 128_674).as_deref(), Some("100%"));
        // A server that cached more than it sent (a reused count) is still not over 100%.
        assert_eq!(cache_share_text(2000, 1000).as_deref(), Some("100%"));
        // Nothing to divide by: no claim at all.
        assert_eq!(cache_share_text(500, 0), None);
        // The ordinary case is unchanged, one whole number wide.
        assert_eq!(cache_share_text(19_000, 23_100).as_deref(), Some("82%"));
        assert_eq!(cache_share_text(0, 1000).as_deref(), Some("0%"));
    }

    #[test]
    fn the_cache_share_is_read_off_a_turn_and_its_totals() {
        let u = TurnUsage {
            prompt_tokens: Some(128_674),
            cached_tokens: Some(128_128),
            ..Default::default()
        };
        assert_eq!(u.cache_share_text().as_deref(), Some("99.6%"));
        assert_eq!(TurnUsage::default().cache_share_text(), None);
        assert_eq!(
            TurnUsage {
                prompt_tokens: Some(0),
                cached_tokens: Some(5),
                ..Default::default()
            }
            .cache_share_text(),
            None,
            "no prompt tokens sent is not a 100% hit"
        );

        let mut t = UsageTotals::default();
        t.add(&u);
        assert_eq!(t.cache_share_text().as_deref(), Some("99.6%"));
        assert_eq!(UsageTotals::default().cache_share_text(), None);
    }

    #[test]
    fn garbage_fields_do_not_panic_or_go_negative() {
        let body = json!({"usage": {"prompt_tokens": -5, "completion_tokens": "x"}});
        let u = TurnUsage::from_body(&body, 0);
        assert_eq!(u.prompt_tokens, None);
        assert_eq!(u.completion_tokens, None);
    }

    #[test]
    fn absurd_token_counts_saturate_instead_of_overflowing() {
        // `num` rounds a huge float to `u64::MAX`, so a garbled body must not wrap the sums.
        let body = json!({"timings": {"prompt_n": 1e20, "cache_n": 1e20, "predicted_n": 1e20}});
        let u = TurnUsage::from_body(&body, 1);
        assert_eq!(u.prompt_tokens, Some(u64::MAX));
        assert_eq!(u.total_tokens, Some(u64::MAX));
        let mut t = UsageTotals::default();
        t.add(&u);
        t.add(&u);
        assert_eq!(t.prompt_tokens, u64::MAX);
        assert_eq!(t.completion_tokens, u64::MAX);
        assert_eq!(t.cached_tokens, u64::MAX);
    }
}
