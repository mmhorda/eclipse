//! Finding secrets in a string and replacing them with a marker that says what was there.
//!
//! This is the matching half of the `redact-secrets` hook ([`crate::hooks`]); it is a pure
//! function over text, so it can be tested without a loop, a config or a store.
//!
//! # Hand-written, high precision first
//!
//! There is no regex engine here, on purpose: every dependency is a thing to audit, and the
//! shapes below are all "a literal prefix, then a run of characters from a small set". Each
//! one is cheap to scan for and cheap to reason about. The trade is made explicit:
//!
//! - A pattern with a *distinctive prefix* (`sk-`, `ghp_`, `AKIA`, a PEM header) fires on the
//!   prefix and a minimum length. A near-miss — one character short, a word that merely
//!   contains the prefix — is left alone, because a false positive mangles a file the user
//!   asked to read.
//! - The *assignment* pattern (`password = …`) has no distinctive prefix, so it is the one
//!   that can over-match: `token = refresh_access_token_now` looks like a secret to a scanner
//!   that has no idea what a variable is. It is kept because `API_TOKEN=…` in an `.env` is the
//!   commonest way a real secret reaches a prompt; `allow` is the escape hatch.
//!
//! # Properties that are tested
//!
//! - **Idempotent.** Redacting redacted text changes nothing. A marker never contains a run
//!   the scanner would take for a secret, and the text before and after a marker is judged the
//!   same way both times.
//! - **A marker is not a secret.** Text that is already `[redacted:…]` is skipped whole.
//! - **Ordinary text is byte-identical**: prose, logs, code that merely mentions a password.
//! - **Matches never overlap**, and the earliest pattern in the text wins: in
//!   `API_KEY=sk-…` the label is `api_key`, not a second marker nested in the first.
//!
//! Only the secret is replaced where a pattern has context worth keeping: `Bearer` stays,
//! the user in `https://user:pass@host` stays, the name in `password=…` stays. The reader
//! — the model — can still see what kind of thing was there.
use std::collections::BTreeMap;

/// What a redaction pass did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redacted {
    pub text: String,
    /// How many secrets were replaced. 0 means `text` is the input, byte for byte.
    pub count: usize,
}

/// Replace every secret in `input`. A match that lies entirely inside one of the `allow`
/// strings (compared literally) is left as it is.
///
/// The text is scanned again after a replacement until a scan finds nothing, because a
/// replacement can change what a *neighbouring* pattern sees: a private key block that sat
/// inside the password of a URL, say, took the spaces that kept that URL from being one.
/// That is what makes the result idempotent by construction rather than by luck; it is
/// bounded, and every extra scan is a cheap read over text that is already a marker or plain.
pub fn redact(input: &str, allow: &[String]) -> Redacted {
    let mut current = scan(input, allow);
    for _ in 0..MAX_RESCANS {
        if current.count == 0 {
            break;
        }
        let again = scan(&current.text, allow);
        if again.count == 0 {
            break;
        }
        current = Redacted {
            text: again.text,
            count: current.count + again.count,
        };
    }
    current
}

const MAX_RESCANS: usize = 8;

/// One left-to-right pass.
fn scan(input: &str, allow: &[String]) -> Redacted {
    let b = input.as_bytes();
    let allowed = allowed_spans(input, allow);
    // Keyed by start. Matches found first win an overlap, so the map never holds two that
    // touch, and iterating it yields them left to right.
    let mut hits: BTreeMap<usize, Hit> = BTreeMap::new();

    let mut i = 0;
    while i < b.len() {
        if let Some(end) = marker_end(b, i) {
            i = end;
            continue;
        }
        // Inside a span that is already taken, any match would overlap it and be refused;
        // skipping it also keeps a long `token=token=token=…` from being measured from every
        // `token`.
        if let Some(taken) = hits.range(..=i).next_back().map(|(_, h)| h.end) {
            if taken > i {
                i = taken;
                continue;
            }
        }
        // Text that follows a replaced span will follow a `]`, which is not a word byte, so it
        // starts on an edge even when the secret before it ended on one.
        let after_hit = hits
            .range(..=i)
            .next_back()
            .is_some_and(|(_, h)| h.end == i && h.replacement.is_some());
        let Some(mut hit) = try_at(b, i, after_hit) else {
            i += 1;
            continue;
        };
        let ahead = hit.start > i;
        if allowed.iter().any(|&(a, z)| a <= hit.start && hit.end <= z) {
            // Reserved rather than dropped, so a smaller pattern cannot redact a piece of a
            // string the user said to leave alone.
            hit.replacement = None;
        }
        if !overlaps(&hits, hit.start, hit.end) {
            let end = hit.end;
            hits.insert(hit.start, hit);
            if !ahead {
                i = end;
                continue;
            }
        }
        // A match that starts further on (the value of `name = value`, the password of a
        // URL) leaves the text before it still to be scanned: the user of that URL could be
        // a key of its own.
        i += 1;
    }

    let mut text = String::with_capacity(input.len());
    let mut done = 0;
    let mut count = 0;
    for hit in hits.values() {
        let Some(replacement) = &hit.replacement else {
            continue;
        };
        text.push_str(slice(input, done, hit.start));
        text.push_str(replacement);
        done = hit.end;
        count += 1;
    }
    text.push_str(slice(input, done, input.len()));
    Redacted { text, count }
}

struct Hit {
    start: usize,
    end: usize,
    /// `None` for a match the allow-list protects: it still reserves its span.
    replacement: Option<String>,
}

fn hit(start: usize, end: usize, label: &str) -> Hit {
    Hit {
        start,
        end,
        replacement: Some(format!("[redacted:{label}]")),
    }
}

fn overlaps(hits: &BTreeMap<usize, Hit>, start: usize, end: usize) -> bool {
    hits.range(..end)
        .next_back()
        .is_some_and(|(_, h)| h.end > start)
}

/// Slicing that cannot panic. Every offset passed here sits next to an ASCII byte, so the
/// fallback is not expected to run; an empty string is the safe answer if it ever does.
fn slice(s: &str, from: usize, to: usize) -> &str {
    s.get(from..to).unwrap_or_default()
}

fn allowed_spans(input: &str, allow: &[String]) -> Vec<(usize, usize)> {
    allow
        .iter()
        .filter(|a| !a.is_empty())
        .flat_map(|a| {
            input
                .match_indices(a.as_str())
                .map(|(at, m)| (at, at + m.len()))
        })
        .collect()
}

const MARKER: &[u8] = b"[redacted:";

/// If a marker starts at `i`, where it ends. A marker is ours (or looks it), never a secret.
fn marker_end(b: &[u8], i: usize) -> Option<usize> {
    if !b[i..].starts_with(MARKER) {
        return None;
    }
    let tail = &b[i + MARKER.len()..];
    let close = tail.iter().take(48).position(|&c| c == b']')?;
    Some(i + MARKER.len() + close + 1)
}

fn try_at(b: &[u8], i: usize, after_hit: bool) -> Option<Hit> {
    if b[i] == b'-' {
        return private_key(b, i);
    }
    // Most patterns start on a word edge, so `task-…` and `desk_…` do not begin `sk-`. A `%XX`
    // escape is not part of a word even though its last byte is a hex digit (`#1786`) — unless the
    // byte it spells is one itself (`#2265`): `%2D` is a `-`, so `task%2Dsk-` is the same glued
    // word as `task-sk-`.
    let word_edge = after_hit
        || i == 0
        || !is_word(b[i - 1])
        || escape_ending_at(b, i).is_some_and(|(_, byte)| !is_word(byte))
        // `#2397`: an escaped `\n`/`\r`/`\t` ends in a letter, so `log\nsk-…` read as one word.
        || json_escape_ending_at(b, i);
    let found = if word_edge {
        prefixed_token(b, i)
            .or_else(|| url_password(b, i))
            .or_else(|| bearer(b, i))
            .or_else(|| jwt(b, i))
    } else {
        None
    };
    // A name may follow a hyphen (`--token=…`, `x-api-key:`), which a word edge would refuse.
    found.or_else(|| {
        // `#1940`: a name right after a `%XX` escape (`%20token=…`, `%26api_key=…`) has a hex
        // digit in front of it, so the ident test refused it — the escape is a delimiter, the
        // same reading `word_edge` above gives it (`#1786`).
        let name_edge = after_hit
            || i == 0
            || !is_ident(b[i - 1])
            || escape_ending_at(b, i).is_some_and(|(_, byte)| !is_ident(byte))
            // `#2397`: `env\ntoken=…` was one identifier, so the name behind the escape was refused.
            || json_escape_ending_at(b, i);
        name_edge.then(|| assignment(b, i)).flatten()
    })
}

fn is_word(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'-'
}

fn is_ident(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

fn is_b64url(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'-'
}

/// The byte a `%XX` escape ending exactly at `k` spells, and where that escape starts.
///
/// `#1786`: a header that survived a URL encode spells its space `%20`, so the byte in front of the
/// scheme word is the `0` of an escape. Read as a letter or digit it hides the scheme from every
/// matcher behind `word_edge` — and the header gate, walking back, stops on it instead of crossing
/// it. An escape is a delimiter, not part of a word.
fn escape_ending_at(b: &[u8], k: usize) -> Option<(usize, u8)> {
    if k < 3 || b[k - 3] != b'%' {
        return None;
    }
    let hex = |c: u8| (c as char).to_digit(16).map(|digit| digit as u8);
    Some((k - 3, hex(b[k - 2])? * 16 + hex(b[k - 1])?))
}

/// Whether the bytes at `k` are a JSON body's escaped fold: `\r`, `\n` or `\t` standing for the
/// CR/LF/TAB a client folded a header with (`#2336`, `#2466`).
///
/// The raw bytes are in [`between_forward`]'s `PLAIN` set, but a header copied out of a JSON
/// string spells them with a backslash, and the walk stepped over the backslash and stopped on
/// the `r`/`n`/`t` — so an escaped fold ended a token at its first byte and hid the credential.
fn fold_escape(b: &[u8], k: usize) -> bool {
    b.get(k) == Some(&b'\\') && matches!(b.get(k + 1), Some(b'n' | b'r' | b't'))
}

/// Whether a JSON escape ending exactly at `k` is a break: `\n`, `\r` or `\t` (`#2397`).
///
/// The raw bytes a break comes as are in the word-edge tests' world already — a `\n` is not a word
/// byte — but a body copied out of a JSON string spells it with a backslash, and the `n`/`r`/`t`
/// of that escape is a letter to `is_word`/`is_ident`. So `log\nsk-…` looked like one long word and
/// the secret behind it was never matched, and `…\nAuthorization: Bearer …` lost its header and
/// dropped onto the headerless floor. [`fold_escape`] reads the same two bytes for the walks
/// between a header's parts; this is the word-edge reading of them.
fn json_escape_ending_at(b: &[u8], k: usize) -> bool {
    k >= 2 && b[k - 2] == b'\\' && matches!(b[k - 1], b'n' | b'r' | b't')
}

/// The gap between a scheme word and the token behind it, walked forwards (`#1941`).
///
/// The mirror of [`between_back`]: whitespace, one quote or backslash, the `\r\n` a client folds
/// a header with, and the `%20`, `%09`, `%0d`, `%0a` a URL encode leaves where one of those bytes
/// was. `Bearer%09tok` and a header folded after the scheme are the same header as `Bearer tok`.
fn between_forward(b: &[u8], mut k: usize) -> usize {
    const PLAIN: &[u8] = b" \t\"'\\\r\n";
    loop {
        // `#3152`: `%22` and `%27` are the quotes a URL encode leaves, and a quote ends a value
        // (`closes_value`), so a quoted credential in a percent-encoded string stopped the walk at
        // the escape and leaked. The same escape the literal bytes take.
        let escaped = pct_byte(b, k)
            .is_some_and(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n' | b'"' | b'\''));
        if escaped {
            k += 3;
        } else if fold_escape(b, k) {
            k += 2;
        } else if k < b.len() && PLAIN.contains(&b[k]) {
            k += 1;
        } else {
            return k;
        }
    }
}

/// The gap between a scheme and its colon, or a colon and its name, walked backwards.
///
/// Whitespace, one quote and one escape on either side of the colon; the `\r\n` of a header a client
/// folded; and the `%20`, `%09`, `%0d`, `%0a` a URL encode leaves where one of those bytes was
/// (`#1786`). Nothing else is stepped over, which is what keeps `Bearer of this letter` a phrase
/// rather than a credential.
fn between_back(b: &[u8], mut k: usize) -> usize {
    const PLAIN: &[u8] = b" \t\"'\\\r\n";
    loop {
        let escaped = escape_ending_at(b, k)
            .is_some_and(|(_, byte)| matches!(byte, b' ' | b'\t' | b'\r' | b'\n' | b'"' | b'\''));
        if escaped {
            k -= 3;
        } else if k >= 2 && fold_escape(b, k - 2) {
            k -= 2;
        } else if k > 0 && PLAIN.contains(&b[k - 1]) {
            k -= 1;
        } else {
            return k;
        }
    }
}

/// End of the run of bytes at `from` that satisfy `pred`.
fn run(b: &[u8], from: usize, pred: impl Fn(u8) -> bool) -> usize {
    b[from.min(b.len())..]
        .iter()
        .position(|&c| !pred(c))
        .map_or(b.len(), |n| from + n)
}

/// [`run`], except that a `/` a JSON body escaped ends the run where the `/` it stands for would
/// (`#2263`). A URL's user and password are bounded by slashes; in a JSON string those slashes are
/// spelled `\/`, and a run that stepped over them carried the rest of the URL into the password.
fn run_url(b: &[u8], from: usize, pred: impl Fn(u8) -> bool) -> usize {
    let mut k = from;
    while k < b.len() {
        if b[k] == b'\\' && b.get(k + 1) == Some(&b'/') {
            return k;
        }
        if !pred(b[k]) {
            return k;
        }
        k += 1;
    }
    b.len()
}

/// The byte a `%XX` escape at `k` stands for, when there is one there.
fn pct_byte(b: &[u8], k: usize) -> Option<u8> {
    if b.get(k) != Some(&b'%') {
        return None;
    }
    let hex = |c: u8| (c as char).to_digit(16).map(|v| v as u8);
    Some(hex(*b.get(k + 1)?)? * 16 + hex(*b.get(k + 2)?)?)
}

/// A byte that ends a value rather than continuing it: whitespace, and the punctuation a value is
/// quoted or terminated with. One list, because a byte and the `%XX` that stands for it have to
/// agree — `?token=…&x=1` and `?token=…%26x=1` end the same way (`#1533`).
fn closes_value(c: u8) -> bool {
    c.is_ascii_whitespace()
        || matches!(
            c,
            b'"' | b'\''
                | b'`'
                | b','
                | b';'
                | b')'
                | b']'
                | b'}'
                | b'>'
                | b'&'
                | b'<'
                | b'\\'
                | b'#'
        )
}

/// Whether `b[i..]` starts with `prefix`, byte for byte.
fn at(b: &[u8], i: usize, prefix: &[u8]) -> bool {
    b.get(i..).is_some_and(|t| t.starts_with(prefix))
}

/// [`at`], ignoring case: a scheme word is spelled `Bearer`, `bearer` and `BEARER` in the same log.
fn at_ci(b: &[u8], i: usize, prefix: &[u8]) -> bool {
    b.get(i..i + prefix.len())
        .is_some_and(|t| t.eq_ignore_ascii_case(prefix))
}

fn prefixed_token(b: &[u8], i: usize) -> Option<Hit> {
    // `sk-…`: OpenAI, Anthropic (`sk-ant-`), project keys (`sk-proj-`).
    if at(b, i, b"sk-") {
        let end = run(b, i + 3, is_b64url);
        return (end - (i + 3) >= 20).then(|| hit(i, end, "api-key"));
    }
    // `ghp_ gho_ ghu_ ghs_ ghr_`: GitHub's own token kinds.
    if at(b, i, b"gh") && b.get(i + 2).is_some_and(|c| b"pousr".contains(c)) && at(b, i + 3, b"_") {
        let end = run(b, i + 4, |c| c.is_ascii_alphanumeric());
        return (end - (i + 4) >= 30).then(|| hit(i, end, "github-token"));
    }
    if at(b, i, b"github_pat_") {
        let end = run(b, i + 11, |c| c.is_ascii_alphanumeric() || c == b'_');
        return (end - (i + 11) >= 20).then(|| hit(i, end, "github-token"));
    }
    // An AWS access key id is exactly four letters and sixteen of [A-Z0-9]. A seventeenth
    // character means this is some other identifier that happens to begin `AKIA`.
    if at(b, i, b"AKIA") || at(b, i, b"ASIA") {
        let end = run(b, i + 4, |c| c.is_ascii_uppercase() || c.is_ascii_digit());
        let tail_clean = !b.get(end).is_some_and(|c| c.is_ascii_alphanumeric());
        return (end - (i + 4) == 16 && tail_clean).then(|| hit(i, end, "aws-key-id"));
    }
    if at(b, i, b"xox") && b.get(i + 3).is_some_and(|c| b"bparsa".contains(c)) && at(b, i + 4, b"-")
    {
        let end = run(b, i + 5, |c| c.is_ascii_alphanumeric() || c == b'-');
        return (end - (i + 5) >= 10).then(|| hit(i, end, "slack-token"));
    }
    // A Google API key is `AIza` and 35 more.
    if at(b, i, b"AIza") {
        let end = run(b, i + 4, is_b64url);
        return (end - (i + 4) >= 35).then(|| hit(i, end, "google-key"));
    }
    None
}

fn jwt(b: &[u8], i: usize) -> Option<Hit> {
    if !at(b, i, b"eyJ") {
        return None;
    }
    let first = run(b, i, is_b64url);
    if first - i < 6 || b.get(first) != Some(&b'.') {
        return None;
    }
    let second = run(b, first + 1, is_b64url);
    if second - (first + 1) < 4 || b.get(second) != Some(&b'.') {
        return None;
    }
    let third = run(b, second + 1, is_b64url);
    (third - (second + 1) >= 4).then(|| hit(i, third, "jwt"))
}

fn bearer(b: &[u8], i: usize) -> Option<Hit> {
    // `#1697`: `Basic` carries a credential in the same `Scheme <token>` shape, and it was not read
    // at all, so every `Authorization: Basic …` line went out in the clear.
    let (len, label) = if at_ci(b, i, b"bearer") {
        (6, "bearer-token")
    } else if at_ci(b, i, b"basic") {
        (5, "basic-credential")
    } else {
        return None;
    };
    let after = i + len;
    // `#1697`: a header line that survived a URL encode says `Bearer%20tok`. `#1941`: a client
    // that folded the header says `Bearer\r\n tok`, and an encoded one says `Bearer%09tok` — the
    // gap used to be one plain space, a tab or a single `%20`, so every folded or `%09`-encoded
    // spelling kept its token in the clear. [`between_back`] has walked those bytes before the
    // scheme since `#1786`; this is the same walk, forwards.
    let gap = between_forward(b, after);
    if gap == after {
        return None;
    }
    let mut end = gap;
    // `#2105`: a header that survived a URL encode spells the bytes of its token as well —
    // `Bearer abc%2Bdef`, `Bearer abc%3D` — and the run stopped on the `%`, so the marker covered
    // only the prefix in front of it and the rest of the credential went out in the clear. A `%XX`
    // is stepped over like the byte it stands for, and one that closes a value ends the token the
    // way the byte itself would (`#1533`'s rule, read forwards from the scheme).
    while end < b.len() {
        let c = b[end];
        if is_b64url(c) || matches!(c, b'.' | b'~' | b'+' | b'/' | b'=') {
            end += 1;
            continue;
        }
        // `#2189`: a JSON body escapes its slashes, and the run stopped on the backslash — so
        // `{"Authorization": "Bearer 1\/0abcdef0123"}` ended the token after `1`, missed the floor
        // and left the credential in the clear. `\/` is the `/` this run already reaches through.
        if c == b'\\' && b.get(end + 1) == Some(&b'/') {
            end += 2;
            continue;
        }
        match pct_byte(b, end) {
            Some(byte) if closes_value(byte) => break,
            Some(_) => end += 3,
            None => break,
        }
    }
    // A full stop closes a sentence far more often than it ends a token.
    while end > gap && b[end - 1] == b'.' {
        end -= 1;
    }
    let token = &b[gap..end];
    let varied = token.iter().any(u8::is_ascii_digit)
        || (token.iter().any(u8::is_ascii_uppercase) && token.iter().any(u8::is_ascii_lowercase));
    // Sixteen and a digit or mixed case: "Bearer authentication" is a phrase, not a token. In front
    // of an `Authorization` header that test is the wrong way round (`#1697`) — a lowercase key is
    // the ordinary shape of one — so there the floor is what a token cannot be shorter than and
    // `varied` is not asked.
    let header = after_authorization(b, i);
    let floor = if header { 8 } else { 16 };
    (token.len() >= floor && (varied || header)).then(|| hit(gap, end, label))
}

/// Whether `i` is where the credential of an `Authorization:` header begins (`#1697`).
///
/// The scheme word alone is ambiguous — `Bearer authentication` is a sentence and `bearer of this
/// letter` an idiom — while the header it arrives in is not. Walking back over the whitespace,
/// quotes and escapes that can stand between them (`\"Authorization\": \"Bearer …` inside a JSON
/// string is the same header) and then over the name is what tells the two apart.
fn after_authorization(b: &[u8], i: usize) -> bool {
    // The gap the scheme word followed, plus one quote and one escape on either side of the colon —
    // and a fold or a `%20`/`%09`/`%0d`/`%0a` where one of those bytes would have been (`#1786`).
    let k = between_back(b, i);
    // `#2105`: a header that survived a URL encode spells its colon `%3A`, so the byte in front of
    // the scheme is the escape's last digit — a letter or a digit to `between_back` — and the
    // header was not recognised. The token then had to clear the headerless floor, so a
    // URL-encoded header's credential went out in the clear.
    let k = match escape_ending_at(b, k) {
        Some((start, b':' | b'=')) => start,
        _ if k > 0 && matches!(b[k - 1], b':' | b'=') => k - 1,
        _ => return false,
    };
    let k = between_back(b, k);
    const NAME: &[u8] = b"authorization";
    if k < NAME.len() {
        return false;
    }
    let start = k - NAME.len();
    // A whole word, so `x-authorization` counts and `mauthorization` does not. An escape ending
    // exactly here is a delimiter too (`#2188`): in `%20Authorization%3A%20Bearer tok` the byte
    // before the name is the `0` of `%20`, which read as a letter hid the header and dropped the
    // token back onto the headerless floor.
    let boundary = start == 0
        || !b[start - 1].is_ascii_alphanumeric()
        || escape_ending_at(b, start).is_some_and(|(_, byte)| !byte.is_ascii_alphanumeric())
        // `#2397`: a header that follows an escaped `\n` in a JSON body ends on the escape's `n`.
        || json_escape_ending_at(b, start);
    boundary && b[start..k].eq_ignore_ascii_case(NAME)
}

/// `scheme://user:password@host`: the password goes, the user stays.
fn url_password(b: &[u8], i: usize) -> Option<Hit> {
    if !b[i].is_ascii_alphabetic() {
        return None;
    }
    let scheme_end = i + b[i..]
        .iter()
        .take(32)
        .position(|&c| !(c.is_ascii_alphanumeric() || matches!(c, b'+' | b'.' | b'-')))?;
    // `#2263`: a JSON body escapes the slashes of a URL, and the literal `://` check refused every
    // escaped one — the password of `https:\/\/alice:…@host` went out in the clear while `bearer`
    // and `assignment` had long since stepped over `\/`.
    let user_start = if at(b, scheme_end, b"://") {
        scheme_end + 3
    } else if at(b, scheme_end, b":\\/\\/") {
        scheme_end + 5
    } else {
        return None;
    };
    let stop = |c: u8| {
        c.is_ascii_whitespace() || matches!(c, b'"' | b'\'' | b'<' | b'>' | b'/' | b'?' | b'#')
    };
    // `[` ends the user so that a marker already standing there is never read as one.
    let user_end = run_url(b, user_start, |c| {
        !stop(c) && !matches!(c, b':' | b'@' | b'[' | b']')
    });
    // The user may be empty: `scheme://:password@host` is the basic-auth form git, curl and
    // Nexus all accept, and refusing it whole left an ordinary password in the text — the
    // placeholder and prefix rules rescue a token of that shape, not a password (`#1425`).
    // The walk above already stopped on the colon, so it is still the delimiter of the password.
    if b.get(user_end) != Some(&b':') {
        return None;
    }
    let pass_start = user_end + 1;
    let region_end = run_url(b, pass_start, |c| !stop(c));
    // A password may hold an unescaped `@`; the host starts after the last one.
    let at_sign = b[pass_start..region_end].iter().rposition(|&c| c == b'@')? + pass_start;
    let pass = &b[pass_start..at_sign];
    let placeholder = pass.first().is_some_and(|c| matches!(c, b'$' | b'{'))
        || pass.iter().all(|&c| c == b'*')
        || pass.starts_with(MARKER);
    (!pass.is_empty() && !placeholder).then(|| hit(pass_start, at_sign, "password"))
}

/// Names whose value is a secret, longest first so `client_secret` is not reported as
/// `secret`. A name matches when it *ends* with one: `API_TOKEN`, `DB_PASSWORD` and
/// `AWS_SECRET_ACCESS_KEY` are how these appear in an `.env`, and the bare words almost never do.
const NAMES: &[&str] = &[
    "client_secret",
    "access_key",
    "api_key",
    "apikey",
    "password",
    "passwd",
    "secret",
    "token",
    "pwd",
];

fn secret_name(ident: &[u8]) -> Option<&'static str> {
    let lowered: Vec<u8> = ident
        .iter()
        .map(|&c| {
            if c == b'-' {
                b'_'
            } else {
                c.to_ascii_lowercase()
            }
        })
        .collect();
    NAMES
        .iter()
        .find(|n| lowered.ends_with(n.as_bytes()))
        .copied()
}

/// A value shaped like a name out of code — an uppercase letter inside it and no digit,
/// `AccessTokenRequest`, `ApiKeyConfig`, `MY_SECRET_VALUE` — is a type, a field or a reference to
/// another variable far more often than it is a secret, and this rule reads a great deal of code.
/// Such a value is taken only under a password name, where an all-letter secret is ordinary.
/// A lowercase run (`abcdefghijkl`) is what an unremarkable `.env` token looks like, so it stays;
/// a real key of any prefix is caught by the prefix rules regardless.
fn is_bare_identifier(value: &[u8]) -> bool {
    let Some((first, rest)) = value.split_first() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || *first == b'_') {
        return false;
    }
    let shaped = rest.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_')
        && !value.iter().any(u8::is_ascii_digit);
    shaped && rest.iter().any(u8::is_ascii_uppercase)
}

fn assignment(b: &[u8], i: usize) -> Option<Hit> {
    if !is_ident(b[i]) {
        return None;
    }
    // A name is short; capping the run keeps a long hyphenated token from being rescanned
    // from every segment.
    let name_end = run(&b[..b.len().min(i + 65)], i, is_b64url);
    if name_end - i > 64 {
        return None;
    }
    let label = secret_name(&b[i..name_end])?;
    // `#2056`: a pretty-printed JSON or YAML dump puts the value on the line after the colon —
    // `"api_key":\n  "…"` — and a blank that was only a space or a tab stopped there, so every
    // secret in a multi-line dump went out in the clear. The same bytes [`between_forward`] and
    // [`between_back`] step over, for the same reason.
    let blank = |c: u8| matches!(c, b' ' | b'\t' | b'\r' | b'\n');
    // `#415`: inside an escaped JSON string the bytes are `\"password\": \"…\"` — the backslash
    // before each quote is part of the text, so a check that only looks for the quote sees `\` and
    // gives up. Skip one escape before each quote; in plain text this is a no-op.
    let quoteless = |b: &[u8], mut k: usize| -> usize {
        if b.get(k) == Some(&b'\\') {
            k += 1;
        }
        if matches!(b.get(k), Some(b'"' | b'\'')) {
            return k + 1;
        }
        // `#3152`: a quote a URL encode left (`%22`, `%27`) ends a value exactly as the literal one
        // does, so the same step is taken over the three bytes.
        if pct_byte(b, k).is_some_and(|byte| matches!(byte, b'"' | b'\'')) {
            k += 3;
        }
        k
    };
    // `#2796`: the fold between a name and its value — or between the separator and the value — is
    // spelled `\n`, `\r` or `\t` inside a JSON string, and `blank` covers the raw bytes only, so
    // the walk stopped on the `n`/`r`/`t` of the escape and the value read as one byte long (or
    // swallowed the escape's letter). The same two bytes [`between_forward`] and [`between_back`]
    // step over. `#2795`: a name and its value that survived a URL encode spell the `=` or `:`
    // between them `%3D` or `%3A`, and only the literal bytes were read as a separator — so a
    // secret in a percent-encoded query string or redirect parameter went out in the clear. The
    // same escape [`after_authorization`] reads for the header's colon.
    let gap = |b: &[u8], mut k: usize| -> usize {
        loop {
            if fold_escape(b, k) {
                k += 2;
                continue;
            }
            // `#3151`: `%20` is the blank a URL encode leaves, and `gap` only knew the literal
            // bytes — so `api_key%20%3D%20abcdef` never reached its separator and
            // `token=%20"abcdef"` stopped at the escape. Folded in here, where every other blank
            // is read, so the step is taken on the way to a name, a separator and a value alike.
            if pct_byte(b, k).is_some_and(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n')) {
                k += 3;
                continue;
            }
            let next = run(b, k, blank);
            if next == k {
                return k;
            }
            k = next;
        }
    };
    let separator = |b: &[u8], k: usize| match pct_byte(b, k) {
        Some(b'=' | b':') => Some(k + 3),
        _ if matches!(b.get(k), Some(b'=' | b':')) => Some(k + 1),
        _ => None,
    };
    let mut j = quoteless(b, gap(b, name_end));
    let sep = separator(b, j)?;
    // `==` is a comparison and `::` a path, not an assignment.
    if matches!(b.get(sep), Some(b'=' | b':')) {
        return None;
    }
    j = sep;
    // `#3151`: the quote is read **before** the `%20` walk now, so `token=%20"abcdef"` loses both
    // its blank and its opening quote. The walk used to run first, which left the quote outside the
    // value: the run began at `"`, stopped on it, and the credential went out in the clear.
    j = quoteless(b, gap(b, j));
    // A password is a password whatever it looks like: `hunter2` and `Sup3r$ecret!` are the shapes
    // a `cat .env` actually produces, and both were missed because the value was scanned as a
    // base64url run (the `$` and `!` ended it after five characters) and then held to a twelve
    // character floor (`#415`). So for those three names the value is any run without a separator.
    let password = matches!(label, "password" | "passwd" | "pwd");
    // What a password run stops at: everything a value cannot carry, and a backslash, which starts
    // an escape a JSON body writes (`#2056`, `#2189`).
    let not_a_separator = |c: u8| {
        !matches!(
            c,
            b' ' | b'\t'
                | b'\n'
                | b'\r'
                | b'"'
                | b'\''
                | b'`'
                | b','
                | b';'
                | b')'
                | b']'
                | b'}'
                | b'>'
                | b'<'
                | b'&'
                | b'\\'
        )
    };
    let mut end = if password {
        // `#3153`: this branch scanned raw bytes only, so `%26` — the `&` that ends a query
        // parameter — did not stop it and a URL-encoded query swallowed every parameter behind the
        // password into the one marker. It is a byte walk now, the rule `#1533` put on the other
        // branch: a `%XX` that stands for a byte ending a value ends the run, one that stands for
        // anything else is three bytes of the value.
        let mut end = j;
        while end < b.len() {
            // The escape is read **before** the byte, because `%` is itself a byte a password may
            // carry (`not_a_separator` accepts it) and a walk that stepped over the `%` lost the
            // three-byte escape behind it — `abc%26next=1` was swallowed whole.
            let escaped = pct_byte(b, end);
            if let Some(byte) = escaped {
                if closes_value(byte) {
                    break;
                }
                end += 3;
                continue;
            }
            if not_a_separator(b[end]) {
                end += 1;
                continue;
            }
            // `#2189`: `{"password": "a\/bcdef"}` is one value with a slash in it, and the run used
            // to stop on the backslash — the value was cut short and only its prefix redacted.
            if b[end] == b'\\' && b.get(end + 1) == Some(&b'/') {
                end += 2;
                continue;
            }
            break;
        }
        end
    } else {
        // `#1533`: a `%XX` inside a value is the byte it stands for. `%26` is the `&` that ends
        // the query parameter, so the value stops there; `%2F` is a `/` that belongs to it, so
        // the scan steps over three bytes instead of stopping on the `%` and redacting nothing.
        // `#1698`: a value that runs through a `.` or a `:` is a path through code far more often
        // than it is a key — but the run used to stop at the first one, so `?token=v1.abcdef0123`
        // was read as the two characters `v1` and left in the clear. The run goes on; what keeps a
        // reference out is the digit rule below.
        let mut end = j;
        while end < b.len() {
            let c = b[end];
            // `#1940`: `~` is an RFC 3986 unreserved character and an OAuth secret of this shape
            // carries one, so a value like `abc~def0123456789` ended at the `~` and was left in
            // the clear under the twelve-character floor.
            if is_b64url(c) || matches!(c, b'/' | b'+' | b'=' | b'.' | b':' | b'~') {
                end += 1;
                continue;
            }
            // `#2056`: a JSON value escapes its slashes (`{"refresh_token": "1\/0abcdef…"}`), and
            // the backslash ended the run after the first character — a slash-escaped OAuth token
            // was left in the clear. `\/` is the `/` this run already reaches through.
            if c == b'\\' && b.get(end + 1) == Some(&b'/') {
                end += 2;
                continue;
            }
            match pct_byte(b, end) {
                Some(byte) if closes_value(byte) => break,
                Some(_) => end += 3,
                None => break,
            }
        }
        end
    };
    // `#1787`: a full stop that ends the sentence is the sentence's, not the value's. The run
    // reaches through `.` — that is what makes `v1.abcdef0123` a key — so a key written at the end
    // of a sentence arrived here carrying its stop, the dotted rule below then read the key as a
    // reference, and the secret went out in the clear. Trim only a stop that ends the text or is
    // followed by whitespace: `v1.abcdef` still keeps its inside dot.
    while end > j && b[end - 1] == b'.' && b.get(end).is_none_or(u8::is_ascii_whitespace) {
        end -= 1;
    }
    // `${…}`, `$(…)`, `~/…` and `[redacted:…]` never start a value; an absolute path does not
    // either. The marker matters for idempotence: without `[` here, the second pass reads
    // `[redacted:password]` as a value that starts with `[` and ends at `]`, redacts it again, and
    // the pass is no longer a fixed point. `~` is listed for the same reason the rule was written:
    // a value that starts with one is a home-relative path, while a `~` *inside* one continues it
    // (`#1940`), so `token=abc~def…` is a key and `token=~/notes` is not.
    // `#2264`: a JSON body spells the leading `/` of a path `\/`, and the single-byte match saw a
    // backslash — so the escaped spelling of a path was redacted where the plain one is kept.
    if matches!(b.get(j), Some(b'/' | b'$' | b'[' | b'{' | b'(' | b'~')) || at(b, j, b"\\/") {
        return None;
    }
    // `#1698`: `token: process.env.API_KEY` and `api_key: config.keys.signing` are the shapes a
    // dotted value takes when it is a reference rather than a secret. A credential of this shape
    // carries a digit; a path through code does not. A password is exempt: `hunter2.scout` is a
    // password and the `.` was never what made it one.
    if !password
        && b[j..end].iter().any(|c| matches!(c, b'.' | b':'))
        && !b[j..end].iter().any(u8::is_ascii_digit)
    {
        return None;
    }
    // `#1698`: the value run reaches through the dots a JWT is made of, so `id_token=eyJ…` would
    // now be taken here and reported as a `token`. The shape has its own label; leave it to that.
    if !password && jwt(b, j).is_some() {
        return None;
    }
    let len = end - j;
    // Six characters is allowed only when something in them is not a letter — `hunter2`, `Sup3r$e!`
    // — because `password: required` and `password: elevenchars` are a config schema, not a secret,
    // and a redacted field name degrades every read of a codebase.
    let acceptable = if password {
        len >= 12 || (len >= 6 && b[j..end].iter().any(|c| !c.is_ascii_alphabetic()))
    } else {
        len >= 12
    };
    if !acceptable {
        return None;
    }
    // A type or a variable name where a secret was expected: `token: AccessTokenRequest` is code.
    if !matches!(label, "password" | "passwd" | "pwd") && is_bare_identifier(&b[j..end]) {
        return None;
    }
    let closed = match b.get(end) {
        None => true,
        Some(&c) if closes_value(c) => true,
        // A percent-escape closes the value the way the byte it stands for would — `?token=…%26x=1`
        // ends where `?token=…&x=1` does (`#1533`).
        Some(&b'%') => pct_byte(b, end).is_some_and(closes_value),
        // `#1698`: a `.` is part of the value now, so this arm is only reached by the password
        // branch, where a trailing full stop is still the sentence's.
        Some(b'.') => !b.get(end + 1).is_some_and(|c| !c.is_ascii_whitespace()),
        Some(_) => false,
    };
    closed.then(|| hit(j, end, label))
}

/// A PEM private key: the whole block, header to footer, becomes one marker.
fn private_key(b: &[u8], i: usize) -> Option<Hit> {
    const BEGIN: &[u8] = b"-----BEGIN ";
    if !at(b, i, BEGIN) {
        return None;
    }
    let label_start = i + BEGIN.len();
    let label_end = label_start + find(&b[label_start..], b"-----", 40)?;
    if !is_private_label(&b[label_start..label_end]) {
        return None;
    }
    let body = label_end + 5;
    if let Some(footer) = footer_end(b, body) {
        return Some(hit(i, footer, "private-key"));
    }
    // No footer: the output was cut short, or the key was never closed. What was printed of
    // the body is still a key, so take the header and the base64 lines that follow it, and
    // stop at the first line that is something else.
    let mut end = body;
    let mut cursor = body;
    let mut lines = 0;
    while cursor < b.len() {
        // `#2337`: a key copied out of a JSON body spells its newlines `\n`, so there is no raw
        // newline to split on — the whole remainder read as one "line" whose backslashes failed
        // the base64 test, `lines` stayed zero, and a truncated key went out in the clear.
        let (line_end, next) = line_break(b, cursor);
        let line = &b[cursor..line_end];
        let lead = line
            .iter()
            .take_while(|&&c| c == b' ' || c == b'\t')
            .count();
        let text = trim_end(&line[lead..]);
        // A `\/` is the `/` base64 spells, and a JSON body escapes it (`#2337`).
        let base64 = !text.is_empty() && base64_body(text);
        let pem_header = text.starts_with(b"Proc-Type:") || text.starts_with(b"DEK-Info:");
        if base64 && (text.len() >= 16 || lines > 0) {
            lines += 1;
            end = cursor + lead + text.len();
        } else if !(pem_header || text.is_empty() && lines == 0) {
            break;
        }
        cursor = next;
    }
    (lines > 0).then(|| hit(i, end, "private-key"))
}

/// Where the line at `cursor` ends, and where the next one begins (`#2337`).
///
/// A raw newline is one byte; the `\n` and `\r\n` a JSON body writes in its place are two and
/// four, and `\r\n` is one fold rather than two newlines.
fn line_break(b: &[u8], cursor: usize) -> (usize, usize) {
    let mut k = cursor;
    while k < b.len() {
        if b[k] == b'\n' {
            return (k, k + 1);
        }
        if b[k] == b'\\' && matches!(b.get(k + 1), Some(b'n' | b'r')) {
            let after = if b[k + 1] == b'r'
                && b.get(k + 2) == Some(&b'\\')
                && b.get(k + 3) == Some(&b'n')
            {
                k + 4
            } else {
                k + 2
            };
            return (k, after);
        }
        k += 1;
    }
    (b.len(), b.len())
}

/// Whether `text` is one line of base64, reading a JSON body's escaped `/` as the `/` it stands
/// for (`#2337`).
fn base64_body(text: &[u8]) -> bool {
    let mut k = 0;
    while k < text.len() {
        if text[k] == b'\\' && text.get(k + 1) == Some(&b'/') {
            k += 2;
            continue;
        }
        if !(text[k].is_ascii_alphanumeric() || matches!(text[k], b'+' | b'/' | b'=')) {
            return false;
        }
        k += 1;
    }
    true
}

fn trim_end(mut text: &[u8]) -> &[u8] {
    while let [rest @ .., b' ' | b'\t' | b'\r'] = text {
        text = rest;
    }
    text
}

fn is_private_label(label: &[u8]) -> bool {
    label.ends_with(b"PRIVATE KEY")
}

/// The longest key body searched for its footer. A 4096-bit RSA key is about 3 KiB; past this
/// the block is read as unclosed, and its base64 lines are taken instead.
const MAX_KEY_BODY: usize = 16 * 1024;

/// Where the `-----END … PRIVATE KEY-----` line that closes a block starting at `from` ends.
fn footer_end(b: &[u8], from: usize) -> Option<usize> {
    const END: &[u8] = b"-----END ";
    let at_footer = from + find(&b[from..], END, MAX_KEY_BODY)?;
    let label_start = at_footer + END.len();
    let label_end = label_start + find(&b[label_start..], b"-----", 40)?;
    is_private_label(&b[label_start..label_end]).then_some(label_end + 5)
}

/// Offset of `needle` in the first `limit` bytes of `hay`.
fn find(hay: &[u8], needle: &[u8], limit: usize) -> Option<usize> {
    let hay = &hay[..hay.len().min(limit)];
    hay.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(text: &str) -> String {
        redact(text, &[]).text
    }

    /// Run the scanner and check the two things every case owes: the replacement, and that
    /// a second pass finds nothing more to do.
    fn fires(input: &str, expected: &str) {
        let first = redact(input, &[]);
        assert_eq!(first.text, expected, "input: {input}");
        assert!(first.count >= 1, "nothing was counted for: {input}");
        let second = redact(&first.text, &[]);
        assert_eq!(second.text, first.text, "not idempotent for: {input}");
        assert_eq!(second.count, 0, "a marker was matched again: {input}");
    }

    fn passes(input: &str) {
        let out = redact(input, &[]);
        assert_eq!(out.text, input, "a near-miss was changed");
        assert_eq!(out.count, 0);
    }

    // sk- ------------------------------------------------------------------------------------

    #[test]
    fn an_sk_key_of_twenty_or_more_characters_is_redacted() {
        fires(
            "key is sk-abcdefghij0123456789 ok",
            "key is [redacted:api-key] ok",
        );
        fires(
            "ANTHROPIC=sk-ant-api03-AbCdEfGhIjKlMnOpQrStUv_wx-yz",
            "ANTHROPIC=[redacted:api-key]",
        );
        fires("\"sk-proj-abcdefghij0123456789\"", "\"[redacted:api-key]\"");
    }

    #[test]
    fn an_sk_prefix_that_is_short_or_inside_a_word_is_left_alone() {
        passes("sk-abcdefghij012345678"); // 19 after the prefix
        passes("sk-learn");
        passes("the task-abcdefghij0123456789 queue");
        passes("risk-assessment-for-the-whole-quarter");
    }

    // GitHub ----------------------------------------------------------------------------------

    #[test]
    fn github_tokens_of_every_kind_are_redacted() {
        for kind in ["ghp", "gho", "ghu", "ghs", "ghr"] {
            let token = format!("{kind}_0123456789abcdefghijABCDEFGHIJ");
            fires(&format!("token {token}!"), "token [redacted:github-token]!");
        }
        fires(
            "github_pat_11ABCDEFG0abcdefghij_klmnopqrstuvwxyz",
            "[redacted:github-token]",
        );
    }

    #[test]
    fn a_github_token_that_is_too_short_or_of_an_unknown_kind_is_left_alone() {
        passes("ghp_0123456789abcdefghijABCDEFGHI"); // 29
        passes("ghx_0123456789abcdefghijABCDEFGHIJ");
        passes("github_pat_short");
        passes("ghp_ is the prefix GitHub uses");
    }

    // AWS -------------------------------------------------------------------------------------

    #[test]
    fn an_aws_access_key_id_is_redacted() {
        fires(
            "id AKIAIOSFODNN7EXAMPLE here",
            "id [redacted:aws-key-id] here",
        );
        fires("ASIAIOSFODNN7EXAMPLE", "[redacted:aws-key-id]");
    }

    #[test]
    fn something_that_only_starts_like_an_aws_key_id_is_left_alone() {
        passes("AKIAIOSFODNN7EXAMPL"); // 15
        passes("AKIAIOSFODNN7EXAMPLES"); // 17
        passes("AKIAiosfodnn7example1234");
        passes("AKIAIOSFODNN7EXAMPLEx");
    }

    // Slack -----------------------------------------------------------------------------------

    #[test]
    fn slack_tokens_are_redacted() {
        for kind in ["xoxb", "xoxp", "xoxa", "xoxr", "xoxs"] {
            fires(
                &format!("{kind}-123456789012-AbCdEfGhIj"),
                "[redacted:slack-token]",
            );
        }
    }

    #[test]
    fn a_short_or_unknown_slack_shape_is_left_alone() {
        passes("xoxb-123456789"); // 9
        passes("xoxz-123456789012-AbCdEfGhIj");
        passes("xoxb is how a bot token starts");
    }

    // Google ----------------------------------------------------------------------------------

    #[test]
    fn a_google_api_key_is_redacted() {
        let key = format!("AIza{}", "Sy0123456789_abcdefghijKLMNOPQRST-x");
        assert_eq!(key.len(), 4 + 35);
        fires(&format!("key={key}&x=1"), "key=[redacted:google-key]&x=1");
    }

    #[test]
    fn a_google_key_that_is_too_short_is_left_alone() {
        passes("AIzaSy0123456789_abcdefghijKLMNOPQRST-"); // 34 after the prefix
        passes("AIza is how a Google key starts");
    }

    // Private keys ----------------------------------------------------------------------------

    #[test]
    fn a_whole_private_key_block_becomes_one_marker() {
        let block = "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA1234567890abcdef\nZm9vYmFy\n-----END RSA PRIVATE KEY-----";
        fires(
            &format!("before\n{block}\nafter"),
            "before\n[redacted:private-key]\nafter",
        );
        fires(
            "-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----",
            "[redacted:private-key]",
        );
        fires(
            "-----BEGIN OPENSSH PRIVATE KEY-----\\nb3BlbnNzaC1rZXk\\n-----END OPENSSH PRIVATE KEY-----\\n",
            "[redacted:private-key]\\n",
        );
    }

    #[test]
    fn a_private_key_cut_off_before_its_footer_is_still_redacted() {
        fires(
            "-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASC\nKcwggSjAgEAAoIBAQC7VJTUt9Us8cKj\n[output truncated]",
            "[redacted:private-key]\n[output truncated]",
        );
    }

    /// `#2337`: a key copied out of a JSON body spells its newlines `\n` and its slashes `\/`. With
    /// no raw newline the fallback read the whole remainder as one line, the backslashes failed the
    /// base64 test, `lines` stayed zero and the truncated key went out in the clear.
    #[test]
    fn an_escaped_and_truncated_private_key_is_still_redacted() {
        fires(
            "-----BEGIN PRIVATE KEY-----\\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASC\\nKcwggSjAgEAAoIBAQC7VJTUt9Us8cKj\\/x\\n[output truncated]",
            "[redacted:private-key]\\n[output truncated]",
        );
    }

    #[test]
    fn public_keys_certificates_and_a_bare_header_are_left_alone() {
        passes("-----BEGIN PUBLIC KEY-----\nMIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8A\n-----END PUBLIC KEY-----");
        passes("-----BEGIN CERTIFICATE-----\nMIIDdzCCAl+gAwIBAgIEAgAAuTANBgkqhkiG9w0B\n-----END CERTIFICATE-----");
        passes("Keys start with -----BEGIN PRIVATE KEY----- and end with a footer.");
    }

    // Bearer ----------------------------------------------------------------------------------

    #[test]
    fn a_bearer_token_is_replaced_and_the_word_stays() {
        fires(
            "Authorization: Bearer abc123DEF456ghi789jkl",
            "Authorization: Bearer [redacted:bearer-token]",
        );
        fires(
            "curl -H 'authorization: bearer Zm9vYmFyYmF6cXV4MTIz'",
            "curl -H 'authorization: bearer [redacted:bearer-token]'",
        );
        fires(
            "Send Bearer abc123DEF456ghi789jkl.",
            "Send Bearer [redacted:bearer-token].",
        );
    }

    /// `#2336`: a header folded with the two bytes a JSON body spells a CRLF with (`\r\n`) used to
    /// end the walk on the `r`, so the token started at the `n` after it — one byte, under every
    /// floor — and a lowercase key of eight characters went out in the clear.
    #[test]
    fn a_header_folded_with_json_escapes_still_carries_its_credential() {
        // The fold belongs to the gap after the scheme.
        fires(
            "{\"Authorization\":\"Bearer\\r\\n abcdefgh\"}",
            "{\"Authorization\":\"Bearer\\r\\n [redacted:bearer-token]\"}",
        );
        // The fold sits between the name and the scheme, where the walk goes backwards: losing it
        // hid the header and dropped the token back onto the headerless sixteen-character floor.
        fires(
            "{\"Authorization\":\\r\\n \"Bearer abcdefgh\"}",
            "{\"Authorization\":\\r\\n \"Bearer [redacted:bearer-token]\"}",
        );
    }

    /// `#2397`: a JSON body spells a break with a backslash, and the `n`/`r`/`t` of that escape is a
    /// word byte — so a secret standing right behind one had no edge in front of it and went out
    /// in the clear, and a header behind one lost its header and dropped onto the bare-token floor.
    #[test]
    fn a_secret_after_a_json_escaped_break_is_still_redacted() {
        fires(
            concat!("log\\n", "sk-abcdefghijklmnopqrst"),
            concat!("log\\n", "[redacted:api-key]"),
        );
        fires(
            concat!("env\\r\\n", "token=abcdefgh1234"),
            concat!("env\\r\\n", "token=[redacted:token]"),
        );
        fires(
            concat!("log\\t", "sk-abcdefghijklmnopqrst"),
            concat!("log\\t", "[redacted:api-key]"),
        );
        // The header walk reads the same escape as the boundary of the name it walks back over.
        fires(
            concat!("x\\r\\n", "Authorization: Bearer ", "abcdefghijkl"),
            concat!(
                "x\\r\\n",
                "Authorization: Bearer ",
                "[redacted:bearer-token]"
            ),
        );
    }

    /// `#2466`: `fold_escape` read `\n` and `\r` but not `\t`, so a JSON-escaped tab in an
    /// `Authorization` header either hid the header — dropping an 8-character token onto the
    /// 16-character headerless floor — or corrupted the escape by absorbing its `t` into the
    /// marker.
    #[test]
    fn a_json_escaped_tab_does_not_hide_an_authorization_header() {
        // The escape before the scheme: the header is still recognised, so the token clears the
        // header floor.
        fires(
            r#"{"Authorization":"\tBearer abcdefgh"}"#,
            r#"{"Authorization":"\tBearer [redacted:bearer-token]"}"#,
        );
        // The escape after the scheme: the tab is a gap, not the first byte of the token, so it
        // stays outside the marker.
        fires(
            r#"{"Authorization":"Bearer\tabcdefgh"}"#,
            r#"{"Authorization":"Bearer\t[redacted:bearer-token]"}"#,
        );
    }

    #[test]
    fn the_word_bearer_in_prose_is_left_alone() {
        passes("Bearer authentication is described in RFC 6750");
        passes("the bearer of this letter");
        passes("Bearer tokens are sent in a header");
        passes("Bearer abcdefghijklmnopqrstuvwxyz"); // no digit, no mixed case
    }

    /// `#1697`: the header that carries a token is the one piece of context that says a run of
    /// characters is a credential, and it was not read. So an all-lowercase key, a short one, and
    /// every `Basic` line went through untouched — while `Bearer authentication` kept its guard.
    #[test]
    fn an_authorization_header_carries_a_credential_of_any_shape() {
        // No digit and no mixed case: a real key of this shape was dropped by `varied`.
        fires(
            concat!("Authorization: Bearer ", "abcdef", "ghijkl"),
            concat!("Authorization: Bearer ", "[redacted:", "bearer-token]"),
        );
        // Short: under the sixteen-character floor.
        fires(
            concat!("Authorization: Bearer ", "abc", "12345"),
            concat!("Authorization: Bearer ", "[redacted:", "bearer-token]"),
        );
        // The other scheme that carries a credential in the same shape.
        fires(
            concat!("Authorization: Basic ", "dXNlcj", "pwYXNz"),
            concat!("Authorization: Basic ", "[redacted:", "basic-credential]"),
        );
        // A header line that survived a URL encode: `%20` is the space after the scheme.
        fires(
            concat!("curl -H 'Authorization: Bearer%20", "abcdef", "0123456789'"),
            concat!(
                "curl -H 'Authorization: Bearer%20",
                "[redacted:",
                "bearer-token]'"
            ),
        );
        // Escaped inside a JSON string, where the backslash is part of the text (`#415`).
        fires(
            concat!(
                r#"{\"headers\": {\"Authorization\": \"Basic "#,
                "dXNlcj",
                "pwYXNz",
                r#"\"}}"#
            ),
            concat!(
                r#"{\"headers\": {\"Authorization\": \"Basic "#,
                "[redacted:",
                "basic-credential]",
                r#"\"}}"#
            ),
        );
        // Without a header in front the old guard stands: `Basic` opens a sentence too.
        passes("Basic authentication is not the same as bearer");
    }

    /// `#1786`: the space between the colon and the scheme survived a URL encode as `%20`, so the
    /// byte in front of `Bearer` is `0` — which `is_word` calls a letter or digit — and the scheme
    /// was never tried; the header walk could not cross the escape either. The credential went out
    /// in the clear while the module promised the header is what makes it one.
    #[test]
    fn a_percent_encoded_authorization_header_still_carries_its_credential() {
        fires(
            "Authorization:%20Bearer abcdef0123456789",
            "Authorization:%20Bearer [redacted:bearer-token]",
        );
        // The same escape in front of a `Basic` blob too short for the headerless floor.
        fires(
            "Authorization:%20Basic dXNlcjpwYXNz",
            "Authorization:%20Basic [redacted:basic-credential]",
        );
    }

    /// `#1786`: a client that wrapped its request folded the header after the colon. The `\r\n` is
    /// the same colon for the purpose of the gate; without it the floor fell back to sixteen
    /// characters and `varied` was required again, so a short or all-lowercase token went out
    /// unredacted — a 12-character `Basic` blob among them.
    #[test]
    fn a_folded_authorization_header_is_read_as_one_header() {
        fires(
            "Authorization: \r\n Basic dXNlcjpwYXNz",
            "Authorization: \r\n Basic [redacted:basic-credential]",
        );
        // No digit and no mixed case: only the header can say this run of characters is a key.
        fires(
            "Authorization: \r\n Bearer abcdefghijkl",
            "Authorization: \r\n Bearer [redacted:bearer-token]",
        );
    }

    // JWT -------------------------------------------------------------------------------------

    #[test]
    fn a_jwt_is_redacted() {
        fires(
            "id_token=eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NSJ9.dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk;",
            "id_token=[redacted:jwt];",
        );
    }

    #[test]
    fn something_that_only_looks_like_the_start_of_a_jwt_is_left_alone() {
        passes("eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NSJ9"); // two parts
        passes("eyJ.a.b");
        passes("see eyJ for the base64 of an opening brace and quote");
        passes("xeyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NSJ9.dBjftJeZ4CVP");
    }

    // URL userinfo ----------------------------------------------------------------------------

    #[test]
    fn the_password_in_a_url_is_replaced_and_the_user_stays() {
        fires(
            "clone https://alice:hunter2@example.com/repo.git",
            "clone https://alice:[redacted:password]@example.com/repo.git",
        );
        fires(
            "postgres://app:p%40ss@db.internal:5432/app",
            "postgres://app:[redacted:password]@db.internal:5432/app",
        );
        fires(
            "mongodb+srv://u:p@ss@cluster0.example.net/db",
            "mongodb+srv://u:[redacted:password]@cluster0.example.net/db",
        );
    }

    /// `#1425`: the empty-user form `scheme://:password@host` is the basic-auth shape git, curl
    /// and Nexus all accept. The rule refused a URL whose userinfo had no user in it, so an
    /// ordinary password reached the model and the transcript while the module promised "the
    /// password goes, the user stays".
    #[test]
    fn a_url_with_an_empty_user_still_loses_its_password() {
        fires(
            "postgres://:hunter2@db.internal:5432/app",
            "postgres://:[redacted:password]@db.internal:5432/app",
        );
        fires(
            "https://:s3cretPW@registry.corp/v2/library/nginx/manifests",
            "https://:[redacted:password]@registry.corp/v2/library/nginx/manifests",
        );
        // The same URL with its placeholder already in place is untouched, and a port is not a
        // password: no `@`, no userinfo.
        passes("postgres://:[redacted:password]@db.internal:5432/app");
        passes("https://db.internal:5432/app");
    }

    #[test]
    fn urls_without_a_password_or_with_a_placeholder_are_left_alone() {
        passes("https://example.com:8080/path");
        passes("ssh://git@github.com/org/repo");
        passes("https://alice@example.com/");
        passes("http://[::1]:8080/");
        passes("https://alice:${DB_PASSWORD}@example.com/");
        passes("https://alice:****@example.com/");
        passes("see user:pass@host for the format"); // no scheme
        passes("https://example.com/a:b@c");
    }

    #[test]
    fn a_secret_that_is_the_user_of_a_url_is_found_as_well() {
        fires(
            "https://sk-abcdefghij0123456789:hunter2@example.com",
            "https://[redacted:api-key]:[redacted:password]@example.com",
        );
    }

    // Assignments -----------------------------------------------------------------------------

    #[test]
    fn a_secret_named_assignment_is_redacted_and_the_name_stays() {
        fires("API_TOKEN=abcdef0123456789", "API_TOKEN=[redacted:token]");
        fires(
            "export DB_PASSWORD=correct-horse-battery",
            "export DB_PASSWORD=[redacted:password]",
        );
        fires(
            "aws_secret_access_key = wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            "aws_secret_access_key = [redacted:access_key]",
        );
        fires(
            r#"{"client_secret": "0123456789abcdefAB"}"#,
            r#"{"client_secret": "[redacted:client_secret]"}"#,
        );
        fires(
            "password: 'abcdefghijkl'",
            "password: '[redacted:password]'",
        );
        fires(
            "GET /x?access_token=abc123abc123abc&b=1",
            "GET /x?access_token=[redacted:token]&b=1",
        );
        fires(
            "GET /x?token=abc123abc123abc&b=1",
            "GET /x?token=[redacted:token]&b=1",
        );
        fires("--token=abcdef0123456789", "--token=[redacted:token]");
        fires("API_KEY=abcdef0123456789", "API_KEY=[redacted:api_key]");
        fires("apikey=abcdef0123456789", "apikey=[redacted:apikey]");
        fires("passwd = abcdef0123456789", "passwd = [redacted:passwd]");
        fires("pwd=abcdef0123456789", "pwd=[redacted:pwd]");
        fires("secret=abcdef0123456789", "secret=[redacted:secret]");
        fires(
            "access_key=abcdef0123456789",
            "access_key=[redacted:access_key]",
        );
        // The exception above is for names that carry keys; a password may be all letters.
        fires(
            "DB_PASSWORD=correcthorsebatterystaple",
            "DB_PASSWORD=[redacted:password]",
        );
        // `#415`: the two shapes a `cat .env` actually produces — a short value, and a value with
        // punctuation in it — both used to pass through untouched.
        fires("password=hunter2", "password=[redacted:password]");
        // A name whose value carries punctuation: the `!` used to end the value run.
        fires("DB_PASSWORD=hunter2!", "DB_PASSWORD=[redacted:password]");
        // …and the same shape inside an escaped JSON string, where every quote has a backslash
        // in front of it and the old scan gave up on the first one it met.
        fires(
            r#"{"json": "{\"password\": \"hunter2\"}"}"#,
            r#"{"json": "{\"password\": \"[redacted:password]\"}"}"#,
        );
    }

    /// `#1698`: the value of a key name stopped at the first `.` or `:`, so a key of the shape
    /// `v1.abcdef…0123` was read as its first two characters — under the twelve-character floor,
    /// and left in the clear.
    #[test]
    fn a_key_that_runs_through_a_dot_or_a_colon_is_still_taken() {
        fires(
            concat!("GET /x?token=v1.", "abcdef", "0123456789&y=2"),
            concat!("GET /x?token=", "[redacted:", "token]&y=2"),
        );
        fires(
            concat!(r#"{"api_key": "pk:"#, "abcdef", r#"0123456789"}"#),
            concat!(r#"{"api_key": ""#, "[redacted:", r#"api_key]"}"#),
        );
        // A dotted value with no digit in it is a reference to something, not a key.
        passes("token: process.env.API_KEY");
        passes("api_key: config.keys.signing");
    }

    /// `#1787`: the sentence's full stop rode into the value, the dotted rule read the key as a
    /// reference and left it in the clear — a secret at the end of a sentence was the one place
    /// nobody redacted.
    #[test]
    fn a_key_that_ends_a_sentence_loses_only_the_full_stop() {
        fires(
            "Use api_key=abcdefghijkl.",
            "Use api_key=[redacted:api_key].",
        );
        fires(
            "the token is token=abcdefghijkl\nnext line",
            "the token is token=[redacted:token]\nnext line",
        );
        // A password has no digit rule, and its own stop is the sentence's too.
        fires("password=hunter2.", "password=[redacted:password].");
        // …and a reference at the end of a sentence is still a reference.
        passes("api_key: config.keys.signing.");
    }

    /// `#1533`: a query value ends where the query ends. `%26` is an `&` and `#` starts a
    /// fragment; neither closed the value, so both secrets went out in the clear while the
    /// unencoded spelling (`?token=…&b=1`) was redacted.
    #[test]
    fn a_query_secret_ends_at_an_encoded_delimiter_or_a_fragment() {
        fires(
            "https://example.com/?token=abc123abc123abc%26next=1",
            "https://example.com/?token=[redacted:token]%26next=1",
        );
        fires(
            "https://example.com/?api_key=abcdef0123456789#done",
            "https://example.com/?api_key=[redacted:api_key]#done",
        );
        // An encoded *non*-delimiter is part of the value: `%2F` is a `/` inside the secret, and
        // stopping at the `%` redacted nothing at all — the three bytes before it are under the
        // length floor.
        fires(
            "https://example.com/?token=abc%2Fdef%2Fghi%2Fjk",
            "https://example.com/?token=[redacted:token]",
        );
    }

    #[test]
    fn an_assignment_whose_value_is_not_a_plain_secret_is_left_alone() {
        passes("password=short");
        passes("password=elevenchars"); // 11
        passes("token=${API_TOKEN_VALUE_FROM_ENV}");
        passes("password=$(cat /run/secrets/db_password)");
        passes("secret_path=/etc/ssl/private/server.key");
        passes("token=/var/run/secrets/kubernetes.io/serviceaccount/token");
        passes("OLDPWD=/home/user/projects/eclipse");
        passes("token == abcdefghijklmnop");
        passes("password: required");
        passes("token = generate_secret_key_value()");
        passes("tokenizer=abcdefghijklmnop");
        passes("max_tokens=1234567890123");
        // `#415`: this used to pass, deliberately (`!` ended the run after twelve characters of
        // scanning). It is a password with a punctuation mark in it — the commonest shape there is.
        fires("password=abcdefghijkl!zzz", "password=[redacted:password]");
        // A type or a variable where a secret was expected. Seen in the agent's own source, so it
        // is the case that matters most: a redacted field name degrades every read of a codebase.
        passes("token: AccessTokenRequest");
        passes("api_key: ApiKeyConfig");
        passes("access_key: AuthenticationProvider");
        passes("secret: SomeLongIdentifierName");
    }

    #[test]
    fn a_value_that_is_a_known_key_is_reported_under_the_assignments_name() {
        fires(
            "API_KEY=sk-abcdefghij0123456789",
            "API_KEY=[redacted:api_key]",
        );
    }

    // The properties --------------------------------------------------------------------------

    #[test]
    fn ordinary_prose_and_logs_pass_through_byte_identical() {
        passes("");
        passes("The quick brown fox jumps over the lazy dog.");
        passes("2026-11-28T19:00:00Z INFO server listening on 127.0.0.1:8787 (pid 4242)");
        passes("error[E0432]: unresolved import `crate::redact` at src/lib.rs:12:5");
        passes("commit d3fc7fe docs: the repository is private until the first public release");
        passes("sha256:9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08");
        passes("let token = lexer.next_token(); // tokens are not secrets");
        passes("Reset your password at https://example.com/reset?user=1 and log in again.");
        passes("héllo wörld — ünïcode ✓ and 日本語 pass through");
        passes("    \t\n\r\n");
    }

    #[test]
    fn an_already_redacted_region_is_not_touched() {
        passes("key [redacted:api-key] and [redacted:private-key] and [redacted:token]");
        passes("API_TOKEN=[redacted:token]");
        passes("Authorization: Bearer [redacted:bearer-token]");
        passes("https://alice:[redacted:password]@example.com/");
    }

    #[test]
    fn redacting_twice_changes_nothing_more() {
        let messy = [
            "a sk-abcdefghij0123456789 b ghp_0123456789abcdefghijABCDEFGHIJ c AKIAIOSFODNN7EXAMPLE",
            "Bearer abc123DEF456ghi789jkl then https://u:pw@h/ then password=abcdefghijkl1",
            "API_KEY=sk-abcdefghij0123456789 token=eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NSJ9.dBjftJeZ4CVP",
            "-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\nsk-abcdefghij0123456789",
            "xoxb-123456789012-AbCdEfGhIj\u{e9}sk-abcdefghij0123456789",
            "sk-abcdefghij0123456789sk-abcdefghij0123456789",
            "token=abcdefghijkl token=abcdefghijkl,token=abcdefghijkl",
        ];
        for text in messy {
            let once = redact(text, &[]);
            assert!(once.count > 0, "nothing found in: {text}");
            let twice = redact(&once.text, &[]);
            assert_eq!(twice.text, once.text, "not idempotent for: {text}");
            assert_eq!(twice.count, 0);
        }
    }

    /// Fragments that border on every pattern, shuffled by a fixed generator: whatever comes
    /// out must be a fixed point.
    #[test]
    fn a_pass_over_scrambled_fragments_is_always_a_fixed_point() {
        let parts = [
            "sk-",
            "ghp_",
            "AKIA",
            "xoxb-",
            "AIza",
            "eyJ",
            ".",
            "Bearer ",
            "://",
            "user:",
            "pw@",
            "token=",
            "password: ",
            "\"",
            "'",
            " ",
            "\n",
            "-----BEGIN PRIVATE KEY-----",
            "AAAA",
            "-----END PRIVATE KEY-----",
            "0123456789abcdefghijKLMNOP",
            "[redacted:",
            "]",
            "=",
            "é",
            "/",
            "_",
            "-",
            "api_key=",
        ];
        let mut seed: u64 = 0x2545F4914F6CDD1D;
        for _ in 0..10_000 {
            let mut text = String::new();
            for _ in 0..24 {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                text.push_str(parts[(seed % parts.len() as u64) as usize]);
            }
            let once = redact(&text, &[]);
            let twice = redact(&once.text, &[]);
            assert_eq!(twice.text, once.text, "not a fixed point for: {text:?}");
        }
    }

    #[test]
    fn an_allowed_literal_is_skipped_and_its_neighbours_are_not() {
        let fixture = "sk-fixture0000000000000000";
        let allow = vec![fixture.to_string()];
        let text = format!("fixture {fixture} real sk-abcdefghij0123456789 and API_KEY={fixture}");
        let out = redact(&text, &allow);
        assert_eq!(
            out.text,
            format!("fixture {fixture} real [redacted:api-key] and API_KEY={fixture}")
        );
        assert_eq!(out.count, 1);
    }

    #[test]
    fn an_allowed_string_does_not_exempt_a_longer_secret_that_merely_contains_it() {
        let allow = vec!["sk-fixture0000000000000000".to_string()];
        let out = redact("sk-fixture0000000000000000-and-more-real-secret", &allow);
        assert_eq!(out.text, "[redacted:api-key]");
    }

    #[test]
    fn an_allowed_value_keeps_the_assignment_around_it_whole() {
        let allow = vec!["abcdef0123456789".to_string()];
        let out = redact("API_TOKEN=abcdef0123456789", &allow);
        assert_eq!(out.text, "API_TOKEN=abcdef0123456789");
        assert_eq!(out.count, 0);
    }

    #[test]
    fn the_count_is_the_number_of_secrets_replaced() {
        let out = redact("sk-abcdefghij0123456789 and AKIAIOSFODNN7EXAMPLE", &[]);
        assert_eq!(out.count, 2);
        assert_eq!(r("nothing here"), "nothing here");
    }

    /// Long runs of the characters every pattern scans over must stay linear: a tool result
    /// can be 32 KB of anything, and this runs on every one.
    #[test]
    fn pathological_runs_are_scanned_in_linear_time() {
        let started = std::time::Instant::now();
        for text in [
            "a-".repeat(100_000),
            "sk-".repeat(60_000),
            "token=".repeat(30_000),
            "[redacted:".repeat(20_000),
            "https://a:".repeat(20_000),
            "-----BEGIN PRIVATE KEY-----".repeat(5_000),
            "Bearer ".repeat(30_000),
            "a".repeat(200_000),
            "eyJ.".repeat(50_000),
            "password: x".repeat(20_000),
            "xoxb-".repeat(40_000),
        ] {
            let _ = redact(&text, &[]);
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "scanning took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn multibyte_text_around_a_secret_survives() {
        fires(
            "clé: sk-abcdefghij0123456789 — fin",
            "clé: [redacted:api-key] — fin",
        );
    }

    /// `#1940`: a secret-named assignment behind a `%XX` escape was refused because the escape's
    /// last byte is a hex digit, which `is_ident` read as part of a word — `%20token=…`,
    /// `%26api_key=…` and `%3Ftoken=…` went out in the clear. And a value carrying an RFC 3986 `~`
    /// ended at it, so a `token=abc~def…` or an OAuth `refresh_token` was missed by the floor.
    #[test]
    fn a_percent_escaped_name_and_a_value_with_a_tilde_are_still_assignments() {
        fires("%20token=abcdef0123456789", "%20token=[redacted:token]");
        fires(
            "%26api_key=abcdef0123456789",
            "%26api_key=[redacted:api_key]",
        );
        fires("%3Ftoken=abcdef0123456789", "%3Ftoken=[redacted:token]");
        fires("?token=abc~def0123456789", "?token=[redacted:token]");
        // A JSON key keeps its quotes, and the `~` stays inside the marker.
        fires(
            r#"{"api_key": "tok~1234567890"}"#,
            r#"{"api_key": "[redacted:api_key]"}"#,
        );
        // A value that *starts* with the `~` is a home-relative path, not a key.
        passes("secret_path=~/notes2024.txt");
    }

    /// `#1941`: the gap after a scheme word had to be a space, a tab or one `%20`, while
    /// `between_back` had walked a fold and every escape before the scheme since `#1786`. A header
    /// folded after `Bearer`, or spelled `Bearer%09…`/`Bearer%0a…`, kept its token in the clear.
    #[test]
    fn a_folded_or_encoded_gap_after_the_scheme_still_reaches_the_token() {
        fires(
            "Authorization: Bearer\n abcdef0123456789",
            "Authorization: Bearer\n [redacted:bearer-token]",
        );
        fires(
            "Authorization: Bearer%09abcdef0123456789",
            "Authorization: Bearer%09[redacted:bearer-token]",
        );
        fires(
            "Authorization: Bearer%0aabcdef0123456789",
            "Authorization: Bearer%0a[redacted:bearer-token]",
        );
        // No gap at all is still a phrase, not a credential.
        passes("Bearer, of this letter");
    }

    /// `#2056`: the blank between a name and its value was a space or a tab, so a pretty-printed
    /// JSON or YAML dump — the colon ending the line and the value starting the next — and a
    /// slash-escaped OAuth token both went out in the clear.
    #[test]
    fn a_value_on_the_next_line_or_with_an_escaped_slash_is_still_an_assignment() {
        fires(
            "{\n  \"api_key\":\n    \"abcdef0123456789\"\n}",
            "{\n  \"api_key\":\n    \"[redacted:api_key]\"\n}",
        );
        // YAML, folded with CRLF: the same value on the next line.
        fires(
            "password:\r\n  hunter2scout",
            "password:\r\n  [redacted:password]",
        );
        // A JSON value escapes its slashes, and `\/` is the `/` the run reaches through.
        fires(
            "{\"refresh_token\": \"1\\/0abcdef01234567\"}",
            "{\"refresh_token\": \"[redacted:token]\"}",
        );
    }

    /// `#2795`: a name and its value that survived a URL encode spell the `=` or `:` between them
    /// `%3D` or `%3A`, and `assignment` read only the literal bytes — so every generic assignment
    /// inside a percent-encoded query string or redirect parameter went out in the clear. The
    /// header's colon had been read through the escape since `#2105`; the assignment's had not.
    #[test]
    fn a_percent_encoded_assignment_separator_is_redacted() {
        fires(
            "next=%2Fcb%3Ftoken%3Dabcdef0123456789",
            "next=%2Fcb%3Ftoken%3D[redacted:token]",
        );
        fires("api_key%3Aabcdef0123456789", "api_key%3A[redacted:api_key]");
        fires("password%3Dhunter2", "password%3D[redacted:password]");
        // `%3D%3D` is a comparison spelled in an escape, exactly as `==` is spelled in bytes, so
        // nothing is redacted here — the escape must not relax the double-separator rule.
        passes("if%20a%3D%3Db%20then%20c");
    }

    /// `#2796`: `assignment` skipped the gap around its separator with the raw blank bytes only,
    /// while the header walks ([`between_forward`]/[`between_back`]) had skipped the `\n`, `\r` and
    /// `\t` a JSON string spells them with since `#2336`/`#2466`. A secret assignment serialized in
    /// a JSON body therefore read a one-byte value (`n`, `r`, `t`) and went out in the clear.
    #[test]
    fn a_json_escaped_fold_around_the_separator_is_still_an_assignment() {
        fires(
            "{\"log\": \"\\\"api_key\\\":\\n  \\\"abcdef0123456789\\\"\"}",
            "{\"log\": \"\\\"api_key\\\":\\n  \\\"[redacted:api_key]\\\"\"}",
        );
        fires(
            "{\"log\": \"password:\\r\\n  hunter2scout\"}",
            "{\"log\": \"password:\\r\\n  [redacted:password]\"}",
        );
        fires(
            "{\"log\": \"password:\\t  hunter2scout\"}",
            "{\"log\": \"password:\\t  [redacted:password]\"}",
        );
        // An escape is not a blank on its own: `\n` between the name and a non-separator still
        // leaves no assignment, so the fold must not turn `api_key\nvalue` into one.
        passes("{\"log\": \"api_key\\nx\"}");
    }

    /// `#2105`: `bearer` and `after_authorization` read a header and a token as bytes a URL encode
    /// had not touched. `Authorization%3A%20Bearer%20…` was not a header at all, and a token whose
    /// own bytes were escaped (`%2B`, `%2F`, `%3D`) ended at the `%` — the marker covered a prefix
    /// and the rest of the credential went out in the clear.
    #[test]
    fn a_percent_encoded_header_and_token_are_redacted_whole() {
        fires(
            "Authorization%3A%20Bearer%20abcdef0123456789",
            "Authorization%3A%20Bearer%20[redacted:bearer-token]",
        );
        fires(
            "Authorization: Bearer abcdef0123456789%3D%3D",
            "Authorization: Bearer [redacted:bearer-token]",
        );
        // A query value that spells the space after `=` as `%20`.
        fires("?token=%20abcdef0123456789", "?token=%20[redacted:token]");
    }

    /// `#2188`: a `%XX` escape in front of `Authorization` is a delimiter, not the last digit of a
    /// word. `%20Authorization%3A%20Bearer tok` is the same header, and the `0` above the name hid
    /// it — the token fell back onto the headerless floor, so a short or all-lowercase one went out
    /// in the clear.
    #[test]
    fn a_percent_escape_before_authorization_is_a_word_boundary() {
        fires(
            "%20Authorization%3A%20Bearer abcdefgh",
            "%20Authorization%3A%20Bearer [redacted:bearer-token]",
        );
    }

    /// `#2189`: a JSON body escapes its slashes. `bearer` stopped the token on the backslash, so
    /// `1\/0abcdef…` ended after `1`, missed the floor and left the credential in the clear, while
    /// a longer one was redacted only up to the escape. `assignment`'s password run had the same
    /// gap, so `a\/bcdef` was read as `a` and redacted nothing.
    #[test]
    fn a_slash_escaped_token_or_password_is_redacted_whole() {
        fires(
            "{\"Authorization\": \"Bearer 1\\/0abcdef01234567\"}",
            "{\"Authorization\": \"Bearer [redacted:bearer-token]\"}",
        );
        fires(
            "{\"password\": \"a\\/bcdef\"}",
            "{\"password\": \"[redacted:password]\"}",
        );
    }

    /// `#2263`: a JSON body escapes the slashes of a URL, and `url_password` required a literal
    /// `://` after the scheme — so the password of `https:\/\/alice:…@host` went out in the clear
    /// while `bearer` and `assignment` had long since been taught to step over `\/`.
    #[test]
    fn a_json_escaped_url_still_loses_only_its_password() {
        fires(
            "{\"repo\": \"https:\\/\\/alice:hunter2@example.com\\/org\\/repo.git\"}",
            "{\"repo\": \"https:\\/\\/alice:[redacted:password]@example.com\\/org\\/repo.git\"}",
        );
        // The empty-user form, with a port and a path behind the host: the escaped spelling of a
        // URL that loses its password whole without escapes.
        fires(
            "{\"dsn\": \"postgres:\\/\\/:hunter2@db.internal:5432\\/app\"}",
            "{\"dsn\": \"postgres:\\/\\/:[redacted:password]@db.internal:5432\\/app\"}",
        );
    }

    /// `#2264`: the leading-character exclusion read one byte, so a JSON body's escaped absolute
    /// path (`"\/var\/run\/…"`) was redacted where the plain spelling of the same path is kept.
    #[test]
    fn a_json_escaped_absolute_path_is_kept_like_the_plain_one() {
        passes("{\"token\": \"/var/run/secrets/serviceaccount/token\"}");
        passes("{\"token\": \"\\/var\\/run\\/secrets\\/serviceaccount\\/token\"}");
    }

    /// `#2265`: `escape_ending_at` hands back the byte a `%XX` spells, and every boundary test
    /// asked only whether an escape was there — so `%2D` (a `-`) in front of `sk-` and `%61` (an
    /// `a`) in front of `Authorization` cleared an edge and a floor a literal byte would refuse.
    #[test]
    fn an_escape_that_spells_a_word_byte_is_not_a_boundary() {
        // `%2D` is `-`, so `task%2Dsk-…` is the same glued word as `task-sk-…`: no key begins.
        passes("the task%2Dsk-abcdefghij0123456789 queue");
        // `%61` is `a`, so this reads `mauthorization` and is not a header with a relaxed floor.
        passes("m%61authorization: Bearer abcdefgh");
        // An escape that spells a delimiter is still an edge: the header and the assignment behind
        // one are read through it exactly as they are through the literal byte.
        fires(
            "%2DAuthorization%3A%20Bearer abcdefgh",
            "%2DAuthorization%3A%20Bearer [redacted:bearer-token]",
        );
        fires(
            "q%2Dapi_key=abcdef0123456789",
            "q%2Dapi_key=[redacted:api_key]",
        );
    }

    /// `#3152`: `%22` and `%27` are the quotes a URL encode leaves, and a quote ends a value
    /// (`closes_value`) — so `Authorization%3A%20Bearer%20%22abcdef0123456789%22` stopped the walk
    /// at the escape, read an empty token, and leaked the credential in the clear.
    #[test]
    fn a_percent_encoded_quote_does_not_end_the_walk_before_the_value() {
        fires(
            "Authorization%3A%20Bearer%20%22abcdef0123456789%22",
            "Authorization%3A%20Bearer%20%22[redacted:bearer-token]%22",
        );
        fires(
            "Authorization%3A%20%22Bearer%20abcdefgh%22",
            "Authorization%3A%20%22Bearer%20[redacted:bearer-token]%22",
        );
        fires(
            "api_key%3D%22abcdef0123456789%22",
            "api_key%3D%22[redacted:api_key]%22",
        );
        // A single quote is the same quote, and an unchanged control keeps the rule honest: a
        // value that is a bare word is still left alone.
        fires(
            "token=%27abcdef0123456789%27",
            "token=%27[redacted:token]%27",
        );
        passes("api_key=%22the_value%22");
    }

    /// `#3151`: `gap` knew the literal blanks only, so `api_key%20%3D%20…` never reached its
    /// separator, and the `%20` walk ran *after* `quoteless` — leaving the quote outside the value,
    /// where the run stopped on it and leaked. Both are folded into `gap` now.
    #[test]
    fn a_percent_encoded_blank_is_the_blank_it_stands_for() {
        fires(
            "token=%20%22abcdef0123456789%22",
            "token=%20%22[redacted:token]%22",
        );
        fires(
            "api_key%20%3D%20abcdef0123456789",
            "api_key%20%3D%20[redacted:api_key]",
        );
        // The unchanged control: a `%20` where a name has no separator after it is still nothing.
        passes("api_key%20is%20a%20word");
    }

    /// `#3153`: the password branch scanned raw bytes only, so `%26` — the `&` that ends a query
    /// parameter — did not stop it, and a URL-encoded query swallowed every parameter after
    /// the password into the one marker. The rule `#1533` put on the other branch applies here.
    #[test]
    fn a_percent_encoded_delimiter_ends_a_password_run() {
        fires(
            "https://example.com/?password=hunter2%26next=1",
            "https://example.com/?password=[redacted:password]%26next=1",
        );
        // The unchanged control: a `%XX` that is part of the value still is part of it — `%2F` is
        // a `/`, and a password keeps its slashes, so the whole run is the one marker.
        fires("password=hunter2%2Ftail", "password=[redacted:password]");
    }
}
