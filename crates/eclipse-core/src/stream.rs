//! Server-sent-events parsing and assembly of streamed chat-completion chunks.
//!
//! Pure and synchronous: bytes go in, events and a final [`Message`] come out, so the
//! parsing is testable without any network.

use crate::error::{Error, ProviderFailure, Result};
use crate::message::{FunctionCall, Message, ToolCall};
use serde_json::Value;
use std::collections::BTreeMap;

/// Receives each piece of assistant text as it arrives.
pub type DeltaFn<'a> = &'a (dyn Fn(&str) + Send + Sync);

/// Incremental SSE decoder. Feed it raw bytes in arbitrary chunks (a chunk may end in
/// the middle of a line or of a UTF-8 character); it returns each completed event's
/// `data` payload.
#[derive(Default)]
pub struct SseParser {
    buf: Vec<u8>,
    data: Vec<String>,
}

impl SseParser {
    pub fn push(&mut self, bytes: &[u8]) -> Vec<String> {
        self.buf.extend_from_slice(bytes);
        let mut events = Vec::new();
        while let Some(nl) = self.buf.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.buf.drain(..=nl).collect();
            self.line(&line[..line.len() - 1], &mut events);
        }
        events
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
            if !self.data.is_empty() {
                events.push(self.data.join("\n"));
                self.data.clear();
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
            let value = value.strip_prefix(b" ").unwrap_or(value);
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

/// Folds `chat.completion.chunk` payloads into one assistant message.
#[derive(Default)]
pub struct StreamAccumulator {
    content: String,
    calls: BTreeMap<u64, PartialCall>,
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
            self.content.push_str(text);
            on_delta(text);
        }
        if let Some(calls) = choice
            .pointer("/delta/tool_calls")
            .and_then(Value::as_array)
        {
            for call in calls {
                self.push_tool_call(call);
            }
        }
        if choice.get("finish_reason").is_some_and(|f| !f.is_null()) {
            self.finished = true;
        }
        Ok(())
    }

    fn push_tool_call(&mut self, call: &Value) {
        let id = call.get("id").and_then(Value::as_str).unwrap_or("");
        // Some servers omit `index`; a fresh id then starts a new call and anything
        // else continues the latest one.
        let index = match call.get("index").and_then(Value::as_u64) {
            Some(i) => i,
            None => match self.calls.keys().next_back() {
                Some(last) if id.is_empty() => *last,
                Some(last) => last + 1,
                None => 0,
            },
        };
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
            entry.arguments.push_str(args);
        }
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
        if self.calls.is_empty() {
            return Ok(Message::assistant(content.unwrap_or_default()));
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
        Ok(Message::assistant_tool_calls(content, calls))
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

    fn feed(events: &[&str]) -> (Result<Message>, Vec<String>) {
        let deltas = Mutex::new(Vec::new());
        let sink = |t: &str| deltas.lock().unwrap().push(t.to_string());
        let mut acc = StreamAccumulator::default();
        for e in events {
            if let Err(e) = acc.push_event(e, &sink) {
                return (Err(e), deltas.into_inner().unwrap());
            }
        }
        (acc.finish(), deltas.into_inner().unwrap())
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
        assert_eq!(deltas, ["Hel", "lo"]);
        assert_eq!(msg.unwrap(), Message::assistant("Hello"));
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
        assert_eq!(deltas, ["checking"]);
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
        assert_eq!(deltas, ["partial"]);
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
}
