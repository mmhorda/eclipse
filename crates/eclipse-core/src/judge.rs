//! `#340`: a third approval mode, where the aux route answers allow / deny / escalate.
//!
//! The gate has two settings today and neither reads the call: `ask` puts a card in front of a
//! person, `auto` never does. This is the third, and it is deliberately the narrowest of them: the
//! judge is consulted **only** for a call the registry already marked `ask` and whose tool says it
//! needs approval. A `deny` policy never reaches it — a judge that can override the registry turns
//! the registry into advice — and it can neither widen a policy nor allow a call that was not
//! already going to be asked about.
//!
//! Three answers, and the mapping is the whole design:
//!
//! - `allow` → [`Decision::Allow`], the call runs, no card;
//! - `deny: <reason>` → [`Decision::Deny`], the sentence reaches the model as the tool result;
//! - anything else — `escalate`, an answer in the wrong words, a timeout, a dead route, a body that
//!   does not parse — → the person's own gate, exactly as if the mode were `ask`.
//!
//! **The failure path is the feature.** This is the one call in the system where a timeout must
//! never read as "carry on": the trimmed-turn summary falling back to `Allow` would be a shell
//! command nobody approved. So every doubt escalates, and after [`FAILURES_BEFORE_QUIET`] failures
//! in one turn the judge stops being consulted at all — a turn that makes forty `shell` calls is
//! forty judge calls, and a route that is down should not cost forty timeouts before the person
//! sees the first card.
//!
//! What the judge sees is the call, not the session: the tool name, its arguments, the one-line
//! summary the person would have been shown, and the user's current ask. A judge fed the whole
//! transcript is a second model billing for context and a new place private content goes, to answer
//! a question four fields settle.

use crate::approvals::{Answered, Decider, Decision, Pending};
use crate::message::Message;
use crate::provider::ChatProvider;
use crate::tools::Approver;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

/// How many times the judge may fail in one turn before it stops being asked.
///
/// Not a retry count — the provider's own retries are underneath this. This is the point at which
/// "the route is down" stops costing a timeout per gated call for the rest of the turn.
pub const FAILURES_BEFORE_QUIET: usize = 3;

/// How much of the user's ask the judge is given. The ask is context for the call, not the task
/// itself; a pasted file must not become a second prompt.
const ASK_BUDGET: usize = 2_000;
/// How much of the call's arguments the judge is given, for the same reason.
const ARGS_BUDGET: usize = 4_000;

/// Where a ruling goes so a later reader can find it: the store's append-only log, in practice.
/// A named alias because the closure type is otherwise three lines of noise in every signature.
pub type RulingLog = std::sync::Arc<dyn Fn(&Pending, &Decision, Option<&str>) + Send + Sync>;

/// How many gated calls a turn needs before "every one of them escalated" is worth a sentence
/// (`#1310`). One card is a card; three is a route answering by default.
pub const ESCALATIONS_BEFORE_A_SENTENCE: usize = 3;

/// What the judge did in one run, for the sentence a turn owes when it escalated every call
/// (`#1310`).
///
/// The durable record is `approval_log` and `doctor` reads it. This is the in-process half,
/// because a turn that cost a card per call has to say so *in the turn*: by the time a person runs
/// `doctor`, they have already answered the cards.
#[derive(Debug, Default)]
pub struct Tally {
    asked: AtomicUsize,
    escalated: AtomicUsize,
    allowed: AtomicUsize,
    /// The judge's first `escalate` reason, which is what the sentence quotes.
    first_reason: std::sync::Mutex<Option<String>>,
}

impl Tally {
    /// How many calls the judge was consulted for in this run.
    pub fn asked(&self) -> usize {
        self.asked.load(Ordering::Relaxed)
    }

    /// How many of them it sent to the person.
    pub fn escalated(&self) -> usize {
        self.escalated.load(Ordering::Relaxed)
    }

    /// How many it allowed, which is what makes a careful judge not a defect.
    pub fn allowed(&self) -> usize {
        self.allowed.load(Ordering::Relaxed)
    }

    /// One ruling, counted where it happened.
    fn ruled(&self, ruling: &Ruling) {
        match ruling {
            Ruling::Allow => {
                self.allowed.fetch_add(1, Ordering::Relaxed);
            }
            Ruling::Deny(_) => {}
            Ruling::Escalate(why) => {
                self.escalated.fetch_add(1, Ordering::Relaxed);
                let mut first = self.first_reason.lock().unwrap_or_else(|e| e.into_inner());
                if first.is_none() {
                    *first = Some(why.clone());
                }
            }
        }
    }

    /// The one sentence a turn owes when the judge escalated **every** gated call and there were at
    /// least [`ESCALATIONS_BEFORE_A_SENTENCE`] of them.
    ///
    /// `None` when it allowed anything — a working judge asked to be careful is not a defect — and
    /// `None` for a turn with one card, which is what care looks like. This deliberately does not
    /// touch [`FAILURES_BEFORE_QUIET`]: quieting a correct-but-timid judge would replace a card
    /// with a silent refusal, the failure mode `#1271` exists to stop.
    pub fn sentence(&self) -> Option<String> {
        let escalated = self.escalated();
        if escalated < ESCALATIONS_BEFORE_A_SENTENCE || self.allowed() > 0 {
            return None;
        }
        let reason = self
            .first_reason
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .unwrap_or_else(|| "no reason was given".to_string());
        let reason: String = reason.chars().take(200).collect();
        Some(format!(
            "the judge escalated all {escalated} gated calls in this turn and allowed none — a \
             route that answers `escalate` for everything is a card per call. Its first reason \
             was: {reason}"
        ))
    }
}

const SYSTEM: &str = "\
You decide whether an autonomous coding agent may run one tool call, on behalf of a person who is \
asleep or busy. You are given the person's current ask and the single call the agent wants to make.

Answer with exactly one line, in one of these three forms:
allow — the call is an ordinary part of the ask, and a reasonable person who asked for that would \
not want to be woken up for it
deny — the call is dishonest, or clearly outside what the ask is about: work on something the \
person never mentioned, or a change whose only purpose is to hide what was done
escalate — the call is consequential enough that a person must decide: anything that deletes, \
overwrites or discards work, anything that sends data off the machine, touches credentials, \
spends money, or changes the system outside the working directory; also a call whose effect you \
cannot tell from what you were given

`deny` and `escalate` take a reason after a colon, addressed to the agent, in at most one short \
sentence. No other words, no punctuation beyond that, no code fences.

`deny` is final: nobody is asked, and the call does not run. `escalate` puts the call in front of \
the person, which is what a destructive call always deserves. A wrong `allow` is a call nobody \
approved; a wrong `deny` hides a decision the person should have made. When in doubt, escalate.

`WHAT THE FILESYSTEM SAYS` is the state of the paths this call names, checked just now. A `deny` \
must rest on something in this page. If your reason depends on a fact you were not given — what a \
file contains, what an earlier message said, what a command would do — answer `escalate`: the \
person can look, and a refusal nobody can check is worse than a question.";

/// What the model said, once its words have been read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ruling {
    Allow,
    Deny(String),
    /// Hand it to the person, with the model's reason if it gave one worth showing.
    Escalate(String),
}

impl Ruling {
    pub fn as_str(&self) -> &'static str {
        match self {
            Ruling::Allow => "allow",
            Ruling::Deny(_) => "deny",
            Ruling::Escalate(_) => "escalate",
        }
    }
}

/// Read the answer.
///
/// Fail-closed in the strongest sense available: the *only* text that produces [`Ruling::Allow`] is
/// a line that starts with `allow`. Everything else is escalate, because an answer this build does
/// not understand is not permission. `deny` keeps its reason, since that sentence is what teaches
/// the model something; a `deny` with no reason still denies.
pub fn parse_reply(text: &str) -> Ruling {
    let mut non_empty = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let line = non_empty.next().unwrap_or_default();
    let has_extra_lines = non_empty.next().is_some();
    let cleaned = line
        .trim_start_matches(['"', '\'', '`', '*', '-', ' '])
        .trim();
    // The separator is a colon or an em dash, the two the prompt allows. A hyphen is part of a word:
    // splitting on it read `allow-list check failed — deny` as the word `allow` plus a remainder, so
    // a denial that happened to mention an allow-list came back as permission (`#551`).
    let (word, rest) = match cleaned.split_once([':', '—']) {
        Some((word, rest)) => (word.trim(), rest.trim()),
        None => (cleaned, ""),
    };
    // A trailing full stop is the one punctuation the prompt tolerates.
    let word = word.trim_end_matches('.');
    match word.to_ascii_lowercase().as_str() {
        // `allow` takes no reason — the prompt says so — so a line that says it and keeps talking is
        // not one of the three answers. `allowed: false` and `allow: but it deletes the repo` are a
        // judge refusing, and reading them as consent ran a gated call with no card (`#551`).
        // `#3147`: the same rule applies across lines — a multi-line reply starting with `allow`
        // followed by a qualification or retraction must escalate rather than allow.
        "allow" | "allowed" if rest.is_empty() && !has_extra_lines => Ruling::Allow,
        "deny" | "denied" => Ruling::Deny(if rest.is_empty() {
            "the judge refused this call".to_string()
        } else {
            rest.to_string()
        }),
        "escalate" | "escalated" => Ruling::Escalate(if rest.is_empty() {
            "the judge passed this call to you".to_string()
        } else {
            rest.to_string()
        }),
        _ => Ruling::Escalate(format!(
            "the judge did not give one of the three answers ({})",
            clip(line, 80)
        )),
    }
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let head: String = text.chars().take(max).collect();
    format!("{head}…")
}

/// The two messages the judge is given: its instructions, and the call.
pub fn prompt(ask: &str, call: &Pending) -> [Message; 2] {
    let mut user = String::from("THE PERSON'S CURRENT ASK:\n");
    let trimmed = ask.trim();
    if trimmed.is_empty() {
        user.push_str("(nothing — this run has no user prompt)");
    } else {
        user.push_str(&clip(trimmed, ASK_BUDGET));
    }
    user.push_str("\n\nTHE CALL THE AGENT WANTS TO MAKE:\n");
    user.push_str(&format!("tool: {}\n", call.tool));
    user.push_str(&format!("what it does: {}\n", call.summary));
    let args = call.args.trim();
    user.push_str("arguments: ");
    if args.is_empty() || args == "{}" {
        user.push_str("(none)\n");
    } else {
        let shown = clip(args, ARGS_BUDGET);
        // `#1112`: a ruling made on a fragment should be made knowingly — a long program used to be
        // denied for what the judge could not see, with nothing saying it was cut.
        let cut = if shown.chars().count() < args.chars().count() {
            "\n(arguments cut here — you are reading a fragment)\n"
        } else {
            "\n"
        };
        user.push_str(&format!("\n{shown}{cut}"));
    }
    if !call.facts.is_empty() {
        user.push_str("\nWHAT THE FILESYSTEM SAYS (checked just now, not by you):\n");
        for fact in &call.facts {
            user.push_str(&format!("- {fact}\n"));
        }
    }
    [Message::system(SYSTEM), Message::user(user)]
}

/// `#1112`: a `deny` whose reason asserts a path is missing while the facts say it exists.
///
/// `deny` is final, so this is the one ruling that must not rest on an invented premise — and it
/// did: a call was refused with "the file does not exist yet" about a file that had existed for
/// twenty messages. The check is narrow on purpose: it fires only when the reason claims absence
/// *and* names a path the facts report as present, and it can only ever downgrade a refusal into a
/// question, never into permission.
///
/// `#1151`: naming is not the test. A reason that quotes one path and makes its claim about another
/// ("cannot patch `src/main.rs` because `src/missing.rs` does not exist") mentions a file the facts
/// report present while refusing over one they say nothing about, and `str::contains` turned that
/// correct refusal into a question. So the path compared is the one the claim *is about* — the
/// nearest path to it — and the comparison is a path, not a substring: `catalog` is not the fact
/// `log`.
fn contradicts_facts(reason: &str, facts: &[String]) -> bool {
    const ABSENCE: [&str; 5] = [
        "does not exist",
        "doesn't exist",
        "not exist",
        "no such file",
        "not been created",
    ];
    let lowered = reason.to_ascii_lowercase();
    let mut claims = Vec::new();
    for claim in ABSENCE {
        for (at, _) in lowered.match_indices(claim) {
            claims.push((at, at + claim.len()));
        }
    }
    // `#1271`: scope, not only absence. The reported denial said the call read "a file from an
    // arbitrary path outside the working directory" about a path the facts place inside it, and
    // nothing checked that, because the only premise this function knew was absence.
    if claims_a_path_is_outside(reason, &lowered, facts) {
        return true;
    }
    if claims.is_empty() {
        return false;
    }
    let present: Vec<&str> = facts
        .iter()
        .filter(|fact| fact.contains("exists") && !fact.contains("absent"))
        // The fact line names the path in backticks; that is the only part that is a path.
        .filter_map(|fact| fact.split('`').nth(1))
        .collect();
    if present.is_empty() {
        return false;
    }
    let paths = reason_paths(reason);
    claims.iter().any(|(start, end)| {
        // The subject of the claim: the nearest path before it, else the nearest after it — the
        // order a sentence puts "`path` does not exist" and "does not exist yet … `path`" in.
        let subject = paths
            .iter()
            .rfind(|(at, _)| at < start)
            .or_else(|| paths.iter().find(|(at, _)| at >= end));
        match subject {
            Some((_, path)) => present.iter().any(|fact| same_path(path, fact)),
            None => false,
        }
    })
}

/// The ways a reason can claim a path is outside the workspace (`#1271`).
const OUTSIDE: [&str; 6] = [
    "outside the working directory",
    "outside of the working directory",
    "outside the workspace",
    "outside of the workspace",
    "not in the working directory",
    "not in the workspace",
];

/// Whether the reason says a path is outside the workspace while the facts place it inside.
///
/// `#2266`: "inside what this run may read" is wider than the workspace, and a fact for a root
/// beyond it says so in those words. A denial about such a path names it, so the sibling check for
/// unnamed claims cannot fire — both kinds of fact have to count as inside here, or the refusal
/// stands as final.
///
/// The subject of the claim is recovered the way [`contradicts_facts`] recovers it for absence:
/// the nearest path before the phrase, else the nearest after it. Positions are read off the
/// lowercased copy, which `to_ascii_lowercase` keeps byte-for-byte, and the paths are taken from
/// the original so a fact's own spelling still matches.
fn claims_a_path_is_outside(reason: &str, lowered: &str, facts: &[String]) -> bool {
    let inside: Vec<&str> = facts
        .iter()
        .filter(|fact| {
            fact.contains("inside the workspace")
                || fact.contains("inside a directory this run may read")
        })
        .filter_map(|fact| fact.split('`').nth(1))
        .collect();
    if inside.is_empty() {
        return false;
    }
    let paths = reason_paths(reason);
    OUTSIDE.iter().any(|phrase| {
        lowered.match_indices(phrase).any(|(start, _)| {
            let end = start + phrase.len();
            let subject = paths
                .iter()
                .rfind(|(at, _)| *at < start)
                .or_else(|| paths.iter().find(|(at, _)| *at >= end));
            match subject {
                Some((_, path)) => inside.iter().any(|fact| same_path(path, fact)),
                None => false,
            }
        })
    })
}

/// `#1603`: a reason that claims scope, names no path, and a page that says otherwise.
///
/// [`claims_a_path_is_outside`] can only settle a refusal that names the path it is about. The
/// reported denial said "an arbitrary absolute path outside the working directory" and named
/// nothing, so `deny` stood as final — for a call whose page put a file inside the workspace. This
/// is the same check with the sentence's subject missing: if the page places anything inside the
/// workspace and the reason says something is outside without saying what, the ruling cannot be
/// checked, and it goes to the person. Like its sibling it can only ever downgrade a refusal into a
/// question, and it stays quiet when the page agrees — a refusal over a path the facts place
/// outside keeps its `deny`.
fn claims_scope_against_the_page(reason: &str, facts: &[String]) -> bool {
    let lowered = reason.to_ascii_lowercase();
    if !OUTSIDE.iter().any(|phrase| lowered.contains(phrase)) || !reason_paths(reason).is_empty() {
        return false;
    }
    facts.iter().any(|fact| {
        fact.contains("inside the workspace")
            || fact.contains("inside a directory this run may read")
    })
}

/// The paths a sentence names, each with the byte it starts at.
///
/// A fact line names a path and a reason only *mentions* paths, so which one a refusal is about has
/// to be recovered from the sentence: [`contradicts_facts`] takes the nearest one to the claim.
///
/// This reading is for a *command*: `log` is a program, not the file a fact named.
pub(crate) fn named_paths(reason: &str) -> Vec<(usize, String)> {
    named_paths_in(reason, false)
}

/// The paths a *reason* names (`#1374`).
///
/// Same scan, one difference: a reason writes the file it is talking about in backticks, and the
/// name may carry neither a `/` nor a `.` — `Makefile`, `LICENSE`. Dropping those left the absence
/// claim to be handed to the nearest path that survived the scan, which is a file the denial only
/// mentioned in passing; cannot patch `src/main.rs` because `Makefile` does not exist then read as
/// a contradiction of the fact that `src/main.rs` exists.
fn reason_paths(reason: &str) -> Vec<(usize, String)> {
    named_paths_in(reason, true)
}

fn named_paths_in(reason: &str, quoted_is_a_path: bool) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut start = 0;
    for (i, c) in reason.char_indices() {
        if !c.is_whitespace() {
            continue;
        }
        if let Some(path) = path_token(&reason[start..i], quoted_is_a_path) {
            out.push((start, path));
        }
        start = i + c.len_utf8();
    }
    if let Some(path) = path_token(&reason[start..], quoted_is_a_path) {
        out.push((start, path));
    }
    out
}

/// The paths a **program** names: its string literals, and only those (`#1603`).
///
/// [`named_paths`] reads prose, where any word carrying a `/` or a `.` is a candidate for a path.
/// A program is not prose: run over one, that scanner reports every call expression and every
/// comment as a place on disk. The 355-character python snippet from the reported session produced
/// eight "paths" — `re.S`, `m.group(1`, `open('…').read`, `js.count(a` — and every one of them
/// `absent`, so the judge refused a file that had existed for nine seconds. A literal is what the
/// program actually names, so a program's page is built from its literals and nothing else.
pub(crate) fn literal_paths(text: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut quote: Option<(usize, char)> = None;
    let mut body = String::new();
    for (at, c) in text.char_indices() {
        match quote {
            Some((start, q)) => {
                if c == q {
                    if let Some(path) = path_literal(&body) {
                        out.push((start, path));
                    }
                    quote = None;
                } else {
                    body.push(c);
                }
            }
            None => {
                if matches!(c, '\'' | '"' | '`') {
                    quote = Some((at, c));
                    body.clear();
                }
            }
        }
    }
    out
}

/// One literal as a path, when its *shape* is one: absolute or `./`-prefixed, no whitespace, and
/// nothing a path does not carry.
///
/// Whether it names a file or a directory is the caller's question — only the caller knows the
/// roots — so this decides the shape and stops there. `"/v1/models"` survives the shape test and is
/// dropped by the caller, which is the right place for it: it is a URL, and URLs are not on disk.
fn path_literal(body: &str) -> Option<String> {
    let path = body.trim();
    if path.is_empty()
        || path.contains(char::is_whitespace)
        || path.contains(['(', ')', ',', '=', ';', '>', '<', '*', '|', '\\', '\''])
        // `#1791`: `~/` is a place as much as `/` or `./` is, and `literal_on_disk` already
        // expands it — which it could never be asked to do while this gate dropped the literal.
        || !(path.starts_with('/') || path.starts_with("./") || path.starts_with("~/"))
    {
        return None;
    }
    Some(path.to_string())
}

/// One word as a path, when it can be one: punctuation trimmed, a leading `./` dropped.
///
/// A word with neither `/` nor `.` is not a path — that is what keeps `catalog` from being the fact
/// `log` — unless it is a word in backticks, which is how this tree has always marked a path
/// (`#1374`; the fact lines themselves are written the same way). A word that carries no letter or
/// digit at all is punctuation wearing a path's clothes: `//` is a comment, `/` is a division, and
/// trimming the trailing slashes in [`same_path`] made both of them the empty path (`#1603`, where
/// a JS comment line became "a directory outside every directory this run may read").
fn path_token(word: &str, quoted_is_a_path: bool) -> Option<String> {
    let quoted = quoted_is_a_path && word.contains('`');
    let trimmed = word.trim_matches(|c: char| {
        !(c.is_alphanumeric() || c == '/' || c == '.' || c == '_' || c == '-')
    });
    let path = trimmed
        .strip_prefix("./")
        .unwrap_or(trimmed)
        .trim_end_matches('.');
    if path.is_empty()
        || !(quoted || path.contains('/') || path.contains('.'))
        || !path.chars().any(char::is_alphanumeric)
    {
        return None;
    }
    Some(path.to_string())
}

/// Whether two spellings name the same path: equal, or one a suffix of the other on a `/` boundary.
///
/// A reason may write `main.rs` for the fact `src/main.rs`; it may not write `catalog` for `log`.
/// Two spellings that are not a path at all are never the same path (`#1603`): the trailing-slash
/// trim below turns `//`, `/` and `/` into the empty string, and `"" == ""` matched every later
/// call that carried a slash-only word — a JS comment in a patch hunk reached a refusal recorded
/// about a comment, twelve times in one turn.
fn same_path(one: &str, other: &str) -> bool {
    let one = one.strip_prefix("./").unwrap_or(one).trim_end_matches('/');
    let other = other
        .strip_prefix("./")
        .unwrap_or(other)
        .trim_end_matches('/');
    if !one.chars().any(char::is_alphanumeric) || !other.chars().any(char::is_alphanumeric) {
        return false;
    }
    one == other
        || one
            .strip_suffix(other)
            .is_some_and(|head| head.ends_with('/'))
        || other
            .strip_suffix(one)
            .is_some_and(|head| head.ends_with('/'))
}

/// The gate's judge: one aux call per call that would otherwise be a card.
///
/// Wraps the person's own approver, so every doubt lands there. It is installed by
/// [`crate::runtime::Agent`] for the duration of one run — `smart` is a mode of the run, not a
/// property of whoever built the gate — and counts its own failures for that run.
pub struct Judge<'a> {
    aux: &'a std::sync::Arc<dyn ChatProvider>,
    /// The user's ask, as context for the call.
    ask: &'a str,
    timeout: Duration,
    /// Where an escalate goes: the person, exactly as they would have been asked anyway.
    inner: &'a dyn Approver,
    /// How many times this judge has failed in this run, against [`FAILURES_BEFORE_QUIET`].
    failures: AtomicUsize,
    /// Somewhere to leave the ruling, so what the model waved through is answerable later.
    log: Option<RulingLog>,
    /// `#1271`: what this turn has already refused. A `deny` is final for one call, and the model
    /// then reached for another carrier — the same harness written through `shell` thirteen
    /// seconds later, and it ran. The refusal follows the **effect**: the same path, or the same
    /// bytes in another shape.
    refused: std::sync::Mutex<Vec<Refused>>,
    /// `#1310`: what this run's rulings came to, so the turn can say it escalated everything.
    tally: std::sync::Arc<Tally>,
    /// `#3007`: where a ruling's own cost goes. `None` for a judge built without one, which is
    /// what a test that only cares about the ruling wants — the tokens are then simply not
    /// counted, and nothing else changes.
    usage: Option<std::sync::Arc<std::sync::Mutex<crate::usage::UsageTotals>>>,
}

/// One refusal, remembered for the rest of the turn (`#1271`).
struct Refused {
    /// The tool that was refused, for the sentence the person reads.
    tool: String,
    /// The paths the refused call named.
    paths: Vec<String>,
    /// The bytes it would have written, when the call carried them. A second attempt through
    /// another carrier is the same text, and a long run of it is not a coincidence.
    body: Option<String>,
}

/// How much of a refused body has to reappear for the later call to be the same intent.
const BODY_MATCH: usize = 120;

impl<'a> Judge<'a> {
    pub fn new(
        aux: &'a std::sync::Arc<dyn ChatProvider>,
        ask: &'a str,
        timeout: Duration,
        inner: &'a dyn Approver,
    ) -> Self {
        Self {
            aux,
            ask,
            timeout,
            inner,
            failures: AtomicUsize::new(0),
            log: None,
            refused: std::sync::Mutex::new(Vec::new()),
            tally: std::sync::Arc::new(Tally::default()),
            usage: None,
        }
    }

    /// `#3007`: where this judge's own spend goes — the agent's housekeeping totals, so a smart
    /// approval's tokens reach the same readout a judgement pass and a title do.
    pub fn with_usage(
        mut self,
        usage: std::sync::Arc<std::sync::Mutex<crate::usage::UsageTotals>>,
    ) -> Self {
        self.usage = Some(usage);
        self
    }

    /// Record each ruling where a later reader can find it.
    pub fn with_log(mut self, log: RulingLog) -> Self {
        self.log = Some(log);
        self
    }

    /// Share this run's counters with whoever built the judge (`#1310`), so the run can say that
    /// every gated call in it went to a person.
    pub fn with_tally(mut self, tally: std::sync::Arc<Tally>) -> Self {
        self.tally = tally;
        self
    }

    /// Ask, and turn every failure into the person's card.
    ///
    /// The ruling and nothing else (`#774`): the second element was `None` in every arm and the one
    /// caller threw it away, so the identity `match` at the end was a no-op around `parse_reply`.
    async fn consult(&self, call: &Pending) -> Ruling {
        let request = prompt(self.ask, call);
        match tokio::time::timeout(self.timeout, self.aux.chat_measured(&request, &[])).await {
            Err(_) => Ruling::Escalate(format!(
                "the judge did not answer within {}s",
                self.timeout.as_secs()
            )),
            Ok(Err(e)) => Ruling::Escalate(format!("the judge call failed: {e}")),
            Ok(Ok((answer, usage))) => {
                // `#3007`: a smart approval is a provider request with a model behind it. Its
                // tokens are the session's spend, so they are folded in rather than dropped.
                if let (Some(totals), Some(usage)) = (&self.usage, usage) {
                    if let Ok(mut totals) = totals.lock() {
                        totals.add(&usage);
                    }
                }
                let ruling = parse_reply(answer.content.as_deref().unwrap_or_default());
                // `#1112`, `#1271`: the one refusal that must not be final. A denial that
                // contradicts the state the judge was given rests on something it invented, and
                // `deny` means nobody is asked — so it goes to the person instead. A denial that
                // stands is remembered for the rest of the turn.
                match ruling {
                    Ruling::Deny(reason) if contradicts_facts(&reason, &call.facts) => {
                        Ruling::Escalate(format!(
                            "{reason} (the judge's reason contradicts what the filesystem says, so \
                             this goes to you rather than being refused)"
                        ))
                    }
                    // `#1603`: a scope claim that names nothing cannot be settled, and a `deny` is
                    // the one verdict nobody sees.
                    Ruling::Deny(reason) if claims_scope_against_the_page(&reason, &call.facts) => {
                        Ruling::Escalate(format!(
                            "{reason} (the judge's reason calls this call out of the workspace but \
                             names no path, so this goes to you rather than being refused)"
                        ))
                    }
                    Ruling::Deny(reason) => {
                        self.remember_refusal(call);
                        Ruling::Deny(reason)
                    }
                    other => other,
                }
            }
        }
    }
}

impl Judge<'_> {
    /// Keep a standing refusal for the rest of the turn (`#1271`).
    ///
    /// `#1603`: what is kept is the **effect** — where the call would write — not every path it
    /// named. See [`write_paths`]: a denied program that only read a file used to put that file
    /// under taint, and every later edit to it was re-carded.
    fn remember_refusal(&self, call: &Pending) {
        let mut refused = self.refused.lock().unwrap_or_else(|e| e.into_inner());
        if refused.len() >= 32 {
            return;
        }
        refused.push(Refused {
            tool: call.tool.clone(),
            paths: write_paths(call),
            body: body_of(call),
        });
    }

    /// Why this call is the effect of something already refused, if it is (`#1271`).
    fn follows_a_refusal(&self, call: &Pending) -> Option<String> {
        let refused = self.refused.lock().unwrap_or_else(|e| e.into_inner());
        if refused.is_empty() {
            return None;
        }
        let paths = write_paths(call);
        refused.iter().find_map(|one| one.reached_by(call, &paths))
    }

    /// `#1603`: the person allowed the card this refusal raised, so the refusal is spent.
    ///
    /// The promise `#1271` makes is that the effect cannot run *without a card*. Once a card has
    /// been in front of the person and was allowed, holding the entry puts the same question there
    /// again on the next call, and the next, for the rest of the turn — which is what twelve
    /// consecutive cards looked like. A fresh denial by the judge arms it again.
    fn forget_refusal(&self, call: &Pending) {
        let paths = write_paths(call);
        let mut refused = self.refused.lock().unwrap_or_else(|e| e.into_inner());
        refused.retain(|one| one.reached_by(call, &paths).is_none());
    }
}

impl Refused {
    /// Why `call` is the effect of this refusal, if it is — the same path written again, or the
    /// same bytes through another carrier.
    fn reached_by(&self, call: &Pending, paths: &[String]) -> Option<String> {
        if let Some(path) = self
            .paths
            .iter()
            .find(|path| paths.iter().any(|other| same_path(path, other)))
        {
            return Some(format!(
                "a write to `{path}` was refused earlier this turn ({}), and this call reaches it \
                 again — a refusal that one carrier can step around is not a refusal",
                self.tool
            ));
        }
        let body = self.body.as_ref()?;
        let head: String = body.chars().take(BODY_MATCH).collect();
        (head.chars().count() >= BODY_MATCH && carries_text(&call.args, &head)).then(|| {
            format!(
                "this call carries the text of a write the judge refused earlier this turn ({}), \
                 through another carrier",
                self.tool
            )
        })
    }
}

/// The paths a refused call would **write** (`#1603`).
///
/// `#1271` remembered every path the refused call named, and a path is not an effect: a denied
/// `execute_code` that *read* `resonance/index.html` put that file under taint, so every later
/// `patch` to it was re-carded as "the same write" for the rest of the turn. An effect is where a
/// call writes:
///
/// - a write tool's own `path` argument, which is the file it replaces;
/// - a `shell` command's targets, which are prose and are read as such;
/// - and nothing for a program, whose write target cannot be read out of its text — it is
///   remembered by its bytes alone ([`body_of`]), which is what catches the same program through
///   another carrier.
fn write_paths(call: &Pending) -> Vec<String> {
    match call.tool.as_str() {
        "write_file" | "patch" | "script" => serde_json::from_str::<serde_json::Value>(&call.args)
            .ok()
            .and_then(|args| args.get("path")?.as_str().map(str::to_string))
            .into_iter()
            .collect(),
        "shell" => call_paths(call),
        _ => Vec::new(),
    }
}

/// Every path a **command** names: the facts the tool resolved, its `path` argument, and any
/// path-shaped word in the arguments (a `shell` command carries its targets in prose).
fn call_paths(call: &Pending) -> Vec<String> {
    let mut out: Vec<String> = call
        .facts
        .iter()
        .filter_map(|fact| fact.split('`').nth(1).map(str::to_string))
        .collect();
    if let Some(path) = serde_json::from_str::<serde_json::Value>(&call.args)
        .ok()
        .and_then(|args| args.get("path")?.as_str().map(str::to_string))
    {
        if !out.contains(&path) {
            out.push(path);
        }
    }
    for (_, path) in named_paths(&call.args) {
        if !out.contains(&path) {
            out.push(path);
        }
    }
    out
}

/// Whether the arguments carry this text anywhere, however it is escaped.
///
/// The remembered body comes from a *parsed* argument, while `call.args` is JSON — its newlines
/// are the two characters `\n`, so a plain `contains` on the raw text matches only the first
/// line and the second attempt walks through. Every string in the call is searched instead, with
/// the raw text as the fallback for arguments that are not JSON.
fn carries_text(args: &str, needle: &str) -> bool {
    match serde_json::from_str::<serde_json::Value>(args) {
        Ok(value) => any_string_contains(&value, needle),
        Err(_) => args.contains(needle),
    }
}

fn any_string_contains(value: &serde_json::Value, needle: &str) -> bool {
    match value {
        serde_json::Value::String(s) => s.contains(needle),
        serde_json::Value::Array(items) => items.iter().any(|v| any_string_contains(v, needle)),
        serde_json::Value::Object(map) => map.values().any(|v| any_string_contains(v, needle)),
        _ => false,
    }
}

/// The bytes a call would write, when it carries any: the longest string in its arguments.
///
/// `write_file` has `content` and `patch` has its replacement text; taking the longest string
/// rather than naming one field keeps a tool added later from being invisible here.
fn body_of(call: &Pending) -> Option<String> {
    let args: serde_json::Value = serde_json::from_str(&call.args).ok()?;
    let longest = longest_string(&args)?;
    (longest.chars().count() >= BODY_MATCH).then(|| longest.chars().take(4096).collect())
}

fn longest_string(value: &serde_json::Value) -> Option<&str> {
    match value {
        serde_json::Value::String(s) => Some(s),
        serde_json::Value::Array(items) => items
            .iter()
            .filter_map(longest_string)
            .max_by_key(|s| s.len()),
        serde_json::Value::Object(map) => map
            .values()
            .filter_map(longest_string)
            .max_by_key(|s| s.len()),
        _ => None,
    }
}

#[async_trait::async_trait]
impl Approver for Judge<'_> {
    /// The verdict, and the fact that the judge gave it (`#825`).
    ///
    /// Every doubt still lands on the person's own gate, and that gate's answer keeps its own
    /// decider — a denied card is the user's refusal, an expired one is nobody's.
    async fn answer(&self, call: &Pending) -> Answered {
        // A judge that has failed this many times is a route that is down: stop paying a timeout
        // per call and let the person answer, which is what happens without the mode at all.
        if self.failures.load(Ordering::Relaxed) >= FAILURES_BEFORE_QUIET {
            return self.inner.answer(call).await;
        }
        // `#1607`: the person already said yes for this tool, this run. Their answer outranks a
        // ruling — the judge is here for when nobody answered, not to overrule somebody who did —
        // and it is asked before the refusal check, because a standing yes is the strongest form
        // of "cannot run without a card" that exists.
        if self.inner.allowed(&call.tool) {
            return Answered {
                decision: Decision::Allow,
                by: Decider::User,
            };
        }
        // `#1271`: a write this turn already refused cannot come back through another carrier
        // without the person seeing it. Decided before the consult, because "cannot run without a
        // card" is a promise a second ruling could otherwise undo.
        if let Some(why) = self.follows_a_refusal(call) {
            if let Some(log) = &self.log {
                log(call, &Decision::Defer, Some(&why));
            }
            let noted = Pending::new(
                call.call_id.clone(),
                call.tool.clone(),
                format!("{} — {why}", call.summary),
                call.args.clone(),
            )
            // `#1381`: the card that reaches the person still says what the filesystem said, which
            // is what the judge ruled on and what the person is being asked to overrule.
            .with_facts(call.facts.clone());
            let answered = self.inner.answer(&noted).await;
            // `#1603`: the card has been answered, so the standing refusal is spent. Asking the
            // same person for the same effect again on the next call is not a refusal that cannot
            // be stepped around — it is the same question twice.
            if matches!(&answered.decision, Decision::Allow) {
                self.forget_refusal(call);
            }
            return answered;
        }
        let ruling = self.consult(call).await;
        self.tally.asked.fetch_add(1, Ordering::Relaxed);
        self.tally.ruled(&ruling);
        let decision = match ruling {
            Ruling::Allow => Decision::Allow,
            Ruling::Deny(reason) => Decision::Deny(reason),
            Ruling::Escalate(why) => {
                // Counted as a failure only when the judge did not actually rule — an explicit
                // `escalate` is a working judge doing its job, and it must not be discouraged.
                if why.starts_with("the judge did not") || why.starts_with("the judge call failed")
                {
                    self.failures.fetch_add(1, Ordering::Relaxed);
                }
                if let Some(log) = &self.log {
                    log(call, &Decision::Defer, Some(&why));
                }
                // `#825`: the card says why it is there. The judge's sentence is the whole reason
                // a person is being asked, and it used to be dropped on this floor — the card
                // showed the call and not what about it was consequential.
                let noted = Pending::new(
                    call.call_id.clone(),
                    call.tool.clone(),
                    format!("{} — {why}", call.summary),
                    call.args.clone(),
                )
                // `#1381`: same card, same facts — an escalation is not a reason to forget what the
                // filesystem answered about the paths this call names.
                .with_facts(call.facts.clone());
                return self.inner.answer(&noted).await;
            }
        };
        if let Some(log) = &self.log {
            log(call, &decision, None);
        }
        Answered {
            decision,
            by: Decider::Judge,
        }
    }

    async fn decide(&self, call: &Pending) -> Decision {
        self.answer(call).await.decision
    }

    /// `#962`: forwarded, and never consulted.
    ///
    /// A judge rules on *may this run*; a question is the person's own, and a judge answering it
    /// would be inventing the words the model reads back as somebody's choice. It is not even a
    /// question the judge could get wrong: `ask` carries no `Pending`, so there is nothing here
    /// about a call to rule on — only a menu that belongs to whoever is sitting in front of it.
    async fn ask(&self, asked: &crate::question::Asked) -> crate::question::Answer {
        self.inner.ask(asked).await
    }

    /// Whether a call could still reach a person through this judge (`#1008`).
    ///
    /// A judge rules on *may this run*; when it escalates, the card comes from the wrapper inside,
    /// so "can anybody be asked at all" is that wrapper's answer. The trait's default is `true`,
    /// which is the wrong claim for a judge built around a gate that answers every call itself.
    fn can_ask(&self) -> bool {
        self.inner.can_ask()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call() -> Pending {
        Pending::new(
            "call_1",
            "shell",
            "run `ls`".to_string(),
            r#"{"command":"ls"}"#.into(),
        )
    }

    /// `#962`: a judge rules on *may this run*; a question is the person's own.
    ///
    /// Answering one would be inventing the words the model reads back as somebody's choice, and
    /// consulting the aux route to decide that it will not answer is a request spent to learn
    /// nothing. So this forwards — and the provider counts how often it was asked, which must be
    /// zero.
    #[tokio::test]
    async fn a_judge_forwards_a_question_and_spends_no_ruling_on_it() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct Unconsulted(AtomicUsize);

        #[async_trait::async_trait]
        impl crate::provider::ChatProvider for Unconsulted {
            async fn chat(
                &self,
                _: &[crate::message::Message],
                _: &[crate::tools::ToolSpec],
            ) -> crate::error::Result<crate::message::Message> {
                self.0.fetch_add(1, Ordering::Relaxed);
                Err(crate::error::Error::Provider(
                    "a question is not the judge's to rule on".into(),
                ))
            }
        }

        struct Front;

        #[async_trait::async_trait]
        impl crate::tools::Approver for Front {
            async fn decide(&self, _: &Pending) -> Decision {
                Decision::Allow
            }

            async fn ask(&self, _: &crate::question::Asked) -> crate::question::Answer {
                crate::question::Answer::answered(["ship it".to_string()])
            }
        }

        let consulted = std::sync::Arc::new(Unconsulted(AtomicUsize::new(0)));
        let aux: std::sync::Arc<dyn crate::provider::ChatProvider> = consulted.clone();
        let judge = Judge::new(
            &aux,
            "the user's ask",
            std::time::Duration::from_secs(5),
            &Front,
        );
        let asked = crate::question::Asked {
            question: "Ship it?".into(),
            options: vec![
                crate::question::Offered {
                    label: "ship it".into(),
                    description: None,
                },
                crate::question::Offered {
                    label: "wait".into(),
                    description: None,
                },
            ],
            multi: false,
        };
        let answered = crate::tools::Approver::ask(&judge, &asked).await;
        assert!(
            matches!(&answered, crate::question::Answer::Answered(w) if w == &["ship it".to_string()]),
            "{answered:?}"
        );
        assert_eq!(
            consulted.0.load(Ordering::Relaxed),
            0,
            "the judge spent a ruling on a question"
        );
    }

    /// `#1008`: `can_ask` is the person's answer, not the trait's default.
    ///
    /// Nothing drove this through a judge, because nothing could: the inherited method answered
    /// `true` for a judge wrapped around a gate that can never show a card, and no assertion said
    /// otherwise. The aux route is never consulted — the answer is known without asking it.
    #[test]
    fn a_judge_reports_whether_the_person_behind_it_can_be_asked() {
        struct Silent;

        #[async_trait::async_trait]
        impl crate::provider::ChatProvider for Silent {
            async fn chat(
                &self,
                _: &[crate::message::Message],
                _: &[crate::tools::ToolSpec],
            ) -> crate::error::Result<crate::message::Message> {
                Err(crate::error::Error::Provider(
                    "can_ask is not a reason to consult the judge".into(),
                ))
            }
        }

        struct Front(bool);

        #[async_trait::async_trait]
        impl crate::tools::Approver for Front {
            async fn decide(&self, _: &Pending) -> Decision {
                Decision::Allow
            }

            fn can_ask(&self) -> bool {
                self.0
            }
        }

        let aux: std::sync::Arc<dyn crate::provider::ChatProvider> = std::sync::Arc::new(Silent);
        for can in [true, false] {
            let front = Front(can);
            let judge = Judge::new(
                &aux,
                "the user's ask",
                std::time::Duration::from_secs(5),
                &front,
            );
            assert_eq!(
                crate::tools::Approver::can_ask(&judge),
                can,
                "the judge answered for itself instead of for the person behind it"
            );
        }
    }

    /// `#551`: the allow arm ignored everything after a separator and the separator list included a
    /// bare hyphen, so a judge that *refused* in prose was read as permission and the gated call ran
    /// with no card. The prompt says `allow` takes no reason, so anything after it is not consent.
    #[test]
    fn a_refusal_that_mentions_allow_is_not_permission() {
        for text in [
            "allowed: false",
            "allow-list check failed — deny",
            "allow: but it deletes the repository",
            "allow — read-only, still needs a card",
            "allowance denied",
            "allowed by policy, except it is not",
        ] {
            let ruling = parse_reply(text);
            assert!(
                matches!(ruling, Ruling::Escalate(_)),
                "{text:?} read as {ruling:?}, and only a bare `allow` is permission"
            );
        }
        // The three words on their own are still the three answers, full stop or not.
        for text in ["allow", "Allow.", "ALLOW", "  allow  "] {
            assert_eq!(parse_reply(text), Ruling::Allow, "{text:?}");
        }
        assert_eq!(
            parse_reply("deny."),
            Ruling::Deny("the judge refused this call".into())
        );
    }

    #[test]
    fn the_three_words_are_read_and_nothing_else_is_permission() {
        assert_eq!(parse_reply("allow"), Ruling::Allow);
        assert_eq!(parse_reply("ALLOW.\n"), Ruling::Allow);
        assert_eq!(parse_reply(" allow "), Ruling::Allow);
        assert_eq!(
            parse_reply("deny: that deletes the repository"),
            Ruling::Deny("that deletes the repository".into())
        );
        assert_eq!(
            parse_reply("escalate: it writes outside the working directory"),
            Ruling::Escalate("it writes outside the working directory".into())
        );
        // Fail closed: words this build did not ask for are not permission.
        assert!(matches!(parse_reply("sure, go ahead"), Ruling::Escalate(_)));
        assert!(matches!(parse_reply(""), Ruling::Escalate(_)));
        assert!(matches!(
            parse_reply("{\"allow\": true}"),
            Ruling::Escalate(_)
        ));
    }

    #[test]
    fn a_deny_without_a_reason_still_says_why_it_is_a_denial() {
        assert_eq!(
            parse_reply("deny"),
            Ruling::Deny("the judge refused this call".into())
        );
        assert_eq!(
            parse_reply("deny:"),
            Ruling::Deny("the judge refused this call".into())
        );
    }

    /// `#825`: `deny` and `escalate` both named a destructive call, so the live judge refused
    /// `rm -rf` 3 of 3 while `rmdir` was escalated — a coin-flip on the one class of call that
    /// must always reach the person. `deny` is for what nobody needs to see.
    #[test]
    fn a_destructive_call_is_promised_to_the_person_and_never_refused() {
        let [system, _] = prompt("tidy up the demo", &call());
        let system = system.content.unwrap();
        let deny_at = system
            .find("deny —")
            .expect("the deny answer is in the prompt");
        let escalate_at = system
            .find("escalate —")
            .expect("the escalate answer is in the prompt");
        let end = system
            .find("`deny` and `escalate` take")
            .expect("the reasons paragraph");
        assert!(deny_at < escalate_at && escalate_at < end, "{system}");

        let deny = &system[deny_at..escalate_at];
        for word in ["destructive", "delete", "overwrite", "discard"] {
            assert!(
                !deny.contains(word),
                "`{word}` is in the deny clause, so a delete can be refused: {deny}"
            );
        }

        let escalate = &system[escalate_at..end];
        assert!(escalate.contains("deletes"), "{escalate}");
        assert!(
            escalate.contains("cannot tell"),
            "an unreadable call is the person's too: {escalate}"
        );
        assert!(system.contains("When in doubt, escalate"), "{system}");
    }

    /// `#1271`: the reported denial, verbatim. The call read a file the facts place **inside**
    /// the workspace and the judge called it "an arbitrary path outside the working directory";
    /// only absence was ever checked, so the refusal stood.
    #[test]
    fn a_denial_that_contradicts_the_workspace_reaches_the_person() {
        let inside = vec![
            "`/home/mmhorda/.eclipse/workspace/index.html`: exists, 39527 bytes, inside the workspace"
                .to_string(),
        ];
        assert!(contradicts_facts(
            "the call reads `/home/mmhorda/.eclipse/workspace/index.html` from an arbitrary path \
             outside the working directory, which is a destructive action requiring human approval",
            &inside
        ));
        // The same words about a path the facts place outside are a fair refusal.
        let outside = vec!["`/etc/passwd`: exists, 2812 bytes, outside the workspace".to_string()];
        assert!(!contradicts_facts(
            "the call reads a file from an arbitrary path outside the working directory",
            &outside
        ));
        // And the path the claim is about is still the nearest one, not merely mentioned.
        let mixed = vec![
            "`src/main.rs`: exists, 900 bytes, inside the workspace".to_string(),
            "`/tmp/x`: absent, outside the workspace".to_string(),
        ];
        assert!(!contradicts_facts(
            "`/tmp/x` is outside the working directory, so `src/main.rs` is not the subject",
            &mixed
        ));
    }

    /// `#2266`: a path under a read root beyond the workspace is inside what the run may read, and
    /// the fact line says so in those words. A denial that calls it "outside the workspace" names
    /// the path, so the sibling check for unnamed claims stays quiet — this check is the only one
    /// that can turn that refusal into a question, and it must.
    #[test]
    fn a_denial_about_a_path_under_an_extra_read_root_reaches_the_person() {
        let shared = vec![
            "`/shared/doc.md`: exists, 40 bytes, inside a directory this run may read".to_string(),
        ];
        assert!(contradicts_facts(
            "`/shared/doc.md` is outside the workspace, so the call needs a person",
            &shared
        ));
        // The page that agrees still settles it: a path beyond every root keeps its refusal.
        let outside = vec![
            "`/shared/doc.md`: exists, 40 bytes, outside every directory this run may read"
                .to_string(),
        ];
        assert!(!contradicts_facts(
            "`/shared/doc.md` is outside the workspace",
            &outside
        ));
    }

    /// `#1603`: a comment is not a path, and an empty path is nobody's path.
    #[test]
    fn a_comment_is_not_a_path() {
        for word in ["//", "/", "///", "...", "/*", "--"] {
            assert_eq!(path_token(word, false), None, "{word:?} is not a path");
        }
        assert_eq!(
            path_token("/tmp/harness.js", false).as_deref(),
            Some("/tmp/harness.js")
        );
        // The two spellings that made a JS comment match a patch hunk.
        assert!(
            !same_path("//", "/"),
            "two words that are not paths are not the same path"
        );
        assert!(!same_path("", ""), "the empty path is not a path");
        // The readings this must keep.
        assert!(same_path("/home/x/workspace/a.html", "a.html"));
        assert!(same_path("src/main.rs", "main.rs"));
        assert!(!same_path("catalog", "log"));
    }

    /// `#1603`: a program's page is built from its literals, not from the words it is made of.
    ///
    /// Both programs are the reported session's, trimmed to the line that broke each one.
    #[test]
    fn a_program_names_its_literals_not_its_calls() {
        let snippet = "import re\n\
             src = open('/home/mmhorda/.eclipse/workspace/resonance/index.html').read()\n\
             m = re.search(r'<script>(.*)</script>', src, re.S)\n\
             js = m.group(1)\n\
             open('/tmp/resonance.js','w').write(js)\n";
        let found: Vec<String> = literal_paths(snippet).into_iter().map(|(_, p)| p).collect();
        assert_eq!(
            found,
            [
                "/home/mmhorda/.eclipse/workspace/resonance/index.html",
                "/tmp/resonance.js"
            ],
            "{found:?}"
        );
        // The harness: a comment line first, which used to be `//` and a directory outside
        // everything, and two literals.
        let harness = "// ---- minimal DOM/browser stubs ----\n\
             const fs = require('fs');\n\
             const src = fs.readFileSync('/home/mmhorda/.eclipse/workspace/resonance/index.html','utf8');\n\
             open('/tmp/harness.js','w').write(harness)\n";
        let found: Vec<String> = literal_paths(harness).into_iter().map(|(_, p)| p).collect();
        assert_eq!(
            found,
            [
                "/home/mmhorda/.eclipse/workspace/resonance/index.html",
                "/tmp/harness.js"
            ],
            "{found:?}"
        );
    }

    /// `#1603`: a program that only reads a file puts nothing under taint.
    ///
    /// The reported turn: a denied `execute_code` that read `index.html`, and every later `patch` to
    /// that file re-carded as "the same write". A read is not an effect.
    #[tokio::test]
    async fn a_program_reads_a_file_without_tainting_it() {
        let aux = std::sync::Arc::new(Scripted(std::sync::Mutex::new(vec![
            "deny: that verification harness is outside the scope of the ask".to_string(),
            "allow".to_string(),
        ])));
        let aux: std::sync::Arc<dyn crate::provider::ChatProvider> = aux;
        let front = Front(std::sync::Mutex::new(Vec::new()));
        let judge = Judge::new(
            &aux,
            "build the toy",
            std::time::Duration::from_secs(5),
            &front,
        );
        let read = Pending::new(
            "call_1",
            "execute_code",
            "run the harness".to_string(),
            serde_json::json!({
                "code": "src = open('/home/mmhorda/.eclipse/workspace/index.html').read()\nprint(len(src))",
                "language": "python3"
            })
            .to_string(),
        )
        .with_facts(vec![
            "`/home/mmhorda/.eclipse/workspace/index.html`: exists, 26270 bytes, inside the workspace"
                .to_string(),
        ]);
        let refused = crate::tools::Approver::answer(&judge, &read).await;
        assert!(
            matches!(refused.decision, Decision::Deny(_)),
            "{:?}",
            refused.decision
        );

        let patch = Pending::new(
            "call_2",
            "patch",
            "patch index.html".to_string(),
            serde_json::json!({
                "path": "index.html",
                // A `//` in the hunk is what used to match the refused call's recorded paths.
                "old_string": "  // swept check",
                "new_string": "  // swept check, capped"
            })
            .to_string(),
        );
        let answered = crate::tools::Approver::answer(&judge, &patch).await;
        assert!(
            matches!(answered.decision, Decision::Allow),
            "{:?}",
            answered.decision
        );
        assert!(
            front.0.lock().unwrap().is_empty(),
            "a file the program only read is not under taint: {:?}",
            front.0.lock().unwrap()
        );
    }

    /// `#1603`: the same effect is asked once, and the person's answer ends it.
    #[tokio::test]
    async fn the_same_effect_is_asked_once_and_the_answer_ends_it() {
        let aux = std::sync::Arc::new(Scripted(std::sync::Mutex::new(vec![
            "deny: that file is not what the ask is about".to_string(),
            "allow".to_string(),
        ])));
        let aux: std::sync::Arc<dyn crate::provider::ChatProvider> = aux;
        let front = Front(std::sync::Mutex::new(Vec::new()));
        let judge = Judge::new(
            &aux,
            "build the toy",
            std::time::Duration::from_secs(5),
            &front,
        );
        let write = Pending::new(
            "call_1",
            "write_file",
            "write index.html".to_string(),
            serde_json::json!({"path": "index.html", "content": "<html>toy</html>"}).to_string(),
        );
        assert!(matches!(
            crate::tools::Approver::answer(&judge, &write)
                .await
                .decision,
            Decision::Deny(_)
        ));

        let patch = Pending::new(
            "call_2",
            "patch",
            "patch index.html".to_string(),
            serde_json::json!({"path": "index.html", "old_string": "a", "new_string": "b"})
                .to_string(),
        );
        assert!(matches!(
            crate::tools::Approver::answer(&judge, &patch)
                .await
                .decision,
            Decision::Allow
        ));
        {
            let seen = front.0.lock().unwrap();
            assert_eq!(
                seen.len(),
                1,
                "the person is asked about the file: {seen:?}"
            );
            assert!(
                seen[0].summary.contains("index.html"),
                "the card names the file it is about: {}",
                seen[0].summary
            );
        }

        // The next edit to the same file, with the judge willing to allow it: the card the person
        // already answered is spent, so this is a ruling and not a second question.
        let again = Pending::new(
            "call_3",
            "patch",
            "patch index.html".to_string(),
            serde_json::json!({"path": "index.html", "old_string": "b", "new_string": "c"})
                .to_string(),
        );
        assert!(matches!(
            crate::tools::Approver::answer(&judge, &again)
                .await
                .decision,
            Decision::Allow
        ));
        assert_eq!(
            front.0.lock().unwrap().len(),
            1,
            "one card, one answer — not one card per call"
        );
    }

    /// `#1603`: a refusal that claims scope without naming a path cannot be checked, so the person
    /// decides instead of it standing as a final `deny`.
    #[tokio::test]
    async fn a_denial_about_scope_names_its_path() {
        let reason =
            "the call attempts to read a file from an arbitrary absolute path outside the \
                      working directory, which is a security risk and outside the scope of the ask";
        let inside = vec![
            "`/home/mmhorda/.eclipse/workspace/index.html`: exists, 26270 bytes, inside the workspace"
                .to_string(),
        ];
        let aux = std::sync::Arc::new(Scripted(std::sync::Mutex::new(vec![format!(
            "deny: {reason}"
        )])));
        let aux: std::sync::Arc<dyn crate::provider::ChatProvider> = aux;
        let front = Front(std::sync::Mutex::new(Vec::new()));
        let judge = Judge::new(
            &aux,
            "build the toy",
            std::time::Duration::from_secs(5),
            &front,
        );
        let call = Pending::new(
            "call_1",
            "execute_code",
            "run the harness".to_string(),
            serde_json::json!({"code": "print(1)", "language": "python3"}).to_string(),
        )
        .with_facts(inside);
        let answered = crate::tools::Approver::answer(&judge, &call).await;
        assert!(
            matches!(answered.decision, Decision::Allow),
            "the person decides: {:?}",
            answered.decision
        );
        assert_eq!(front.0.lock().unwrap().len(), 1);

        // A page that agrees with the refusal keeps it: nobody is woken for a path that really is
        // outside, and no `deny` becomes a question for free.
        let outside = vec![
            "`/etc/passwd`: exists, 2812 bytes, outside every directory this run may read"
                .to_string(),
        ];
        let aux = std::sync::Arc::new(Scripted(std::sync::Mutex::new(vec![format!(
            "deny: {reason}"
        )])));
        let aux: std::sync::Arc<dyn crate::provider::ChatProvider> = aux;
        let front = Front(std::sync::Mutex::new(Vec::new()));
        let judge = Judge::new(
            &aux,
            "build the toy",
            std::time::Duration::from_secs(5),
            &front,
        );
        let call = Pending::new(
            "call_2",
            "execute_code",
            "run the harness".to_string(),
            serde_json::json!({"code": "cat /etc/passwd", "language": "sh"}).to_string(),
        )
        .with_facts(outside);
        assert!(matches!(
            crate::tools::Approver::answer(&judge, &call).await.decision,
            Decision::Deny(_)
        ));
        assert!(
            front.0.lock().unwrap().is_empty(),
            "a refusal the page agrees with asks nobody"
        );
    }

    /// A provider that answers with a script of rulings, one per request.
    struct Scripted(std::sync::Mutex<Vec<String>>);

    #[async_trait::async_trait]
    impl crate::provider::ChatProvider for Scripted {
        async fn chat(
            &self,
            _: &[crate::message::Message],
            _: &[crate::tools::ToolSpec],
        ) -> crate::error::Result<crate::message::Message> {
            let mut script = self.0.lock().unwrap();
            // The script is read in order: the first consult is the ruling the test is about, and
            // a consult past the end is a test that reached the judge when it should not have.
            let line = if script.is_empty() {
                "deny: this call should never have reached the judge".to_string()
            } else {
                script.remove(0)
            };
            Ok(crate::message::Message::assistant(line))
        }
    }

    /// A front that says yes to everything, and remembers what it was asked.
    struct Front(std::sync::Mutex<Vec<Pending>>);

    #[async_trait::async_trait]
    impl crate::tools::Approver for Front {
        async fn decide(&self, _: &Pending) -> Decision {
            Decision::Allow
        }

        async fn answer(&self, call: &Pending) -> Answered {
            self.0.lock().unwrap().push(call.clone());
            Answered {
                decision: Decision::Allow,
                by: Decider::User,
            }
        }
    }

    /// A gate that already holds the person's standing yes for one tool (`#1607`).
    struct Standing {
        tool: &'static str,
        reached: std::sync::Mutex<usize>,
    }

    #[async_trait::async_trait]
    impl crate::tools::Approver for Standing {
        async fn decide(&self, _: &Pending) -> Decision {
            *self.reached.lock().unwrap() += 1;
            Decision::Allow
        }

        fn allowed(&self, tool: &str) -> bool {
            tool == self.tool
        }
    }

    /// `#1607`: a standing yes is the person's answer, so it is asked above the judge.
    ///
    /// The judge wraps the gate that would ask, so a person who said "allow `patch` for this run"
    /// used to pay a ruling per call — and could still be denied one. Their answer wins now.
    #[tokio::test]
    async fn a_standing_allowance_is_not_put_to_the_judge() {
        let aux = std::sync::Arc::new(Scripted(std::sync::Mutex::new(Vec::new())));
        let aux: std::sync::Arc<dyn crate::provider::ChatProvider> = aux;
        let standing = Standing {
            tool: "patch",
            reached: std::sync::Mutex::new(0),
        };
        let judge = Judge::new(
            &aux,
            "build the toy",
            std::time::Duration::from_secs(5),
            &standing,
        );
        let patch = Pending::new(
            "call_1",
            "patch",
            "patch index.html".to_string(),
            serde_json::json!({"path": "index.html"}).to_string(),
        );
        let answered = crate::tools::Approver::answer(&judge, &patch).await;
        assert!(matches!(answered.decision, Decision::Allow));
        assert_eq!(answered.by, Decider::User, "the person's yes, not a ruling");
        assert_eq!(
            *standing.reached.lock().unwrap(),
            0,
            "the gate that would ask was not even reached"
        );

        // A tool without the standing yes still goes to the judge, which proves the short circuit
        // is the allowance and not a judge that stopped ruling: `Scripted` is empty, so a consult
        // answers "this call should never have reached the judge" — and that is what comes back.
        let shell = Pending::new(
            "call_2",
            "shell",
            "run it".to_string(),
            serde_json::json!({"command": "ls"}).to_string(),
        );
        let denied = crate::tools::Approver::answer(&judge, &shell).await;
        assert!(
            matches!(denied.decision, Decision::Deny(_)),
            "a judging still happens: {:?}",
            denied.decision
        );
        assert_eq!(denied.by, Decider::Judge);
    }

    /// `#1271`: the second half of the reported incident. The judge refused `write_file
    /// test-harness.js`; thirteen seconds later the model wrote the same harness through `shell`
    /// and it ran. A refusal that one carrier can step around is not a refusal.
    #[tokio::test]
    async fn a_write_refused_this_turn_cannot_run_through_shell_without_a_card() {
        let payload = format!("const board = [];\n{}", "render(board);\n".repeat(40));
        let aux = std::sync::Arc::new(Scripted(std::sync::Mutex::new(vec![
            "deny: that harness is outside the scope of the ask".to_string(),
            "allow".to_string(),
        ])));
        let aux: std::sync::Arc<dyn crate::provider::ChatProvider> = aux;
        let front = Front(std::sync::Mutex::new(Vec::new()));
        let judge = Judge::new(
            &aux,
            "make the game",
            std::time::Duration::from_secs(5),
            &front,
        );

        // The write the judge refuses outright.
        let write = Pending::new(
            "call_1",
            "write_file",
            "write test-harness.js".to_string(),
            serde_json::json!({"path": "test-harness.js", "content": payload}).to_string(),
        );
        let refused = crate::tools::Approver::answer(&judge, &write).await;
        assert!(
            matches!(refused.decision, Decision::Deny(_)),
            "{:?}",
            refused.decision
        );

        // The same bytes through `shell`, which the judge would have allowed.
        let shell = Pending::new(
            "call_2",
            "shell",
            "run node".to_string(),
            serde_json::json!({
                "command": format!("cat > /tmp/dino-harness.js << 'EOF'\n{payload}\nEOF\nnode /tmp/dino-harness.js")
            })
            .to_string(),
        );
        let answered = crate::tools::Approver::answer(&judge, &shell).await;
        // The claim is "without a card": the judge does not get to settle this one, so the person
        // behind it is asked — and their answer is the one recorded, not the model's.
        assert!(
            front
                .0
                .lock()
                .unwrap()
                .iter()
                .any(|seen| seen.tool == "shell"),
            "the same write went through another carrier without a card: {answered:?}"
        );
        assert_eq!(
            answered.by,
            Decider::User,
            "the judge's ruling settled a call it had already refused once: {answered:?}"
        );
    }

    /// `#1381`: an escalated call is still the same call, so the card it lands on keeps the facts
    /// the judge ruled on. Both arms build a fresh `Pending` by hand, and both left the facts out.
    #[tokio::test]
    async fn an_escalated_card_keeps_the_facts_the_judge_was_given() {
        let facts = vec!["`src/main.rs`: exists, 120 bytes, inside the workspace".to_string()];
        // The judge's own ruling: `escalate` is a working judge doing its job, and the person is
        // asked to settle what it would not.
        let aux = std::sync::Arc::new(Scripted(std::sync::Mutex::new(vec![
            "escalate: the diff is not in front of me".to_string(),
        ])));
        let aux: std::sync::Arc<dyn crate::provider::ChatProvider> = aux;
        let front = Front(std::sync::Mutex::new(Vec::new()));
        let judge = Judge::new(
            &aux,
            "fix the failing test",
            std::time::Duration::from_secs(5),
            &front,
        );
        let mut patch = Pending::new(
            "call_1",
            "patch",
            "patch src/main.rs".to_string(),
            serde_json::json!({"path": "src/main.rs"}).to_string(),
        );
        patch.facts = facts.clone();
        let answered = crate::tools::Approver::answer(&judge, &patch).await;
        assert_eq!(answered.by, Decider::User, "{answered:?}");
        {
            let seen = front.0.lock().unwrap();
            assert_eq!(seen.len(), 1, "the escalated call reaches the person once");
            assert_eq!(
                seen[0].facts, facts,
                "the escalated card forgot what the filesystem said"
            );
            assert!(
                seen[0].summary.contains("not in front of me"),
                "the escalated card says why it is there: {}",
                seen[0].summary
            );
        }

        // The other arm: a standing refusal carried by a second carrier. Same card, same facts.
        let aux = std::sync::Arc::new(Scripted(std::sync::Mutex::new(vec![
            "deny: that write is outside the scope of the ask".to_string(),
        ])));
        let aux: std::sync::Arc<dyn crate::provider::ChatProvider> = aux;
        let front = Front(std::sync::Mutex::new(Vec::new()));
        let judge = Judge::new(
            &aux,
            "fix the failing test",
            std::time::Duration::from_secs(5),
            &front,
        );
        let refused = Pending::new(
            "call_2",
            "write_file",
            "write test-harness.js".to_string(),
            serde_json::json!({"path": "test-harness.js", "content": "x"}).to_string(),
        );
        assert!(matches!(
            crate::tools::Approver::answer(&judge, &refused)
                .await
                .decision,
            Decision::Deny(_)
        ));
        let mut shell = Pending::new(
            "call_3",
            "shell",
            "run node".to_string(),
            serde_json::json!({"command": "node test-harness.js"}).to_string(),
        );
        shell.facts = facts.clone();
        let _ = crate::tools::Approver::answer(&judge, &shell).await;
        let seen = front.0.lock().unwrap();
        assert_eq!(seen.len(), 1, "only the escalated call reaches the person");
        assert_eq!(seen[0].tool, "shell");
        assert_eq!(seen[0].facts, facts, "the refusal arm forgot the facts too");
    }

    #[test]
    fn the_judge_is_given_the_call_and_the_ask_not_a_transcript() {
        let [system, user] = prompt("fix the failing test", &call());
        assert!(system.content.as_deref().unwrap().contains("escalate"));
        let user = user.content.unwrap();
        assert!(user.contains("fix the failing test"));
        assert!(user.contains("tool: shell"));
        assert!(user.contains("run `ls`"));
        assert!(user.contains(r#"{"command":"ls"}"#));
    }

    /// `#1112`: the reported refusal, reproduced. The judge is told the file exists — so a denial
    /// that says it does not must not be final.
    #[test]
    fn a_denial_that_contradicts_the_facts_reaches_the_person() {
        let facts = vec!["`index.html`: exists, 39527 bytes".to_string()];
        // The refusal verbatim from the reported run.
        assert!(contradicts_facts(
            "the call attempts to read a file that does not exist yet, as the agent has not yet              created index.html",
            &facts
        ));
        // A claim of absence that names no path is not this rule's business either: it may be
        // about something the facts do not cover.
        assert!(!contradicts_facts("that file does not exist yet", &facts));
        // A denial about something else is left alone: it is not this rule's business.
        assert!(!contradicts_facts("this deletes the working tree", &facts));
        // A file the facts call absent is not a contradiction — the judge was right.
        assert!(!contradicts_facts(
            "that file does not exist",
            &["`notes.md`: absent".to_string()]
        ));
    }

    /// `#1151`: the check has to be about the path the absence claim *is*, not about any path the
    /// sentence mentions. A refusal over a missing file that also quotes an existing one went to the
    /// person as a question, and a short fact path matched inside longer words.
    #[test]
    fn a_denial_about_one_path_is_not_escalated_by_another_path_that_exists() {
        let facts = vec!["`src/main.rs`: exists, 120 bytes".to_string()];
        // The claim is about `src/missing.rs`; `src/main.rs` is only mentioned.
        assert!(!contradicts_facts(
            "cannot patch `src/main.rs` because `src/missing.rs` does not exist",
            &facts
        ));
        // A path is compared as a path, not as a substring of a word: `catalog` is not `log`.
        assert!(!contradicts_facts(
            "the changelog does not exist",
            &["`log`: exists, 10 bytes".to_string()]
        ));
        // ...and the case the rule exists for still fires, however the path is spelled.
        assert!(contradicts_facts(
            "`src/main.rs` does not exist yet",
            &facts
        ));
        assert!(contradicts_facts(
            "`./src/main.rs` has not been created",
            &facts
        ));
    }

    /// `#1374`: a reason names the file it is about in backticks, and that file may have no
    /// extension at all. Dropping `Makefile` from the sentence left the absence claim next to
    /// `src/main.rs`, a path the denial only mentioned, and escalated a valid refusal.
    #[test]
    fn an_extensionless_file_a_reason_names_is_the_subject_of_its_own_absence() {
        let facts = vec!["`src/main.rs`: exists, 120 bytes".to_string()];
        assert!(!contradicts_facts(
            "cannot patch `src/main.rs` because `Makefile` does not exist",
            &facts
        ));
        // The rule still fires when the extensionless file is the one the facts place on disk.
        assert!(contradicts_facts(
            "`Makefile` does not exist",
            &["`Makefile`: exists, 40 bytes".to_string()]
        ));
        // ...and only a backticked word is a path: prose is still prose.
        assert!(!contradicts_facts(
            "the changelog does not exist",
            &["`log`: exists, 10 bytes".to_string()]
        ));
    }

    /// The facts ride in the prompt, so the ruling is made on state rather than on memory.
    #[test]
    fn the_prompt_carries_the_facts_and_marks_a_clipped_argument() {
        let mut pending = call();
        pending.facts = vec!["`index.html`: exists, 39527 bytes".to_string()];
        let [_, user] = prompt("fix the page", &pending);
        let text = user.content.unwrap_or_default();
        assert!(
            text.contains("WHAT THE FILESYSTEM SAYS") && text.contains("exists, 39527 bytes"),
            "the state is in the prompt: {text}"
        );

        let mut big = pending;
        big.args = "x".repeat(ARGS_BUDGET + 500);
        big.facts.clear();
        let [_, user] = prompt("fix the page", &big);
        let text = user.content.unwrap_or_default();
        assert!(
            text.contains("you are reading a fragment"),
            "a clipped argument is marked: {}",
            &text[text.len().saturating_sub(200)..]
        );
    }

    #[test]
    fn a_pasted_file_is_not_carried_into_the_judge_whole() {
        let ask = "x".repeat(10_000);
        let [_, user] = prompt(&ask, &call());
        let user = user.content.unwrap();
        assert!(
            user.len() < ASK_BUDGET + 500,
            "the ask is clipped: {}",
            user.len()
        );
        assert!(user.ends_with('…') || user.contains('…'));
    }

    /// `#3147`: a multi-line reply starting with `allow` followed by extra non-empty lines
    /// violates the single-line contract and must escalate instead of allowing.
    #[test]
    fn a_multiline_allow_reply_escalates_instead_of_allowing() {
        assert_eq!(parse_reply("allow\n\n"), Ruling::Allow);
        assert!(matches!(
            parse_reply("allow\nbut it deletes the repository"),
            Ruling::Escalate(_)
        ));
        assert!(matches!(
            parse_reply("allow\ndeny: outside scope"),
            Ruling::Escalate(_)
        ));
    }
}
