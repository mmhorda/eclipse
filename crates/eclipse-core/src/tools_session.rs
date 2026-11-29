//! The `session_search` tool: read the archive that a compiled handoff cites.
//!
//! A compaction hands back a shorter conversation and cites the rows it summarised as `[#N]`.
//! That citation is only worth printing if a ref can be followed, and before this tool it could
//! not be: `eclipse sessions show` prints a whole transcript, there was no "read around row N",
//! and the agent had no way to look anything up. So the handoff promised something the agent
//! could not do — the one thing worse than losing the middle of a conversation.
//!
//! Three shapes, matching the three ways a ref is used:
//!
//! - `around_message_id` — the window a `[#N]` names, with a few rows either side.
//! - `query` — full-text search, in this session or across all of them, returning row refs so a
//!   match can be read in context with the first shape.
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
    /// Rows either side of `around_message_id` when the caller does not say.
    default_window: usize,
}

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
        for message in messages {
            let reference = match message.seq {
                Some(seq) => format!("[#{seq}]"),
                None => "[#?]".to_string(),
            };
            let body = render_body(message, budget / 2);
            let line = format!("\n{reference} {}: {body}", role_name(message));
            if used + line.len() > budget {
                out.push_str(&format!(
                    "\n… {} more message(s) here; narrow the window or read further.",
                    messages.len()
                ));
                break;
            }
            used += line.len();
            out.push_str(&line);
        }
        out
    }
}

/// A store failure is the tool's failure, and the message is the store's own: it names the
/// session and the row, which is what the reader needs to know.
fn store_error(error: crate::error::Error) -> ToolError {
    ToolError::Failed(error.to_string())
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
    if let Some(content) = message.content.as_deref() {
        let text = crate::compact::clean(content, cap);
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
    parts.join(" ")
}

#[async_trait]
impl Tool for SessionSearchTool {
    fn name(&self) -> &str {
        "session_search"
    }

    fn description(&self) -> &str {
        "Read this conversation's archive: the rows a compaction cites as [#N], a keyword search \
over them, or the newest rows. Use it when a handoff mentions something you cannot see, or \
when the user refers to something from earlier in this session."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "around_message_id": {
                    "type": "integer",
                    "description": "Read the window a [#N] ref names (the N)."
                },
                "query": {
                    "type": "string",
                    "description": "Search the archive for these words instead."
                },
                "session": {
                    "type": "string",
                    "description": "Session to read. Defaults to the one this run is writing to."
                },
                "window": {
                    "type": "integer",
                    "description": "Rows either side of `around_message_id` (default 4)."
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum rows (default 6; a search returns at most 10 matches)."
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
            return format!("search \"{}\"", crate::compact::clean(query, 80));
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
        };
        self.call_scoped(args, &scope).await
    }

    async fn call_scoped(&self, args: Value, scope: &CallScope<'_>) -> Result<String, ToolError> {
        let named = args["session"].as_str().unwrap_or_default().trim();
        let session = if !named.is_empty() {
            named.to_string()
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
        let limit = args["limit"].as_u64().unwrap_or(6).clamp(1, 40) as usize;

        if let Some(seq) = args["around_message_id"].as_i64() {
            if seq < 0 {
                return Err(ToolError::Failed(
                    "around_message_id is a row number from a [#N] ref, so it cannot be negative"
                        .into(),
                ));
            }
            let window = args["window"]
                .as_u64()
                .map(|w| w as usize)
                .unwrap_or(self.default_window)
                .min(20);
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
            let start = centre.saturating_sub(window);
            let end = (centre + window + 1).min(total);
            let slice = &all[start..end];
            return Ok(self.render(
                slice,
                &format!(
                    "session {session}: rows {start}–{} of {} (a read of the transcript, not a summary)",
                    end - 1,
                    total
                ),
                8_000,
            ));
        }

        if let Some(query) = args["query"].as_str().map(str::trim) {
            if query.is_empty() {
                return Err(ToolError::Failed("query is empty".into()));
            }
            let hits = self
                .store
                .search(query, limit.min(10))
                .map_err(store_error)?;
            let mine: Vec<_> = hits.iter().filter(|h| h.session_id == session).collect();
            if mine.is_empty() {
                return Ok(format!(
                    "session {session}: no row matches \"{}\". {} other session(s) had matches — \
                     repeat the search with that session's id to read them.",
                    crate::compact::clean(query, 120),
                    hits.len()
                ));
            }
            let mut out = format!(
                "session {session}: {} match(es) for \"{}\" — read any one with around_message_id",
                mine.len(),
                crate::compact::clean(query, 120)
            );
            for hit in mine {
                out.push_str(&format!(
                    "\n[#{}] {}: {}",
                    hit.seq,
                    hit.role,
                    crate::compact::clean(&hit.snippet, 240)
                ));
            }
            return Ok(out);
        }

        let all = self.store.load(&session).map_err(store_error)?;
        let start = all.len().saturating_sub(limit);
        Ok(self.render(
            &all[start..],
            &format!(
                "session {session}: the newest {} of {} rows",
                all.len() - start,
                all.len()
            ),
            8_000,
        ))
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
        };
        tool.call_scoped(args, &scope).await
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

    #[tokio::test]
    async fn a_row_that_does_not_exist_is_an_error_that_names_the_size() {
        let store = fixture();
        let err = call(store, json!({"around_message_id": 99}))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("#99") && err.contains("4 rows"), "{err}");
    }

    #[tokio::test]
    async fn a_search_returns_refs_and_does_not_leak_another_session() {
        let store = fixture();
        let text = call(store.clone(), json!({"query": "reload"}))
            .await
            .unwrap();
        assert!(text.contains("match(es) for \"reload\""), "{text}");
        assert!(
            text.contains("[#3]") && text.contains("Next step is the reload"),
            "a match has to come with its row and its text: {text}"
        );
        assert!(
            !text.contains("unrelated session"),
            "a search of one session returned another's text: {text}"
        );
        // The same store, searched from the other session, finds that one's row — and says so
        // rather than pretending the words were never said.
        let other = call(
            store.clone(),
            json!({"query": "unrelated", "session": "other"}),
        )
        .await
        .unwrap();
        assert!(other.contains("unrelated session about ports"), "{other}");
        let miss = call(store, json!({"query": "unrelated"})).await.unwrap();
        assert!(
            miss.contains("no row matches") && miss.contains("other session(s) had matches"),
            "a miss in this session should say where the match is: {miss}"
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
}
