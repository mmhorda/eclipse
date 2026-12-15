//! Server-sent-events parsing and assembly of streamed chat-completion chunks.
//!
//! Pure and synchronous: bytes go in, events and a final [`Message`] come out, so the
//! parsing is testable without any network.

use crate::error::{Error, ProviderFailure, Result};
use crate::message::{FunctionCall, Message, ToolCall};
use serde_json::Value;
use std::collections::BTreeMap;

/// One piece of a reply as it arrives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Delta {
    /// Assistant text.
    Text(String),
    /// Reasoning/thinking text emitted by a backend that streams it.
    Reasoning(String),
    /// A fragment of a tool call's JSON arguments, tagged with its call index.
    ToolCallArgs { index: u64, json: String },
}

/// Receives each piece of the reply as it arrives.
pub type DeltaFn<'a> = &'a (dyn Fn(Delta) + Send + Sync);

/// The most one line of a stream may hold before it is refused, and the most one reply may
/// assemble from its deltas (`#1423`).
///
/// A server is free to send bytes with no `\n` in them, or one line per byte: the caller counts
/// what arrived and compares it to nothing, and the idle timeout never fires while bytes keep
/// coming, so the heap grows to the size of the stream and the process is OOM-killed mid-turn,
/// losing the session. The stdio transport already refuses a line this long (`#568`, `mcp.rs`'s
/// `MAX_LINE`); this is the same figure, for the same reason, on the SSE path.
///
/// It is also the ceiling on one *event*, not only on one line (`#1541`): a server that keeps
/// sending `data:` lines and never the blank line that ends the event would otherwise hold every
/// byte of them in the parser until the process died.
pub const MAX_STREAM_BYTES: usize = 8 * 1024 * 1024;

/// Incremental SSE decoder. Feed it raw bytes in arbitrary chunks (a chunk may end in
/// the middle of a line or of a UTF-8 character); it returns each completed event's
/// `data` payload.
#[derive(Default)]
pub struct SseParser {
    buf: Vec<u8>,
    data: Vec<String>,
    /// Bytes held in `data`, across its lines: the ceiling is on the event, not on one line.
    data_bytes: usize,
    /// The line being skipped right now because it went over [`MAX_STREAM_BYTES`].
    skipping: bool,
    /// The event being discarded right now: it went over [`MAX_STREAM_BYTES`], or one of its
    /// lines did (`#2117`).
    ///
    /// `#1541`: the ceiling above bounds one *line*, and a server that never sends a blank line is
    /// free to keep `data:` lines coming — each under the ceiling, all of them accumulating in
    /// `data`, and `StreamAccumulator` never sees an event because an event is what a blank line
    /// delimits. The overflow is refused as a whole event and the parser resynchronises on the
    /// next blank line, so a half-read event is never handed to the accumulator.
    dropping: bool,
    /// A line was refused at some point; see [`SseParser::truncated`].
    refused: bool,
}

impl SseParser {
    pub fn push(&mut self, bytes: &[u8]) -> Vec<String> {
        let mut events = Vec::new();
        let mut rest = bytes;
        loop {
            if self.skipping {
                // Resynchronise on the next newline: the refused line is gone, whole.
                match rest.iter().position(|b| *b == b'\n') {
                    Some(nl) => {
                        rest = &rest[nl + 1..];
                        self.skipping = false;
                    }
                    None => return events,
                }
            }
            let Some(nl) = rest.iter().position(|b| *b == b'\n') else {
                // Still no newline: this is the tail of the line being read, and it may not grow
                // past the ceiling. A refused tail is dropped rather than kept.
                if self.buf.len() + rest.len() > MAX_STREAM_BYTES {
                    self.buf = Vec::new();
                    self.skipping = true;
                    self.refuse_line();
                } else {
                    self.buf.extend_from_slice(rest);
                }
                return events;
            };
            let mut line = std::mem::take(&mut self.buf);
            let (bytes, tail) = rest.split_at(nl);
            rest = &tail[1..];
            if line.len() + bytes.len() > MAX_STREAM_BYTES {
                self.refuse_line();
                continue;
            }
            line.extend_from_slice(bytes);
            self.line(&line, &mut events);
        }
    }

    /// Whether a line was refused for exceeding [`MAX_STREAM_BYTES`]. What assembled is then not
    /// the reply the server sent, so a caller must refuse it rather than report a short one.
    pub fn truncated(&self) -> bool {
        self.refused
    }

    /// Refuse a line that went over [`MAX_STREAM_BYTES`], and with it the event it was part of.
    ///
    /// `#2117`: the ceiling above was applied to the line alone, so a refused line in the middle
    /// of an event left the `data:` lines already read in place — and the blank line that followed
    /// handed that truncated event to the accumulator, which passed its deltas on before any
    /// caller could read [`Self::truncated`]. Clearing `data` and marking the drop is what makes
    /// the promise above true: a half-read event is never handed over.
    fn refuse_line(&mut self) {
        self.refused = true;
        if !self.data.is_empty() {
            self.data.clear();
            self.data_bytes = 0;
            self.dropping = true;
        }
    }

    /// How many bytes of an unfinished line the parser is holding — never more than
    /// [`MAX_STREAM_BYTES`].
    pub fn buffered(&self) -> usize {
        self.buf.len()
    }

    /// Flush at end of stream: a final line or event that lacks its terminating newline
    /// is still delivered (an incomplete JSON payload is rejected later by the caller).
    pub fn finish(&mut self) -> Vec<String> {
        let mut events = Vec::new();
        if !self.buf.is_empty() {
            let rest = std::mem::take(&mut self.buf);
            self.line(&rest, &mut events);
        }
        self.line(b"", &mut events);
        events
    }

    fn line(&mut self, raw: &[u8], events: &mut Vec<String>) {
        let line = raw.strip_suffix(b"\r").unwrap_or(raw);
        if line.is_empty() {
            // The event boundary: whatever was accumulating is one event. A refused one is
            // dropped here rather than delivered half-read (`#1541`), and the parser is ready for
            // the next event either way.
            let dropping = std::mem::take(&mut self.dropping);
            if !self.data.is_empty() {
                let joined = self.data.join("\n");
                self.data.clear();
                self.data_bytes = 0;
                if !dropping {
                    events.push(joined);
                }
            }
            return;
        }
        if line[0] == b':' {
            return;
        }
        let (field, value) = match line.iter().position(|b| *b == b':') {
            Some(i) => (&line[..i], &line[i + 1..]),
            None => (line, &b""[..]),
        };
        if field == b"data" {
            if self.dropping {
                // The event is already refused; nothing else in it is worth holding.
                return;
            }
            let value = value.strip_prefix(b" ").unwrap_or(value);
            // `#1541`: the ceiling is on the event, not on one line. A server that never sends
            // its blank line grows this accumulator until the process dies, and every individual
            // line it sends is under the per-line check in `push`.
            //
            // `#1949`: the count includes the line's own overhead, not only its payload. An empty
            // `data:` line adds no payload but does add a `String` to `data`, so a server
            // repeating them grew the accumulator with `data_bytes` stuck at 0 — the ceiling never
            // fired. `size_of::<String>()` is what each entry costs before its bytes are counted.
            let cost = value.len() + std::mem::size_of::<String>();
            if self.data_bytes + cost > MAX_STREAM_BYTES {
                self.data.clear();
                self.data_bytes = 0;
                self.dropping = true;
                self.refused = true;
                return;
            }
            self.data_bytes += cost;
            self.data.push(String::from_utf8_lossy(value).into_owned());
        }
    }
}

#[derive(Default)]
struct PartialCall {
    id: String,
    name: String,
    arguments: String,
}

/// The failure a reply over [`MAX_STREAM_BYTES`] becomes (`#1423`): a truncated stream, on the
/// same terms as a connection that dropped — retryable, and never a finished reply.
fn over_the_ceiling(assembled: &str) -> Error {
    Error::Provider(ProviderFailure::Truncated {
        message: format!(
            "the reply went over the {} MiB a stream may assemble and was refused",
            MAX_STREAM_BYTES / (1024 * 1024)
        ),
        streamed_chars: assembled.chars().count(),
    })
}

/// Folds `chat.completion.chunk` payloads into one assistant message.
#[derive(Default)]
pub struct StreamAccumulator {
    content: String,
    reasoning: String,
    finish_reason: Option<String>,
    calls: BTreeMap<u64, PartialCall>,
    /// Where the server's own tool-call `index` last landed.
    ///
    /// `#2116`: a server that reuses one wire index for a second call relocates that call to a
    /// free slot, and the fragments after it carry no `id` at all — so the wire index is the only
    /// thing that ties them to the relocated call. Without this map they followed the index to
    /// the *first* call and were appended to its arguments.
    wire: BTreeMap<u64, u64>,
    finished: bool,
    /// Whatever the stream said about cost: a trailing `usage` chunk (OpenAI) and/or
    /// `timings` (llama.cpp). Kept as a body so [`crate::usage::TurnUsage`] parses it the
    /// same way it parses a non-streaming reply.
    usage: Value,
}

impl StreamAccumulator {
    /// Handle one SSE `data` payload, reporting any text through `on_delta`.
    pub fn push_event(&mut self, data: &str, on_delta: DeltaFn<'_>) -> Result<()> {
        let data = data.trim();
        if data.is_empty() {
            return Ok(());
        }
        if data == "[DONE]" {
            self.finished = true;
            return Ok(());
        }
        let chunk: Value = serde_json::from_str(data).map_err(|e| {
            Error::Provider(ProviderFailure::Response {
                message: format!("malformed stream chunk: {e}"),
                body: Some(data.chars().take(300).collect()),
            })
        })?;
        if let Some(err) = chunk.get("error").filter(|e| !e.is_null()) {
            // A server that reports trouble inside the stream instead of with a status.
            return Err(Error::Provider(ProviderFailure::Response {
                message: format!("the server reported an error mid-stream: {err}"),
                body: Some(data.chars().take(300).collect()),
            }));
        }
        // Cost lands on chunks that carry no text at all — usually the last one.
        for key in ["usage", "timings"] {
            if let Some(v) = chunk.get(key).filter(|v| !v.is_null()) {
                self.usage[key] = v.clone();
            }
        }
        let Some(choice) = chunk.pointer("/choices/0") else {
            return Ok(()); // e.g. a trailing usage-only chunk
        };
        if let Some(text) = choice
            .pointer("/delta/content")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
        {
            if self.content.len() + text.len() > MAX_STREAM_BYTES {
                return Err(over_the_ceiling(&self.content));
            }
            self.content.push_str(text);
            on_delta(Delta::Text(text.to_string()));
        }
        if let Some(reasoning) = choice
            .pointer("/delta/reasoning_content")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
        {
            if self.reasoning.len() + reasoning.len() > MAX_STREAM_BYTES {
                return Err(over_the_ceiling(&self.reasoning));
            }
            self.reasoning.push_str(reasoning);
            on_delta(Delta::Reasoning(reasoning.to_string()));
        }
        if let Some(calls) = choice
            .pointer("/delta/tool_calls")
            .and_then(Value::as_array)
        {
            for call in calls {
                self.push_tool_call(call, on_delta)?;
            }
        }
        if let Some(f) = choice
            .get("finish_reason")
            .and_then(Value::as_str)
            .filter(|f| !f.is_empty())
        {
            self.finish_reason = Some(f.to_string());
            self.finished = true;
        }
        Ok(())
    }

    fn push_tool_call(&mut self, call: &Value, on_delta: DeltaFn<'_>) -> Result<()> {
        let id = call.get("id").and_then(Value::as_str).unwrap_or("");
        // Some servers omit `index`; a fresh id then starts a new call and anything
        // else continues the latest one.
        let wire = match call.get("index").and_then(Value::as_u64) {
            Some(i) => i,
            None => match self.calls.keys().next_back() {
                Some(last) if id.is_empty() => *last,
                Some(last) => last + 1,
                None => 0,
            },
        };
        // A reused index carrying a different id is a different call, not a fragment of the
        // call already at that index: merging them would concatenate two JSON argument
        // strings into one unparseable argument set (#770). Where the call was relocated to is
        // remembered, so the `id`-less fragments that follow it land on the same call (`#2116`).
        let mut index = self.wire.get(&wire).copied().unwrap_or(wire);
        if !id.is_empty() {
            let elsewhere = self
                .calls
                .get(&index)
                .is_some_and(|entry| !entry.id.is_empty() && entry.id != id);
            if elsewhere {
                // An id this stream has already seen keeps its own call, wherever it was put;
                // only a genuinely new one takes a free slot and becomes what the wire index
                // means from here on.
                let known = self
                    .calls
                    .iter()
                    .find(|(_, entry)| entry.id == id)
                    .map(|(slot, _)| *slot);
                index = match known {
                    Some(slot) => slot,
                    None => {
                        let free = (0u64..)
                            .find(|i| !self.calls.contains_key(i))
                            .expect("a free u64 slot always exists");
                        self.wire.insert(wire, free);
                        free
                    }
                };
            }
        }
        let entry = self.calls.entry(index).or_default();
        if entry.id.is_empty() {
            entry.id = id.to_string();
        }
        if let Some(name) = call.pointer("/function/name").and_then(Value::as_str) {
            if entry.name.is_empty() {
                entry.name = name.to_string();
            }
        }
        if let Some(args) = call.pointer("/function/arguments").and_then(Value::as_str) {
            // A server can stream one argument fragment at a time for as long as it likes; the
            // assembled arguments are the same unbounded buffer as the reply text (`#1423`).
            //
            // `#2001`: the ceiling is checked *before* the fragment is handed on. Delivering it and
            // then refusing marked the turn as "shown" — suppressing the one retry — and printed an
            // argument set the parser had already decided to throw away.
            if entry.arguments.len() + args.len() > MAX_STREAM_BYTES {
                return Err(over_the_ceiling(&entry.arguments));
            }
            if !args.is_empty() {
                on_delta(Delta::ToolCallArgs {
                    index,
                    json: args.to_string(),
                });
            }
            entry.arguments.push_str(args);
        }
        Ok(())
    }

    /// The assembled message. Fails if the stream ended before the model signalled
    /// completion, so a cut connection is never mistaken for a finished reply.
    /// What the server said this call cost, in the same shape as a non-streaming reply.
    pub fn usage_body(&self) -> Value {
        self.usage.clone()
    }

    pub fn finish(self) -> Result<Message> {
        if !self.finished {
            return Err(Error::Provider(ProviderFailure::Truncated {
                message: "the stream ended before the model finished its reply".into(),
                streamed_chars: self.content.chars().count(),
            }));
        }
        let content = (!self.content.is_empty()).then_some(self.content);
        let reasoning = (!self.reasoning.is_empty()).then_some(self.reasoning);
        if self.calls.is_empty() {
            let mut m = Message::assistant(content.unwrap_or_default());
            m.reasoning = reasoning;
            m.finish_reason = self.finish_reason.clone();
            return Ok(m);
        }
        let calls = self
            .calls
            .into_values()
            .enumerate()
            .map(|(i, c)| ToolCall {
                id: if c.id.is_empty() {
                    format!("call_{i}")
                } else {
                    c.id
                },
                kind: "function".into(),
                function: FunctionCall {
                    name: c.name,
                    arguments: c.arguments,
                },
            })
            .collect();
        let mut m = Message::assistant_tool_calls(content, calls);
        m.reasoning = reasoning;
        m.finish_reason = self.finish_reason.clone();
        Ok(m)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn parser_handles_split_lines_crlf_comments_and_multiline_data() {
        let mut p = SseParser::default();
        assert!(p.push(b": keep-alive\n\ndata: one\n").is_empty());
        assert_eq!(
            p.push(b"\r\ndata:two\r\ndata: three\r\n\r\nda"),
            ["one", "two\nthree"]
        );
        let ev = p.push(b"ta: x\n\n");
        assert_eq!(ev, ["x"]);
        // Event with an `event:` field and no space after the colon.
        assert_eq!(p.push(b"event: ping\ndata:{}\n\n"), ["{}"]);
    }

    #[test]
    fn parser_survives_a_multibyte_char_split_across_chunks() {
        let bytes = "data: héllo\n\n".as_bytes();
        let cut = bytes.iter().position(|b| *b == 0xC3).unwrap() + 1;
        let mut p = SseParser::default();
        assert!(p.push(&bytes[..cut]).is_empty());
        assert_eq!(p.push(&bytes[cut..]), ["héllo"]);
    }

    #[test]
    fn parser_finish_flushes_unterminated_tail() {
        let mut p = SseParser::default();
        assert!(p.push(b"data: [DONE]").is_empty());
        assert_eq!(p.finish(), ["[DONE]"]);
    }

    fn feed(events: &[&str]) -> (Result<Message>, Vec<Delta>) {
        let deltas = Mutex::new(Vec::new());
        let sink = |d: Delta| deltas.lock().unwrap().push(d);
        let mut acc = StreamAccumulator::default();
        for e in events {
            if let Err(e) = acc.push_event(e, &sink) {
                return (Err(e), deltas.into_inner().unwrap());
            }
        }
        (acc.finish(), deltas.into_inner().unwrap())
    }

    fn text_deltas(d: &[Delta]) -> Vec<String> {
        d.iter()
            .filter_map(|x| match x {
                Delta::Text(t) => Some(t.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn text_deltas_are_forwarded_and_joined() {
        let (msg, deltas) = feed(&[
            r#"{"choices":[{"delta":{"role":"assistant","content":""}}]}"#,
            r#"{"choices":[{"delta":{"content":"Hel"}}]}"#,
            r#"{"choices":[{"delta":{"content":"lo"},"finish_reason":null}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
            r#"{"choices":[],"usage":{"total_tokens":3}}"#,
            "[DONE]",
        ]);
        assert_eq!(text_deltas(&deltas), ["Hel", "lo"]);
        let msg = msg.unwrap();
        assert_eq!(msg.content.as_deref(), Some("Hello"));
        assert_eq!(msg.finish_reason.as_deref(), Some("stop"));
    }

    #[test]
    fn tool_call_fragments_are_assembled_by_index() {
        let (msg, deltas) = feed(&[
            r#"{"choices":[{"delta":{"content":"checking"}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","type":"function","function":{"name":"read_file","arguments":""}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"path\":"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":1,"id":"","function":{"name":"shell","arguments":"{}"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"a\"}"}}]}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
        ]);
        assert_eq!(text_deltas(&deltas), ["checking"]);
        let m = msg.unwrap();
        assert_eq!(m.content.as_deref(), Some("checking"));
        assert_eq!(m.tool_calls.len(), 2);
        assert_eq!(m.tool_calls[0].id, "c1");
        assert_eq!(m.tool_calls[0].function.name, "read_file");
        assert_eq!(m.tool_calls[0].function.arguments, r#"{"path":"a"}"#);
        assert_eq!(m.tool_calls[1].id, "call_1");
        assert_eq!(m.tool_calls[1].function.name, "shell");
    }

    #[test]
    fn tool_calls_without_index_are_still_separated() {
        let (msg, _) = feed(&[
            r#"{"choices":[{"delta":{"tool_calls":[{"id":"a","function":{"name":"x","arguments":"{"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"function":{"arguments":"}"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"id":"b","function":{"name":"y","arguments":"{}"}}]}}]}"#,
            r#"{"choices":[{"finish_reason":"tool_calls"}]}"#,
        ]);
        let m = msg.unwrap();
        assert_eq!(m.content, None);
        let got: Vec<_> = m
            .tool_calls
            .iter()
            .map(|c| (&*c.id, &*c.function.name, &*c.function.arguments))
            .collect();
        assert_eq!(got, [("a", "x", "{}"), ("b", "y", "{}")]);
    }

    #[test]
    fn stream_without_completion_or_with_error_chunk_fails() {
        let (msg, deltas) = feed(&[r#"{"choices":[{"delta":{"content":"partial"}}]}"#]);
        assert_eq!(text_deltas(&deltas), ["partial"]);
        let err = msg.unwrap_err();
        assert!(err.to_string().contains("before it finished"), "{err}");
        assert_eq!(
            err.provider_failure().map(|f| f.kind()),
            Some(crate::error::ProviderFailureKind::Truncated),
            "a cut stream is classified, not just described"
        );
        let (msg, _) = feed(&[r#"{"error":{"message":"overloaded"}}"#]);
        assert!(msg.unwrap_err().to_string().contains("overloaded"));
        let (msg, _) = feed(&["{not json"]);
        assert!(msg.unwrap_err().to_string().contains("malformed"));
    }
    // A server that reuses an index for two parallel calls (different ids) must not
    // append the second call's arguments onto the first one.
    #[test]
    fn a_reused_index_with_a_fresh_id_starts_a_new_call() {
        let (msg, _) = feed(&[
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"x","arguments":"{\"a\":"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c2","function":{"name":"y","arguments":"{\"b\":"}}]}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
        ]);
        let m = msg.unwrap();
        assert_eq!(m.tool_calls.len(), 2, "two calls, not one merged: {m:?}");
        assert_eq!(m.tool_calls[0].id, "c1");
        assert_eq!(m.tool_calls[1].id, "c2");
        assert_eq!(m.tool_calls[0].function.arguments, r#"{"a":"#);
        assert_eq!(m.tool_calls[1].function.arguments, r#"{"b":"#);
    }

    /// `#2116`: relocating a reused index left the fragments *after* it with nothing to follow —
    /// they carry no `id`, so they were appended to the first call, corrupting its JSON and
    /// leaving the second one short.
    #[test]
    fn an_id_less_fragment_after_a_relocated_index_follows_its_own_call() {
        let (msg, deltas) = feed(&[
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"x","arguments":"{\"a\":"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c2","function":{"name":"y","arguments":"{\"b\":"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"1}"}}]}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
        ]);
        let m = msg.unwrap();
        assert_eq!(m.tool_calls.len(), 2, "two calls, not one merged: {m:?}");
        assert_eq!(m.tool_calls[0].id, "c1");
        assert_eq!(m.tool_calls[0].function.arguments, r#"{"a":"#);
        assert_eq!(m.tool_calls[1].id, "c2");
        assert_eq!(m.tool_calls[1].function.arguments, r#"{"b":1}"#);
        let reported: Vec<u64> = deltas
            .iter()
            .filter_map(|d| match d {
                Delta::ToolCallArgs { index, .. } => Some(*index),
                _ => None,
            })
            .collect();
        assert_eq!(
            reported,
            [0, 1, 1],
            "the last fragment went to the call the wire index was relocated to"
        );
    }

    /// `#2117`: a line refused at the ceiling in the middle of an event left the `data:` lines
    /// already read in place, so the blank line that followed handed a truncated event to the
    /// accumulator — whose delta reached the reader before any caller could see `truncated()`.
    #[test]
    fn a_refused_line_drops_the_event_it_was_part_of() {
        let mut p = SseParser::default();
        assert!(
            p.push(b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n")
                .is_empty(),
            "no blank line yet"
        );
        assert!(p.push(&vec![b'x'; MAX_STREAM_BYTES + 4]).is_empty());
        assert!(p.truncated(), "the over-long line is refused");
        assert_eq!(
            p.push(b"\n\n"),
            Vec::<String>::new(),
            "the half-read event was handed to the accumulator"
        );
        assert_eq!(
            p.push(b"data: after\n\n"),
            ["after"],
            "and the stream resynchronises on the boundary"
        );
    }

    /// `#1423`: a `base_url` — a local llama.cpp, or a hostile endpoint — is free to send bytes
    /// with no `\n` in them. Nothing bounded the buffer they went into, and the idle timeout
    /// never fires while bytes keep arriving, so the heap grew to the size of the stream and the
    /// process was OOM-killed mid-turn, losing the session.
    #[test]
    fn a_line_that_never_ends_is_refused_at_the_ceiling() {
        let mut p = SseParser::default();
        let chunk = vec![b'x'; 1024 * 1024];
        for _ in 0..(MAX_STREAM_BYTES / chunk.len() + 4) {
            p.push(&chunk);
        }
        assert!(
            p.buffered() <= MAX_STREAM_BYTES,
            "the parser held {} bytes of a line that never ended",
            p.buffered()
        );
        assert!(p.truncated(), "a refused line is not an empty one");
        // It resynchronises on the next newline instead of swallowing the rest of the stream.
        assert_eq!(p.push(b"junk\ndata: after\n\n"), ["after"]);
    }

    /// `#1541`: the ceiling was on one *line*, and an event is not a line — a server that keeps
    /// sending `data:` lines and never the blank line that ends the event held every byte of them
    /// in the parser, each line passing the per-line check, until the process died. `#1423`'s
    /// bound was defeated by the shape of the protocol rather than by a longer line.
    #[test]
    fn an_event_that_never_ends_is_refused_at_the_ceiling() {
        let mut p = SseParser::default();
        // One push holds sixteen `data:` lines of 64 KiB and no blank line: ~1 MiB, every line
        // far under the per-line ceiling.
        let mut chunk = Vec::new();
        for _ in 0..16 {
            chunk.extend_from_slice(b"data: ");
            chunk.extend(std::iter::repeat_n(b'x', 64 * 1024));
            chunk.push(b'\n');
        }
        // Twelve of them is over the ceiling with no event boundary in sight.
        for _ in 0..12 {
            assert!(
                p.push(&chunk).is_empty(),
                "no blank line, so nothing is assembled yet"
            );
        }
        assert!(
            p.truncated(),
            "an event that never ends is refused like a line that never ends"
        );
        assert_eq!(
            p.push(b"\n"),
            Vec::<String>::new(),
            "the refused event is dropped whole, not handed over half-read"
        );
        assert_eq!(
            p.push(b"data: after\n\n"),
            ["after"],
            "and the stream resynchronises on the boundary"
        );
    }

    /// `#1949`: `data_bytes` counted payload only, so an event made of empty `data:` lines added
    /// nothing to it while every line still added a `String` to the accumulator — the ceiling
    /// `#1541` installed never fired, and the parser grew until the process died.
    #[test]
    fn empty_data_lines_are_counted_at_the_ceiling() {
        let mut p = SseParser::default();
        let mut chunk = Vec::new();
        for _ in 0..1000 {
            chunk.extend_from_slice(b"data:\n");
        }
        let rounds = MAX_STREAM_BYTES / chunk.len() + 4;
        let mut pushed = 0usize;
        while !p.truncated() && pushed < rounds {
            assert!(
                p.push(&chunk).is_empty(),
                "no blank line, so nothing is assembled yet"
            );
            pushed += 1;
        }
        assert!(
            p.truncated(),
            "empty data lines grew the accumulator and no ceiling fired"
        );
        assert_eq!(
            p.push(b"\n"),
            Vec::<String>::new(),
            "the refused event is dropped whole"
        );
    }

    /// The same ceiling on the assembled reply: a server sending one short `data:` line per byte
    /// stays under the line cap and still grows the reply without limit.
    #[test]
    fn a_reply_that_never_stops_growing_is_refused() {
        let sink = |_: Delta| {};
        let mut acc = StreamAccumulator::default();
        let piece = "x".repeat(1024 * 1024);
        let event = format!(r#"{{"choices":[{{"delta":{{"content":"{piece}"}}}}]}}"#);
        let mut refused = None;
        for _ in 0..(MAX_STREAM_BYTES / piece.len() + 4) {
            if let Err(e) = acc.push_event(&event, &sink) {
                refused = Some(e.to_string());
                break;
            }
        }
        let text = refused.expect("a reply over the ceiling is refused, not assembled");
        assert!(text.contains("went over the 8 MiB"), "{text}");
    }

    /// `#2001`: an argument fragment that would cross the ceiling is refused *before* it reaches the
    /// reader. The delta went out first, so the turn counted it as "shown" and dropped the one retry
    /// its own refusal had just made possible.
    #[test]
    fn an_oversized_tool_call_fragment_is_not_delivered_to_the_reader() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let seen = AtomicUsize::new(0);
        let sink = |_: Delta| {
            seen.fetch_add(1, Ordering::Relaxed);
        };
        let mut acc = StreamAccumulator::default();
        let big = "x".repeat(MAX_STREAM_BYTES + 1);
        let call = serde_json::json!({
            "index": 0,
            "id": "c1",
            "function": {"name": "read_file", "arguments": big}
        });
        let err = acc
            .push_tool_call(&call, &sink)
            .expect_err("a fragment over the ceiling is refused");
        assert!(
            seen.load(Ordering::Relaxed) == 0,
            "the fragment reached the reader before the ceiling was checked"
        );
        assert!(err.to_string().contains("went over the 8 MiB"), "{err}");
    }
}

#[cfg(test)]
mod reasoning_tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn reasoning_deltas_are_forwarded_and_assembled() {
        let deltas = Mutex::new(Vec::new());
        let sink = |d: Delta| deltas.lock().unwrap().push(d);
        let mut acc = StreamAccumulator::default();
        acc.push_event(
            r#"{"choices":[{"delta":{"reasoning_content":"thinking "}}]}"#,
            &sink,
        )
        .unwrap();
        acc.push_event(
            r#"{"choices":[{"delta":{"reasoning_content":"hard"}}]}"#,
            &sink,
        )
        .unwrap();
        acc.push_event(
            r#"{"choices":[{"delta":{"content":"answer"},"finish_reason":"stop"}]}"#,
            &sink,
        )
        .unwrap();
        let msg = acc.finish().unwrap();
        let got = deltas.into_inner().unwrap();
        assert!(got.contains(&Delta::Reasoning("thinking ".into())));
        assert!(got.contains(&Delta::Reasoning("hard".into())));
        assert_eq!(msg.reasoning.as_deref(), Some("thinking hard"));
        assert_eq!(msg.content.as_deref(), Some("answer"));
    }

    #[test]
    fn tool_call_arg_fragments_are_forwarded_with_their_index() {
        let deltas = Mutex::new(Vec::new());
        let sink = |d: Delta| deltas.lock().unwrap().push(d);
        let mut acc = StreamAccumulator::default();
        acc.push_event(
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"w","arguments":"{\"a\":"}}]}}]}"#,
            &sink,
        )
        .unwrap();
        acc.push_event(
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"1}"}}]},"finish_reason":"tool_calls"}]}"#,
            &sink,
        )
        .unwrap();
        let got = deltas.into_inner().unwrap();
        assert_eq!(
            got,
            [
                Delta::ToolCallArgs {
                    index: 0,
                    json: "{\"a\":".into()
                },
                Delta::ToolCallArgs {
                    index: 0,
                    json: "1}".into()
                },
            ]
        );
        let msg = acc.finish().unwrap();
        assert_eq!(msg.tool_calls[0].function.arguments, "{\"a\":1}");
    }
}
