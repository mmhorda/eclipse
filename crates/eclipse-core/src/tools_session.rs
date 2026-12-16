//! The `session_search` tool: read the archive that a compiled handoff cites.
//!
//! A compaction hands back a shorter conversation and cites the rows it summarised as `[#N]`.
//! That citation is only worth printing if a ref can be followed, and before this tool it could
//! not be: `eclipse sessions show` prints a whole transcript, there was no "read around row N",
//! and the agent had no way to look anything up. So the handoff promised something the agent
//! could not do — the one thing worse than losing the middle of a conversation.
//!
//! Four shapes, matching the four ways a ref is used:
//!
//! - `around_message_id` — the window a `[#N]` names, with a few rows either side.
//! - `query` — full-text search, in this session or across all of them, returning row refs so a
//!   match can be read in context with the first shape.
//! - `before_message_id` — the page behind a row, so history can be walked backwards without a
//!   query (`#1728`).
//! - neither — the newest rows, which is what "what were we doing" means.
//!
//! The store is the agent's own archive, so this is `allow`: reading a session it is already in
//! writes nothing and reveals nothing the model was not given minutes ago.

use crate::session::SessionStore;
use crate::tools::{CallScope, Tool, ToolError};
use async_trait::async_trait;
use serde_json::{json, Value};

pub struct SessionSearchTool {
    store: SessionStore,
    /// Rows either side of `around_message_id` to start from when the caller does not say. It is
    /// a floor, not the size of the read: the budget decides the rest (`#1728`).
    default_window: usize,
}

/// What one read may spend on rows. The read shapes share it, so a page is one size whatever
/// asked for it.
const READ_BUDGET: usize = 8_000;

/// The room a heading is given when a window is sized to the budget: reserved before the rows are
/// counted, so a long heading cannot push the last row into the truncation notice.
const HEADING_ALLOWANCE: usize = 256;

impl SessionSearchTool {
    pub fn new(store: SessionStore) -> Self {
        Self {
            store,
            default_window: 4,
        }
    }

    fn render(&self, messages: &[crate::message::Message], heading: &str, budget: usize) -> String {
        let mut out = String::new();
        out.push_str(heading);
        let mut used = heading.len();
        for (index, message) in messages.iter().enumerate() {
            let reference = match message.seq {
                Some(seq) => format!("[#{seq}]"),
                None => "[#?]".to_string(),
            };
            let role = role_name(message);
            // `#421`: the notice says what was *not* rendered, not the size of the window.
            let notice = more_notice(messages.len() - index);
            // `#1779`: the sentence that explains a cut is part of the page, not a receipt stapled
            // to the end of it, so its bytes come out of the budget before the row is measured. It
            // used to be appended after `used` had reached `budget` and a capped read answered at
            // 8,066 bytes on an 8,000-byte budget — the registry then trimmed the notice itself.
            let room = budget.saturating_sub(used + notice.len());
            // 1 for the newline, then "[#N]", a space, the role and ": ".
            let prefix = reference.len() + role.len() + 4;
            // A row is rendered **whole** unless it alone is bigger than the read (`#1728`): a
            // window sized to the budget has already decided how many rows fit, so cutting the tail
            // row at whatever happens to be left elides a row that fits, and the elision then looks
            // like the end of the row rather than the end of the page. The first row is the
            // exception — one message bigger than the whole budget still has to be readable, cut to
            // fit, or a read could return a notice and nothing else (`#1778`).
            let body = render_body(message, room.saturating_sub(prefix).max(1));
            let line = format!("\n{reference} {role}: {body}");
            if index == 0 || line.len() <= room {
                used += line.len();
                out.push_str(&line);
                continue;
            }
            if used + notice.len() <= budget {
                out.push_str(&notice);
            }
            break;
        }
        out
    }

    /// A keyword search: over the whole archive when no session is named, over one when it is.
    ///
    /// The archive shape is the one that makes "what did we do earlier" answerable: it lists
    /// the sessions that matched, with ids, so the model can read around any row it likes. A
    /// named session narrows the rows and still counts the others, naming them — a note that
    /// says "3 other sessions matched" without saying which is a dead end.
    fn search(
        &self,
        query: &str,
        named: &str,
        current: &str,
        limit: usize,
        children: bool,
    ) -> Result<String, ToolError> {
        let asked = limit.clamp(1, 10);
        // `#240`: the labels come from every session, archived ones included. A hit in an
        // archived session is still a hit and still gets a name — the flag decides what the list
        // shows, not what the archive answers. Bots are in the map too (`#1728`): with `children`
        // a lane's conversation can be a hit, and it needs a name and a rank rather than a bare id.
        let listed = self.store.list_all_with_archived().map_err(store_error)?;
        let by_id: std::collections::HashMap<&str, &crate::session::SessionInfo> =
            listed.iter().map(|s| (s.id.as_str(), s)).collect();

        let mut hits = if named.is_empty() {
            self.store
                .search_with(query, asked, children)
                .map_err(store_error)?
        } else {
            self.store
                .search_in_session(query, asked, children, named)
                .map_err(store_error)?
        };
        // `#1728`: rank, do not filter — a bot's lane, a flare worker and a delegate's child write
        // into the same archive, and forty rows from one of them filled the ten the store answers
        // with, so the person's own conversation on the same topic never appeared. Rank has to be
        // decided over a page wider than the one shown, or it is a reordering of a page an
        // automation source already filled. Widen until a person's own row appears, the archive
        // runs out, or the page cap is reached — the shape `#498` gives the tool's own tail.
        if named.is_empty() {
            let mut page = asked;
            while page < DEMOTION_PAGE_CAP
                && hits.len() >= page
                && !hits.iter().any(|h| source_rank(&by_id, &h.session_id) == 0)
            {
                page = (page * 4).min(DEMOTION_PAGE_CAP);
                hits = self
                    .store
                    .search_with(query, page, children)
                    .map_err(store_error)?;
            }
        }
        let clean = crate::compact::clean(query, 120);

        let label = |id: &str| -> String {
            if !current.is_empty() && id == current {
                return "this session".to_string();
            }
            let mut out = format!("session `{id}`");
            if let Some(title) = by_id.get(id).and_then(|i| i.title.as_deref()) {
                let title = title.trim();
                if !title.is_empty() {
                    out.push_str(&format!(" \"{}\"", crate::compact::clean(title, 60)));
                }
            }
            out
        };

        // The store answers newest first, and a stable sort keeps that order inside each rank, so
        // the list is still "most recent first" per source rather than a reshuffle.
        let mut ordered: Vec<&crate::session::SearchHit> = if named.is_empty() {
            hits.iter().collect()
        } else {
            hits.iter().filter(|h| h.session_id == named).collect()
        };
        ordered.sort_by_key(|h| source_rank(&by_id, &h.session_id));

        // At most three rows from one conversation, so one chatty exchange cannot fill a list that
        // is meant to be a map of where a topic lives. The budget is the *lineage's*, not the
        // session's (`#1728`): a delegate child's rows are the parent's work and a flare run's
        // workers are one job, so a parent and the three children it started cannot each spend
        // three rows describing one conversation. Applied after the rank, so the budget cannot be
        // spent on an automation source's rows first.
        //
        // `#2175`: not for a named search. There the caller has already chosen the one
        // conversation, and the budget only hid matches the answer had read — a session with six
        // matching rows came back as "session X: 3 match(es)" with a footer telling the reader to
        // name a session they had named.
        let mut mine: Vec<&crate::session::SearchHit> = Vec::new();
        if named.is_empty() {
            let mut per_lineage: std::collections::HashMap<String, usize> = Default::default();
            for hit in ordered {
                let root = lineage_root(&by_id, &hit.session_id);
                let seen = per_lineage.entry(root).or_insert(0);
                *seen += 1;
                if *seen <= 3 {
                    mine.push(hit);
                }
            }
        } else {
            mine = ordered;
        }
        mine.truncate(asked);

        if mine.is_empty() {
            // The named search above only looked at the one session; the "who else had it"
            // note needs the archive-wide page. When that page is empty there are no matches
            // anywhere, so "no message in any session" is the truth rather than the artefact
            // of a truncated top-N.
            let global;
            let pool: &[crate::session::SearchHit] = if named.is_empty() {
                &hits
            } else {
                global = self
                    .store
                    .search_with(query, limit.clamp(1, 10), children)
                    .map_err(store_error)?;
                &global
            };
            let mut elsewhere: Vec<&str> = pool
                .iter()
                .map(|h| h.session_id.as_str())
                .filter(|id| named.is_empty() || *id != named)
                .collect();
            elsewhere.sort_unstable();
            elsewhere.dedup();
            if elsewhere.is_empty() {
                return Ok(format!(
                    "archive: no message in any session matches \"{clean}\"."
                ));
            }
            let mut names: Vec<String> = elsewhere.iter().map(|id| label(id)).collect();
            names.truncate(5);
            return Ok(format!(
                "session {named}: no message matches \"{clean}\". {} other session(s) had matches: {}. \
                 Repeat the search without `session` to see them.",
                elsewhere.len(),
                names.join(", ")
            ));
        }

        let sessions: std::collections::HashSet<&str> =
            mine.iter().map(|h| h.session_id.as_str()).collect();
        // The count is what was *read*, not what this page kept: a ranking that drops rows for a
        // reason has to say how many it read, or "3 match(es)" about a topic that matched a dozen
        // times is a wrong answer that reads like a right one (`#1728`).
        let read = hits.len();
        let mut out = if named.is_empty() {
            if mine.len() < read {
                format!(
                    "archive: {} of {read} read match(es) for \"{clean}\" in {} session(s)",
                    mine.len(),
                    sessions.len()
                )
            } else {
                format!(
                    "archive: {} match(es) for \"{clean}\" in {} session(s)",
                    mine.len(),
                    sessions.len()
                )
            }
        } else if mine.len() < read {
            // `#2175`: the named count says how many were read, the same way the archive shape
            // does, so a later page can never read as the whole answer.
            format!(
                "session {named}: {} of {read} read match(es) for \"{clean}\"",
                mine.len()
            )
        } else {
            format!("session {named}: {} match(es) for \"{clean}\"", mine.len())
        };
        for hit in &mine {
            let age = crate::session::ago_words(hit.at_ms);
            let when = if age.is_empty() {
                String::new()
            } else {
                format!(" · {age}")
            };
            out.push_str(&format!(
                "\n{} · #{}{when} {}: {}",
                label(&hit.session_id),
                hit.seq,
                crate::compact::clean(&hit.role, 12),
                crate::compact::clean(&hit.snippet, 240)
            ));
        }
        if mine.len() < read {
            // `#2175`: "name a session" is advice for the archive listing; a named search already
            // named one, so what is left to say is how to page further.
            if named.is_empty() {
                out.push_str(
                    "\n… the rest is ranked below this page: your own conversations first, three \
                     rows per conversation. Name a session to read one in full.",
                );
            } else {
                out.push_str(&format!(
                    "\n… {} more read match(es) are on a later page: ask for a higher `limit`.",
                    read - mine.len()
                ));
            }
        }
        out.push_str(
            "\nRead around any row with session_search(session=\"<id>\", around_message_id=<n>).",
        );
        Ok(out)
    }
}

/// A store failure is the tool's failure, and the message is the store's own: it names the
/// session and the row, which is what the reader needs to know.
fn store_error(error: crate::error::Error) -> ToolError {
    ToolError::Failed(error.to_string())
}

/// How far an archive search will widen its read to find one of the person's own rows before it
/// answers with what an automation source wrote (`#1728`). Bounded because a bot can write without
/// end and a search box is not the place to read a whole corpus.
const DEMOTION_PAGE_CAP: usize = 200;

/// Whether a session's rows were written by something other than the person at the keyboard
/// (`#1728`): a bot's lane, a flare worker, or the child a `delegate` call ran.
///
/// These are already `sessions.origin`, so the ranking needs no column and no flag: `bot:<name>`,
/// `flare:<run>:<n>` and `subagent:<parent>:<route>` are the three sources the store names, and
/// everything else is a conversation. A session the listing does not hold ranks as a person's — a
/// row deleted between the search and the listing is not evidence of automation.
fn is_automation(info: &crate::session::SessionInfo) -> bool {
    info.is_bot() || info.is_flare() || info.subagent().is_some()
}

/// A hit's rank in an archive listing: the person's own conversations first, then the automation's.
fn source_rank(
    by_id: &std::collections::HashMap<&str, &crate::session::SessionInfo>,
    id: &str,
) -> u8 {
    by_id
        .get(id)
        .copied()
        .map_or(0, |info| u8::from(is_automation(info)))
}

/// The conversation a session's rows belong to (`#1728`): itself for a conversation, the parent
/// that started it for a delegate child, the run for a flare worker.
///
/// This is a walk up `origin`, not a column, because there is no parent column and nothing needs
/// one. Compaction is why: a compressed middle is described into the session's own `memory` row and
/// its messages are never forked, so "a session compressed twice" is one `sessions` row already and
/// the duplicate the issue feared cannot exist. The only lineage the store holds is the `origin`
/// prefix, and walking it is the whole fact.
fn lineage_root(
    by_id: &std::collections::HashMap<&str, &crate::session::SessionInfo>,
    id: &str,
) -> String {
    let mut current = id.to_string();
    // A child of a child is a real shape — a delegate that delegates — so the walk goes up rather
    // than stopping at one level. The bound is a cycle guard: `begin_subagent` never writes one,
    // and a hand-edited row that does must not hang a search.
    for _ in 0..8 {
        let Some(info) = by_id.get(current.as_str()).copied() else {
            break;
        };
        if let Some(child) = info.subagent() {
            if child.parent == current.as_str() {
                break;
            }
            current = child.parent.to_string();
            continue;
        }
        if let Some(flare) = info.flare() {
            return format!("flare:{}", flare.run);
        }
        break;
    }
    current
}

fn role_name(message: &crate::message::Message) -> &'static str {
    match message.role {
        crate::message::Role::System => "system",
        crate::message::Role::User => "user",
        crate::message::Role::Assistant => "assistant",
        crate::message::Role::Tool => "tool",
    }
}

/// A message's text, one safe line, with tool calls named: this is a transcript read, not a
/// summary, so a call has to show up as the call it was.
fn render_body(message: &crate::message::Message, cap: usize) -> String {
    let mut parts: Vec<String> = Vec::new();
    let composed = message.text_with_pictures();
    if !composed.is_empty() {
        let text = crate::compact::clean(&composed, cap);
        if !text.is_empty() {
            parts.push(text);
        }
    }
    for call in &message.tool_calls {
        parts.push(format!(
            "→ {}({})",
            call.function.name,
            crate::compact::clean(&call.function.arguments, 200)
        ));
    }
    if parts.is_empty() {
        parts.push("(empty)".to_string());
    }
    let joined = parts.join(" ");
    // `#1778`: `clean` is a character window on the prose, not a cap on the row — the text was
    // cleaned to `cap` and then every tool call was appended after it, so a message with a dozen
    // calls grew far past the `cap` its caller had counted. The row's body is capped once, here
    // and whole, so the budget that counted it is the budget it spends.
    if joined.len() <= cap {
        return joined;
    }
    let mark = "…";
    let mut cut = cap.saturating_sub(mark.len());
    while cut > 0 && !joined.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}{mark}", &joined[..cut])
}

/// What a page says about the rows it did not show. Its length depends on the count, so it is
/// measured where it is spent rather than assumed (`#1779`).
fn more_notice(left: usize) -> String {
    format!("\n… {left} more message(s) here; narrow the window or read further.")
}

/// What one row costs a read: the ref, the role, and the body.
///
/// Measured generously — a message bigger than the read counts as the whole read — because a
/// window that underestimated a row would promise a row the render then refuses to show.
fn row_len(message: &crate::message::Message, cap: usize) -> usize {
    let reference = match message.seq {
        Some(seq) => format!("[#{seq}]").len(),
        None => "[#?]".len(),
    };
    reference + role_name(message).len() + render_body(message, cap).len() + 3
}

/// The rows a read-around shows: at least `window` either side of `centre`, then as many more as
/// `budget` can carry, older first.
///
/// `#1728`: the window was four rows either side whatever was in them, so a read around a row in a
/// quiet session came back as nine lines of `ok` and a read in a busy one came back cut in half —
/// the same eight kilobytes either way, spent on whatever the transcript happened to hold. The
/// budget is what decides now. `window` is the floor, and a caller's own `window` argument is
/// honoured exactly (see `call_scoped`), because a request for two rows either side is a request.
fn window_for_budget(
    all: &[crate::message::Message],
    centre: usize,
    window: usize,
    budget: usize,
) -> (usize, usize) {
    let rows_budget = budget.saturating_sub(HEADING_ALLOWANCE).max(1);
    let mut start = centre.saturating_sub(window);
    let mut end = (centre + window + 1).min(all.len());
    let mut used: usize = (start..end).map(|i| row_len(&all[i], rows_budget)).sum();
    loop {
        let mut grew = false;
        // Older first, then newer, so a window that grows by one row grows where a reader is
        // looking: back at what led to the row the ref named.
        if start > 0 {
            let add = row_len(&all[start - 1], rows_budget);
            if used + add <= rows_budget {
                start -= 1;
                used += add;
                grew = true;
            }
        }
        if end < all.len() {
            let add = row_len(&all[end], rows_budget);
            if used + add <= rows_budget {
                end += 1;
                used += add;
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    (start, end)
}

/// The newest `limit` rows that fit a page, walked backwards from `end`.
///
/// `#1780`: the page behind a ref and the newest-rows read took `end - limit` whatever the rows
/// weighed, rendered oldest-to-newest, and let `render` stop where the budget ran out — so the page
/// dropped the rows nearest the anchor (the newest of the slice), while its heading claimed the
/// whole slice was shown and its link pointed past the rows it had skipped. Sizing backwards means
/// the range a read names is the range it printed.
fn page_back(all: &[crate::message::Message], end: usize, limit: usize, budget: usize) -> usize {
    let rows_budget = budget.saturating_sub(HEADING_ALLOWANCE).max(1);
    let floor = end.saturating_sub(limit);
    let mut start = end;
    let mut used = 0usize;
    while start > floor {
        let add = row_len(&all[start - 1], rows_budget);
        // The row nearest the anchor is always offered: a page of nothing is not a page, and
        // `render` cuts the first row to fit (`#1778`).
        if start < end && used + add > rows_budget {
            break;
        }
        used += add;
        start -= 1;
    }
    start
}

#[async_trait]
impl Tool for SessionSearchTool {
    fn name(&self) -> &str {
        "session_search"
    }

    fn description(&self) -> &str {
        "Read the session archive: a keyword search across *every* session (or inside one, by \
naming it), the rows a compaction cites as [#N], the page of rows before a [#N] (paging \
backwards), or the newest rows. Search first when the user refers to something from earlier — \
in this session or a previous one — and read the hit with `around_message_id`."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "around_message_id": {
                    "type": "integer",
                    "description": "Read the window a [#N] ref names (the N)."
                },
                "before_message_id": {
                    "type": "integer",
                    "description": "Read the page of rows just *before* this row (the N from a [#N] ref): how to walk backwards through a session without a query. A read names the next page's N."
                },
                "query": {
                    "type": "string",
                    "description": "Search every session for these words (all of them in one message). Name `session` to search only that one."
                },
                "session": {
                    "type": "string",
                    "description": "Session to read or to narrow a search to. Defaults to the one this run is writing to for a read; a search without it covers the whole archive."
                },
                "window": {
                    "type": "integer",
                    "description": "Rows either side of `around_message_id`. Unset means at least 4, and the read grows to fill the budget; an explicit number is read exactly."
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum rows (default 6; a search returns at most 10 matches)."
                },
                "children": {
                    "type": "boolean",
                    "description": "Include child conversations in a search: a bot's own transcript, and the sessions a flare run's workers wrote. Off by default \u{2014} those are somebody else's work, and the human's discovery results do not carry them unless asked."
                }
            }
        })
    }

    fn describe_call(&self, args: &Value) -> String {
        if let Some(id) = args["around_message_id"].as_i64() {
            let session = args["session"].as_str().unwrap_or("this session");
            return format!(
                "read #{id} ±{} in {session}",
                args["window"].as_i64().unwrap_or(4)
            );
        }
        if let Some(query) = args["query"].as_str() {
            let where_ = match args["session"].as_str().filter(|s| !s.trim().is_empty()) {
                Some(session) => format!(" in {session}"),
                None => " across sessions".to_string(),
            };
            return format!("search \"{}\"{where_}", crate::compact::clean(query, 80));
        }
        if let Some(id) = args["before_message_id"].as_i64() {
            return format!(
                "read the {} rows before #{id}",
                args["limit"].as_i64().unwrap_or(6)
            );
        }
        "read the newest rows".to_string()
    }

    async fn call(&self, args: Value) -> Result<String, ToolError> {
        // No run means no current session: the caller has to name one. A scope is built here
        // rather than shared, because a tool holding a registry that holds the tool is the
        // reference cycle `CallScope` exists to avoid.
        let registry = crate::tools::ToolRegistry::new(1024);
        let run = crate::tools::RunScope::default();
        let scope = CallScope {
            approver: &crate::tools::DenyAll,
            run: &run,
            registry: &registry,
            call_id: None,
            authority: Default::default(),
        };
        self.call_scoped(args, &scope).await
    }

    async fn call_scoped(&self, args: Value, scope: &CallScope<'_>) -> Result<String, ToolError> {
        // `#1530`: `argtypes` decodes `"5"` before dispatch and leaves anything ambiguous — `5.0`,
        // `"ten"`, `123` where a string is declared — exactly as it arrived, on purpose, so the
        // tool is the one that complains. Reading those as absent is how `{"limit": "ten"}`
        // answered with six rows and `{"query": 123}` searched the wrong thing.
        let named = str_field(&args, "session")?
            .unwrap_or_default()
            .trim()
            .to_string();
        let asked = str_field(&args, "query")?.map(str::trim);
        let limit = match int_field(&args, "limit")? {
            Some(n) => n.clamp(1, 40) as usize,
            None => 6,
        };

        // A search with no session named goes over the whole archive. This is the shape that
        // makes cross-session recall reachable at all: a pointer to "other sessions" that never
        // names one is a dead end, and before this the model could only ask about a session it
        // already knew the id of.
        if let Some(query) = asked {
            if query.is_empty() {
                return Err(ToolError::Failed("query is empty".into()));
            }
            // `#1529`: the read path below refuses a session the store does not hold, and this
            // path answered "no message matches" for the same name — a fact about the archive
            // that was not a fact. A named session is checked here too.
            if !named.is_empty() && !self.store.exists(&named) {
                return Err(ToolError::Failed(format!("no such session {named:?}")));
            }
            // `#1461`: absent means `false`, and a present value that is not a boolean is refused
            // rather than read as `false` — `"children": "yes"` used to search one session's own
            // children as `false`, which is a quieter wrong answer than an error.
            let children = crate::argtypes::bool_arg(&args, "children")?;
            return self.search(query, &named, &scope.run.session, limit, children);
        }

        let session = if !named.is_empty() {
            named
        } else if !scope.run.session.is_empty() {
            scope.run.session.clone()
        } else {
            return Err(ToolError::Failed(
                "no session named and this call is not part of a session".into(),
            ));
        };
        if !self.store.exists(&session) {
            return Err(ToolError::Failed(format!("no such session {session:?}")));
        }

        if let Some(seq) = int_field(&args, "around_message_id")? {
            if seq < 0 {
                return Err(ToolError::Failed(
                    "around_message_id is a row number from a [#N] ref, so it cannot be negative"
                        .into(),
                ));
            }
            let asked = int_field(&args, "window")?;
            let all = self.store.load(&session).map_err(store_error)?;
            let total = all.len();
            let centre = all
                .iter()
                .position(|m| m.seq == Some(seq as u64))
                .ok_or_else(|| {
                    ToolError::Failed(format!(
                        "#{seq} is not a row of {session:?}; it has {} rows",
                        total
                    ))
                })?;
            let (start, end) = match asked {
                // An explicit `window` is a request, not a floor: a caller that asked for two rows
                // either side gets two, and the budget does not overrule it.
                Some(w) => {
                    let w = (w.max(0) as usize).min(20);
                    (centre.saturating_sub(w), (centre + w + 1).min(total))
                }
                None => window_for_budget(&all, centre, self.default_window, READ_BUDGET),
            };
            let slice = &all[start..end];
            return Ok(self.render(
                slice,
                &format!(
                    "session {session}: rows {start}–{} of {} (a read of the transcript, not a summary)",
                    end - 1,
                    total
                ),
                READ_BUDGET,
            ));
        }

        // `#1728`: the archive could be read around a ref and backwards from the newest rows, and
        // nothing in between, so "what came *before* that" was a scroll the model could not make
        // without already knowing a query. This is the page behind a row, and every read names
        // the next one, so history is walkable one page at a time.
        if let Some(seq) = int_field(&args, "before_message_id")? {
            if seq < 0 {
                return Err(ToolError::Failed(
                    "before_message_id is a row number from a [#N] ref, so it cannot be negative"
                        .into(),
                ));
            }
            let all = self.store.load(&session).map_err(store_error)?;
            let total = all.len();
            let end = all
                .iter()
                .position(|m| m.seq == Some(seq as u64))
                .ok_or_else(|| {
                    ToolError::Failed(format!(
                        "#{seq} is not a row of {session:?}; it has {} rows",
                        total
                    ))
                })?;
            // `#1780`: the page is sized backwards from the anchor, so the rows this read names are
            // the rows it prints and `older` points at the first one it did not.
            let start = page_back(&all, end, limit, READ_BUDGET);
            if start == end {
                // The oldest row has nothing older. That is an answer about the transcript, not a
                // failed read, and saying so stops a pager walking off the end.
                return Ok(format!(
                    "session {session}: nothing older than #{seq}; it is the first of {total} rows."
                ));
            }
            let older = if start == 0 {
                String::new()
            } else {
                match all[start].seq {
                    Some(first) => format!(
                        "; older still: session_search(session=\"{session}\", before_message_id={first})"
                    ),
                    None => String::new(),
                }
            };
            return Ok(self.render(
                &all[start..end],
                &format!(
                    "session {session}: rows {start}–{} of {total} (the {} rows before #{seq}){older}",
                    end - 1,
                    end - start
                ),
                READ_BUDGET,
            ));
        }

        let all = self.store.load(&session).map_err(store_error)?;
        let start = page_back(&all, all.len(), limit, READ_BUDGET);
        // The newest rows are where a session is left, so they are where walking back starts: the
        // page behind them is named rather than described.
        let older = match all.get(start).and_then(|m| m.seq) {
            Some(first) if start > 0 => format!(
                "; older rows: session_search(session=\"{session}\", before_message_id={first})"
            ),
            _ => String::new(),
        };
        Ok(self.render(
            &all[start..],
            &format!(
                "session {session}: the newest {} of {} rows{older}",
                all.len() - start,
                all.len()
            ),
            READ_BUDGET,
        ))
    }
}

/// A whole number the call declared as one, or the refusal that names the argument (`#1530`).
///
/// `argtypes` decodes `"5"` before dispatch and leaves anything ambiguous — `5.0`, `"ten"` — as it
/// arrived, on purpose, so the tool is the one that complains. Reading those as absent is the bug
/// this exists to prevent: `{"limit": "ten"}` used to answer with six rows rather than say it
/// could not count.
fn int_field(args: &Value, key: &str) -> Result<Option<i64>, ToolError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value.as_i64().map(Some).ok_or_else(|| {
            ToolError::InvalidArgs(format!("`{key}` is a whole number, not {value}"))
        }),
    }
}

/// A string the call declared as one, or the refusal that names the argument (`#1530`).
fn str_field<'a>(args: &'a Value, key: &str) -> Result<Option<&'a str>, ToolError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.as_str())),
        Some(other) => Err(ToolError::InvalidArgs(format!(
            "`{key}` is a string, not {other}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::Message;
    use crate::tools::{Approver, RunScope, ToolRegistry};
    use async_trait::async_trait;
    use serde_json::json;

    struct Allow;

    #[async_trait]
    impl Approver for Allow {
        async fn decide(&self, _: &crate::approvals::Pending) -> crate::approvals::Decision {
            crate::approvals::Decision::Allow
        }
    }

    fn fixture() -> SessionStore {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.keep();
        let store = SessionStore::new(path.join("sessions"));
        store
            .append("s1", &Message::user("read the config and fix the port"))
            .unwrap();
        store
            .append(
                "s1",
                &Message::assistant("The port is 8080; I will change it."),
            )
            .unwrap();
        store
            .append("s1", &Message::user("careful, don't touch the default"))
            .unwrap();
        store
            .append("s1", &Message::assistant("Noted. Next step is the reload."))
            .unwrap();
        store
            .append("other", &Message::user("an unrelated session about ports"))
            .unwrap();
        store
    }

    async fn call(store: SessionStore, args: serde_json::Value) -> Result<String, ToolError> {
        let tool = SessionSearchTool::new(store);
        let registry = ToolRegistry::new(1024);
        let run = RunScope::new("s1");
        let scope = CallScope {
            approver: &Allow,
            run: &run,
            registry: &registry,
            call_id: None,
            authority: Default::default(),
        };
        tool.call_scoped(args, &scope).await
    }

    /// `#1461`: `children` is a boolean, and a model writes `"yes"` as readily as `true`.
    /// `as_bool()` answered `None` for the string and the reader defaulted it to `false`, so the
    /// search quietly covered one session where the caller asked for the whole tree — a wrong
    /// answer that looked like a right one.
    #[tokio::test]
    async fn a_children_flag_that_is_not_a_boolean_is_refused_instead_of_read_as_false() {
        let err = call(fixture(), json!({"query": "ports", "children": "maybe"}))
            .await
            .expect_err("an unreadable boolean is a wrong argument");
        assert!(
            err.to_string().contains("`children`"),
            "the refusal names the argument: {err}"
        );
        // And the same flag written as a word runs, rather than being read as `false`.
        call(fixture(), json!({"query": "ports", "children": "yes"}))
            .await
            .expect("`yes` is `true`");
    }

    /// `#498`: a search that runs inside a session writes a call row and an answer row into the
    /// session it is searching, so the next search found the previous one first — four turns in a
    /// row on one real session, each showing the caller its own tail.
    #[tokio::test]
    async fn a_search_never_returns_the_search_that_made_it() {
        let store = fixture();
        let search_call = crate::message::ToolCall {
            id: "call-1".to_string(),
            kind: "function".to_string(),
            function: crate::message::FunctionCall {
                name: "session_search".to_string(),
                arguments: "{\"query\":\"avatar_small\"}".to_string(),
            },
        };
        store
            .append(
                "s1",
                &Message::assistant_tool_calls(None, vec![search_call]),
            )
            .unwrap();
        store
            .append(
                "s1",
                &Message::tool_result("call-1", "archive: 0 match(es) for \"avatar_small\""),
            )
            .unwrap();
        // The fact the model was actually looking for, said by the user earlier in the session.
        store
            .append("s1", &Message::user("the avatar_small file lives here"))
            .unwrap();

        let out = call(store, json!({"query": "avatar_small"})).await.unwrap();
        assert!(
            out.contains("the avatar_small file lives here"),
            "the user's own words are still a hit: {out}"
        );
        assert_eq!(
            out.matches("match(es)").count(),
            1,
            "the user's row is the only match: {out}"
        );
        assert!(
            !out.contains("assistant:"),
            "neither the call nor its answer is listed: {out}"
        );
    }

    /// `#421`: the notice said `messages.len()`, the size of the whole window, so a reader that had
    /// already been shown four of six was told six were left — and a model decides whether to read
    /// further from exactly that number. What is left is what was not rendered.
    #[test]
    fn the_truncation_notice_counts_what_is_left_not_the_whole_window() {
        let tool = SessionSearchTool::new(fixture());
        let messages: Vec<Message> = (0..6)
            .map(|i| Message::user(format!("row {i} {}", "x".repeat(24))))
            .collect();
        // Small enough that the budget runs out part-way through, which is the only case where the
        // notice exists at all.
        let out = tool.render(&messages, "window:", 120);
        let shown = out.matches("[#").count();
        let rest = out
            .split("… ")
            .nth(1)
            .and_then(|tail| tail.split(' ').next())
            .and_then(|n| n.parse::<usize>().ok())
            .unwrap_or_else(|| panic!("no truncation notice in {out:?}"));
        assert!(
            shown > 0 && shown < messages.len(),
            "the test needs a partial window; shown {shown} of {}",
            messages.len()
        );
        assert_eq!(
            rest,
            messages.len() - shown,
            "the notice counts the remainder, not the window's size: {out:?}"
        );
    }

    /// `#1778`: one message bigger than the whole read was dropped for a notice and nothing else —
    /// the opposite of what the comment above `render` promised. The first row is cut to fit now, and
    /// the row's own bytes are capped once, tool calls included, so the budget that counted it is
    /// the budget it spends.
    #[test]
    fn a_first_row_bigger_than_the_read_is_cut_to_fit_rather_than_dropped() {
        let tool = SessionSearchTool::new(fixture());
        let messages = vec![Message::user("z".repeat(2_000))];
        let out = tool.render(&messages, "window:", 400);
        assert!(
            out.contains("[#?] user: z"),
            "the row itself is shown, cut: {out:?}"
        );
        assert!(
            out.len() <= 400,
            "{} bytes for a 400-byte read: {out:?}",
            out.len()
        );
        assert!(
            !out.contains("more message(s)"),
            "a read of one row cannot be told rows are left: {out:?}"
        );
    }

    /// `#1779`: the truncation notice was appended after `used` had reached the budget, so a capped
    /// read answered over its own ceiling and it was the registry that trimmed the sentence — the
    /// caller got a cut-off notice where the reason should be.
    #[test]
    fn the_truncation_notice_is_counted_in_the_read_it_ends() {
        let tool = SessionSearchTool::new(fixture());
        let messages: Vec<Message> = (0..8)
            .map(|i| Message::user(format!("row {i} {}", "x".repeat(40))))
            .collect();
        for budget in [120usize, 137, 200, 300] {
            let out = tool.render(&messages, "window:", budget);
            assert!(
                out.contains("more message(s)"),
                "a partial read says so at {budget}: {out:?}"
            );
            assert!(
                out.len() <= budget,
                "{} bytes for a {budget}-byte read: {out:?}",
                out.len()
            );
        }
    }

    /// `#1780`: the page behind a ref was sliced by row count and rendered oldest first, so a wordy
    /// page dropped the rows nearest the anchor while its heading claimed the whole slice — and its
    /// `older` link walked past rows it had never printed. The range a read names is the range it
    /// printed now.
    #[tokio::test]
    async fn a_page_behind_a_row_ends_at_the_rows_it_names() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.keep().join("sessions"));
        for i in 0..30 {
            store
                .append(
                    "wordy",
                    &Message::user(format!("row {i} {}", "x".repeat(600))),
                )
                .unwrap();
        }
        let text = call(
            store,
            json!({"session": "wordy", "before_message_id": 20, "limit": 30}),
        )
        .await
        .unwrap();
        let heading = text.lines().next().unwrap().to_string();
        let rest = heading.split("rows ").nth(1).unwrap();
        let mut parts = rest.split('–');
        let start: usize = parts.next().unwrap().trim().parse().unwrap();
        let end: usize = parts
            .next()
            .unwrap()
            .split(' ')
            .next()
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(
            end, 19,
            "the page ends at the row before the anchor: {heading}"
        );
        assert!(
            text.contains(&format!("[#{end}]")),
            "the last row the heading names is printed: {text}"
        );
        assert!(
            text.contains(&format!("[#{start}]")),
            "the first row the heading names is printed: {text}"
        );
        assert!(
            heading.contains(&format!("before_message_id={start}")),
            "`older` points at the first row this page did not print: {heading}"
        );
    }

    /// The whole reason the tool exists: a ref printed by a handoff has to read back.
    #[tokio::test]
    async fn a_ref_from_a_handoff_reads_the_row_it_names() {
        let store = fixture();
        let text = call(store, json!({"around_message_id": 1})).await.unwrap();
        assert!(text.contains("[#1] assistant: The port is 8080"), "{text}");
        assert!(
            text.contains("[#0] user: read the config"),
            "the window shows what led to it: {text}"
        );
    }

    /// `#1728`: the window was four rows either side whatever was in them — a read around a row in
    /// a quiet session was nine lines of `ok`, and the same eight kilobytes were spent on it. The
    /// read now fills the budget, and an explicit `window` still means exactly what it says.
    #[tokio::test]
    async fn a_read_around_a_row_fetches_more_rows_when_the_rows_are_small() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.keep();
        let store = SessionStore::new(path.join("sessions"));
        for i in 0..40 {
            store
                .append("quiet", &Message::user(format!("ok {i}")))
                .unwrap();
        }
        let text = call(
            store.clone(),
            json!({"session": "quiet", "around_message_id": 20}),
        )
        .await
        .unwrap();
        let rows = text.matches("[#").count();
        assert!(
            rows > 9,
            "the budget is what was left unspent, not the window: {rows} rows in {text}"
        );
        assert!(
            text.contains("[#0]"),
            "cheap rows reach the top of the session: {text}"
        );

        let text = call(
            store,
            json!({"session": "quiet", "around_message_id": 20, "window": 2}),
        )
        .await
        .unwrap();
        assert_eq!(
            text.matches("[#").count(),
            5,
            "an explicit window is a request, not a hint: {text}"
        );
    }

    #[tokio::test]
    async fn a_row_that_does_not_exist_is_an_error_that_names_the_size() {
        let store = fixture();
        let err = call(store, json!({"around_message_id": 99}))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("#99") && err.contains("4 rows"), "{err}");
    }

    /// A search with no session named goes over the whole archive and names every session it
    /// found — that is what makes "what did we do earlier" reachable; a hit it will not name
    /// is a hit the model cannot follow.
    #[tokio::test]
    async fn a_search_without_a_session_covers_the_archive_and_names_where_it_matched() {
        let store = fixture();

        let text = call(store.clone(), json!({ "query": "unrelated" }))
            .await
            .unwrap();
        assert!(
            text.contains("archive: 1 match(es) for \"unrelated\" in 1 session(s)"),
            "{text}"
        );
        assert!(
            text.contains("session `other`"),
            "the session is named: {text}"
        );
        assert!(
            text.contains("an unrelated session about ports"),
            "and comes with its text: {text}"
        );

        // A hit in the session being written says so rather than pretending it is history.
        let mine = call(store, json!({ "query": "reload" })).await.unwrap();
        assert!(mine.contains("this session"), "{mine}");
        assert!(
            mine.contains("#3") && mine.contains("Next step is the reload"),
            "a match has to come with its row and its text: {mine}"
        );
        assert!(
            mine.contains("session_search(session="),
            "and with the way to read around it: {mine}"
        );
    }

    /// Narrowing to one session still names the others: "3 other sessions matched" without
    /// saying which was a dead end before this.
    #[tokio::test]
    async fn a_search_named_to_one_session_still_says_which_others_matched() {
        let store = fixture();
        let miss = call(
            store.clone(),
            json!({ "query": "unrelated", "session": "s1" }),
        )
        .await
        .unwrap();
        assert!(miss.contains("no message matches"), "{miss}");
        assert!(
            miss.contains("1 other session(s) had matches") && miss.contains("session `other`"),
            "{miss}"
        );

        // Named, it answers from that session only.
        let there = call(store, json!({ "query": "unrelated", "session": "other" }))
            .await
            .unwrap();
        assert!(
            there.contains("session other: 1 match(es)") && there.contains("about ports"),
            "{there}"
        );
        assert!(!there.contains("this session"), "{there}");
    }

    /// `#1728`: a delegate's child writes into the same archive, and twelve fresh rows from it held
    /// every slot the store answered with, so the person's own conversation on the same word never
    /// appeared. Rank, do not filter: the automation hit stays findable, it just ranks below.
    #[tokio::test]
    async fn an_automation_source_cannot_fill_the_page_ahead_of_the_person_own_sessions() {
        let store = fixture();
        // The person's row is the older one, so recency alone would never reach it.
        store
            .append("other", &Message::user("the needle is in the human's room"))
            .unwrap();
        store.begin_subagent("child", "s1", "worker").unwrap();
        for i in 0..12 {
            store
                .append(
                    "child",
                    &Message::user(format!("needle from the child {i}")),
                )
                .unwrap();
        }

        let text = call(store, json!({"query": "needle", "limit": 3}))
            .await
            .unwrap();
        let first = text
            .lines()
            .find(|line| line.contains(" · #"))
            .unwrap_or_else(|| panic!("no rows in {text}"));
        assert!(
            first.contains("session `other`"),
            "the person's own hit ranks first whatever the clock says: {text}"
        );
        assert!(
            text.contains("read match(es)"),
            "the count says how much was read, not how much was kept: {text}"
        );
        assert!(
            text.contains("the rest is ranked below this page"),
            "a ranking the reader cannot see is a list that looks complete: {text}"
        );
    }

    /// `#1728`: a delegate child's rows are the parent's work, so a parent and the children it
    /// started cannot each spend three rows of a list describing one conversation. Compaction
    /// cannot produce the duplicate the issue feared — it describes a middle into the session's own
    /// `memory` row and never forks — so the lineage that needs deduping is `origin`.
    #[tokio::test]
    async fn a_parent_and_the_children_it_delegated_share_one_budget_in_the_archive_list() {
        let store = fixture();
        for i in 0..6 {
            store
                .append("s1", &Message::user(format!("wombat note {i}")))
                .unwrap();
        }
        store.begin_subagent("kid", "s1", "worker").unwrap();
        for i in 0..6 {
            store
                .append("kid", &Message::user(format!("wombat from the child {i}")))
                .unwrap();
        }

        let text = call(store, json!({"query": "wombat", "limit": 10}))
            .await
            .unwrap();
        assert_eq!(
            text.matches(" · #").count(),
            3,
            "one conversation gets one budget of three rows: {text}"
        );
        assert!(
            !text.contains("from the child"),
            "the budget is the parent's own rows, which are the conversation: {text}"
        );
        assert!(
            text.contains("read match(es)"),
            "and the count says how many were read, not how many were kept: {text}"
        );
    }

    #[tokio::test]
    async fn a_named_search_lists_every_row_it_read_of_that_session() {
        let store = fixture();
        for i in 0..6 {
            store
                .append("s1", &Message::user(format!("wombat note {i}")))
                .unwrap();
        }
        let text = call(
            store,
            json!({"query": "wombat", "session": "s1", "limit": 10}),
        )
        .await
        .unwrap();
        assert_eq!(
            text.matches(" · #").count(),
            6,
            "every matching row of the named session is listed: {text}"
        );
        assert!(
            text.starts_with("session s1: 6 match(es)"),
            "the count is what was read, not what a lineage budget kept: {text}"
        );
        assert!(
            !text.contains("Name a session"),
            "the session is already named, so there is nothing to name: {text}"
        );
    }

    #[tokio::test]
    async fn with_neither_a_ref_nor_a_query_it_reads_the_newest_rows() {
        let store = fixture();
        let text = call(store, json!({"limit": 2})).await.unwrap();
        assert!(text.contains("the newest 2 of 4 rows"), "{text}");
        assert!(text.contains("Next step is the reload"), "{text}");
        assert!(
            !text.contains("read the config"),
            "the oldest row is not the newest: {text}"
        );
    }

    /// `#1728`: the archive could be read around a ref and backwards from the newest rows, and
    /// nothing in between — so "what came before that" was a scroll the model could not make
    /// without knowing a query in advance. Every read now names the page behind it.
    #[tokio::test]
    async fn paging_backwards_from_a_row_reads_the_rows_just_before_it() {
        let store = fixture();
        let text = call(store.clone(), json!({"limit": 2, "before_message_id": 3}))
            .await
            .unwrap();
        assert!(text.contains("[#2] user: careful"), "{text}");
        assert!(
            text.contains("[#1] assistant: The port is 8080"),
            "the rows are the ones before the row named: {text}"
        );
        assert!(
            !text.contains("[#3]"),
            "the row the page was asked from is not re-read: {text}"
        );
        assert!(
            text.contains("before_message_id=1"),
            "the next page is named, so history can be walked: {text}"
        );

        // The oldest row has nothing older: an answer about the transcript, not a failed read.
        let text = call(store.clone(), json!({"limit": 2, "before_message_id": 0}))
            .await
            .unwrap();
        assert!(text.contains("nothing older than #0"), "{text}");

        // And a page that reaches the top does not offer a page above it.
        let text = call(store.clone(), json!({"limit": 4, "before_message_id": 3}))
            .await
            .unwrap();
        assert!(!text.contains("older still"), "{text}");

        // The newest rows are where walking back starts, and they name the page behind them.
        let text = call(store, json!({"limit": 2})).await.unwrap();
        assert!(
            text.contains("before_message_id=2"),
            "the way back is named on the newest rows too: {text}"
        );
    }

    #[tokio::test]
    async fn the_session_defaults_to_the_run_and_must_be_named_without_one() {
        let store = fixture();
        // A scope with no session: the caller has to say which session it means.
        let tool = SessionSearchTool::new(store.clone());
        let registry = ToolRegistry::new(1024);
        let run = RunScope::default();
        let scope = CallScope {
            approver: &Allow,
            run: &run,
            registry: &registry,
            call_id: None,
            authority: Default::default(),
        };
        let err = tool
            .call_scoped(json!({"limit": 1}), &scope)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("not part of a session"), "{err}");
        // And a session that is not there is named, not silently empty.
        let err = call(store, json!({"session": "nope", "limit": 1}))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("no such session"), "{err}");
    }

    #[tokio::test]
    async fn a_tool_call_in_the_window_shows_up_as_the_call_it_was() {
        let store = fixture();
        let call_struct = crate::message::ToolCall {
            id: "c1".to_string(),
            kind: "function".to_string(),
            function: crate::message::FunctionCall {
                name: "read_file".to_string(),
                arguments: "{\"path\":\"/etc/eclipse/config.toml\"}".to_string(),
            },
        };
        store
            .append(
                "s1",
                &Message::assistant_tool_calls(None, vec![call_struct]),
            )
            .unwrap();
        let text = call(store, json!({"limit": 1})).await.unwrap();
        assert!(text.contains("→ read_file("), "{text}");
        assert!(text.contains("/etc/eclipse/config.toml"), "{text}");
    }
    /// `#781`: a named search must be answered from the named session, not from a global
    /// top-10 filtered afterwards — otherwise a chatty neighbour fills the page and the
    /// named session hit is reported missing.
    #[tokio::test]
    async fn a_named_session_search_sees_past_a_busier_session() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.keep();
        let store = SessionStore::new(path.join("sessions"));
        store
            .append("quiet", &Message::user("the needle is in the quiet room"))
            .unwrap();
        // The quiet hit must fall outside a global top-10 for the word to fill it.
        std::thread::sleep(std::time::Duration::from_millis(20));
        for i in 0..12 {
            store
                .append("loud", &Message::user(format!("needle number {i}")))
                .unwrap();
        }
        let text = call(store, json!({ "query": "needle", "session": "quiet" }))
            .await
            .unwrap();
        assert!(
            text.contains("session quiet: 1 match(es)"),
            "the named session hit is found: {text}"
        );
        assert!(text.contains("quiet room"), "{text}");
    }

    /// `#781`: with the named session holding nothing, the answer still names the
    /// sessions that did match — it must not pretend the archive is empty.
    #[tokio::test]
    async fn a_named_session_with_no_hit_still_names_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.keep();
        let store = SessionStore::new(path.join("sessions"));
        store
            .append("quiet", &Message::user("nothing alike here"))
            .unwrap();
        store
            .append("loud", &Message::user("needle needle needle"))
            .unwrap();
        let text = call(store, json!({ "query": "needle", "session": "quiet" }))
            .await
            .unwrap();
        assert!(text.contains("no message matches"), "{text}");
        assert!(
            text.contains("loud"),
            "the session that did match is named: {text}"
        );
    }

    /// `#1529`: the `exists` check sat on the read path only, so a search that named a session
    /// the store does not hold answered "no message matches" and listed other sessions — a wrong
    /// answer that reads like a right one, where the same call without `query` says
    /// `no such session`.
    #[tokio::test]
    async fn a_search_in_a_session_that_does_not_exist_says_so() {
        let err = call(
            fixture(),
            json!({ "query": "ports", "session": "nonexistent" }),
        )
        .await
        .expect_err("an unknown session is not a session with no matches");
        assert!(
            err.to_string().contains("no such session"),
            "the refusal names the missing session: {err}"
        );
        assert!(err.to_string().contains("nonexistent"), "{err}");
    }

    /// `#1530`: `argtypes` leaves a value it cannot decode alone *for the tool to refuse*, and
    /// this tool read every one of them as absent — `{"limit": "ten"}` answered with six rows,
    /// `{"query": 123}` searched the current session instead of the archive, `{"window": "wide"}`
    /// narrowed to the default — each a quieter wrong answer than an error.
    #[tokio::test]
    async fn an_argument_of_the_wrong_type_is_refused_instead_of_read_as_absent() {
        let cases = [
            (json!({ "query": "ports", "limit": "ten" }), "limit"),
            (json!({ "query": "ports", "limit": 10.5 }), "limit"),
            (json!({ "query": 123 }), "query"),
            (json!({ "around_message_id": "five" }), "around_message_id"),
            (json!({ "around_message_id": 5.0 }), "around_message_id"),
            (
                json!({ "around_message_id": 2, "window": "wide" }),
                "window",
            ),
            (json!({ "session": 7 }), "session"),
        ];
        for (args, field) in cases {
            let err = call(fixture(), args.clone())
                .await
                .expect_err("a wrong-typed argument is a wrong argument");
            assert!(
                err.to_string().contains(&format!("`{field}`")),
                "{args} is refused by name: {err}"
            );
        }
        // The correctly-typed call still runs.
        let ok = call(fixture(), json!({ "query": "ports", "limit": 3 }))
            .await
            .expect("a whole number is still a limit");
        assert!(ok.contains("ports"), "{ok}");
    }
}
