//! A cassette is one run's provider traffic, recorded and replayed.
//!
//! The point of a cassette is that a prompt does not change by accident: replay the
//! recorded requests, and the first divergence — in the messages, in the tools offered,
//! or in the number of turns — fails the run with the effect named. That is a test that
//! cannot rot, unlike a snapshot of the output.
//!
//! A cassette is deliberately narrow: it covers provider traffic, not tool side effects.
//! Tool results depend on the filesystem, so a replay would be dishonest about them;
//! the transcript and the hooks carry those. What a cassette proves is that the loop
//! asks the model the same question every time.
//!
//! # Recording
//!
//! [`RecordingProvider`] wraps another provider: everything it sends is recorded in order,
//! along with what came back. Recording is invisible — the run cannot tell the difference
//! except that it is slightly slower.
//!
//! # Replay
//!
//! [`ReplayProvider`] answers from the cassette instead of the network. Each recorded
//! request is checked against the live one, so a changed preamble, a different tool
//! surface or a different history fails with the turn named.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::message::Message;
use crate::provider::ChatProvider;
use crate::stream::DeltaFn;
use crate::tools::ToolSpec;

/// One recorded request: the messages, the tools offered, and the reply that came back.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecordedRequest {
    pub messages: Vec<Message>,
    pub tools: Vec<serde_json::Value>,
    pub reply: Message,
}

/// A cassette file on disk: a name plus the effects of one run, in order.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Cassette {
    pub version: u32,
    pub name: String,
    pub requests: Vec<RecordedRequest>,
}

/// What a cassette target is: record to a file, or replay from one.
pub enum CassetteTarget {
    Recording {
        name: String,
        path: std::path::PathBuf,
    },
    Replay(Cassette),
}

impl Cassette {
    /// Serialize for writing; the name is kept separate from the file so the file name and
    /// the cassette name cannot disagree.
    pub fn save(&self, path: &std::path::Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                Error::Config(format!("cannot create cassette dir {parent:?}: {e}"))
            })?;
        }
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| Error::Config(format!("cannot serialize cassette: {e}")))?;
        std::fs::write(path, json)
            .map_err(|e| Error::Config(format!("cannot write cassette {path:?}: {e}")))?;
        Ok(())
    }

    pub fn load(path: &std::path::Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| Error::Config(format!("cannot read cassette {path:?}: {e}")))?;
        let cassette: Cassette = serde_json::from_str(&text)
            .map_err(|e| Error::Config(format!("cannot read cassette {path:?}: {e}")))?;
        if cassette.version != 1 {
            return Err(Error::Config(format!(
                "cassette {path:?} has unsupported version {} (expected 1)",
                cassette.version
            )));
        }
        Ok(cassette)
    }
}

impl RecordedRequest {
    fn same_request(&self, messages: &[Message], tools: &[ToolSpec]) -> bool {
        let live: Vec<serde_json::Value> = tools
            .iter()
            .map(|t| serde_json::to_value(t).expect("a tool spec serializes"))
            .collect();
        self.messages == messages && self.tools == live
    }
}

/// A provider that records every request and reply through to disk.
///
/// The recorded reply is the one that came back — no synthesis, no re-encoding.
pub struct RecordingProvider {
    inner: Arc<dyn ChatProvider>,
    effect: Mutex<Vec<RecordedRequest>>,
}

impl RecordingProvider {
    pub fn new(inner: Arc<dyn ChatProvider>) -> Self {
        Self {
            inner,
            effect: Mutex::new(Vec::new()),
        }
    }

    /// The recorded effects so far, in the order the requests were sent.
    pub fn effects(&self) -> Vec<RecordedRequest> {
        self.effect.lock().unwrap().clone()
    }

    /// Save the recorded effects to a cassette file.
    pub fn save(&self, path: &std::path::Path, name: &str) -> Result<()> {
        let effects = self.effect.lock().unwrap().clone();
        let cassette = Cassette {
            version: 1,
            name: name.to_string(),
            requests: effects,
        };
        cassette.save(path)
    }
}

#[async_trait]
impl ChatProvider for RecordingProvider {
    async fn chat(&self, messages: &[Message], tools: &[ToolSpec]) -> Result<Message> {
        let reply = self.inner.chat(messages, tools).await?;
        self.effect.lock().unwrap().push(RecordedRequest {
            messages: messages.to_vec(),
            tools: tools
                .iter()
                .map(|t| serde_json::to_value(t).expect("a tool spec serializes"))
                .collect(),
            reply: reply.clone(),
        });
        Ok(reply)
    }

    async fn chat_stream(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        on_delta: DeltaFn<'_>,
    ) -> Result<Message> {
        let reply = self.inner.chat_stream(messages, tools, on_delta).await?;
        self.effect.lock().unwrap().push(RecordedRequest {
            messages: messages.to_vec(),
            tools: tools
                .iter()
                .map(|t| serde_json::to_value(t).expect("a tool spec serializes"))
                .collect(),
            reply: reply.clone(),
        });
        Ok(reply)
    }

    async fn chat_stream_patched(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        on_delta: DeltaFn<'_>,
        patch: &crate::hooks::RequestPatch,
    ) -> Result<Message> {
        let reply = self
            .inner
            .chat_stream_patched(messages, tools, on_delta, patch)
            .await?;
        self.effect.lock().unwrap().push(RecordedRequest {
            messages: messages.to_vec(),
            tools: tools
                .iter()
                .map(|t| serde_json::to_value(t).expect("a tool spec serializes"))
                .collect(),
            reply: reply.clone(),
        });
        Ok(reply)
    }

    /// Whatever the wrapped provider declares (`#361`). Without this, a recording run refuses a
    /// picture the model it is recording can read, and the cassette has no turn to replay.
    fn can_see(&self) -> bool {
        self.inner.can_see()
    }
}

/// A provider that answers from a cassette instead of the network.
///
/// The first request that does not match a recorded request fails the run with the turn
/// named — the cassette is not a hint, it is the test.
pub struct ReplayProvider {
    cassette: Cassette,
    index: Mutex<usize>,
}

impl ReplayProvider {
    pub fn new(cassette: Cassette) -> Self {
        Self {
            cassette,
            index: Mutex::new(0),
        }
    }

    /// How many recorded requests remain.
    pub fn remaining(&self) -> usize {
        self.cassette.requests.len() - *self.index.lock().unwrap()
    }

    fn recorded(&self) -> Result<&RecordedRequest> {
        let mut index = self.index.lock().unwrap();
        let turn = *index;
        if turn >= self.cassette.requests.len() {
            return Err(Error::Provider(crate::error::ProviderFailure::Response {
                message: format!(
                    "cassette `{}` ran out after {turn} turns; the run asked for more than the recording",
                    self.cassette.name
                ),
                body: None,
            }));
        }
        let recorded = &self.cassette.requests[turn];
        *index += 1;
        Ok(recorded)
    }

    /// The recorded request for this call, checked against the request that came in.
    /// Failing here — before any network or agent work — is what "fails at the first
    /// divergence" means.
    fn check(&self, messages: &[Message], tools: &[ToolSpec]) -> Result<&RecordedRequest> {
        let recorded = self.recorded()?;
        if !recorded.same_request(messages, tools) {
            let turn = *self.index.lock().unwrap() - 1;
            return Err(Error::Provider(crate::error::ProviderFailure::Response {
                message: format!(
                    "cassette `{}` diverged at turn {turn}: the request does not match the recording",
                    self.cassette.name
                ),
                body: Some(format!(
                    "recorded {} messages / {} tools, live {} messages / {} tools",
                    recorded.messages.len(),
                    recorded.tools.len(),
                    messages.len(),
                    tools.len()
                )),
            }));
        }
        Ok(recorded)
    }
}

#[async_trait]
impl ChatProvider for ReplayProvider {
    async fn chat(&self, messages: &[Message], tools: &[ToolSpec]) -> Result<Message> {
        Ok(self.check(messages, tools)?.reply.clone())
    }

    async fn chat_stream(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        on_delta: DeltaFn<'_>,
    ) -> Result<Message> {
        let recorded = self.check(messages, tools)?.clone();
        // A replay speaks as the recorded reply did: the deltas are the reply's text,
        // delivered once, in two chunks, to exercise the same rendering path as a real
        // stream rather than the "no deltas" path.
        if let Some(text) = &recorded.reply.content {
            let mid = text.len() / 2;
            on_delta(crate::stream::Delta::Text(text[..mid].to_string()));
            on_delta(crate::stream::Delta::Text(text[mid..].to_string()));
        }
        Ok(recorded.reply)
    }

    async fn chat_stream_patched(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        on_delta: DeltaFn<'_>,
        _patch: &crate::hooks::RequestPatch,
    ) -> Result<Message> {
        // A recorded run was a no-patch run; a patched replay cannot be the same run.
        self.chat_stream(messages, tools, on_delta).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::{FunctionCall, ToolCall};

    fn msg(text: &str) -> Message {
        Message::assistant(text)
    }

    fn tool_call(name: &str, args: &str) -> Message {
        Message::assistant_tool_calls(
            None,
            vec![ToolCall {
                id: "c1".into(),
                kind: "function".into(),
                function: FunctionCall {
                    name: name.into(),
                    arguments: args.into(),
                },
            }],
        )
    }

    /// A stub provider that answers with a recorded reply and counts calls.
    struct Stub {
        replies: Vec<Message>,
    }

    #[async_trait]
    impl ChatProvider for Stub {
        async fn chat(&self, _: &[Message], _: &[ToolSpec]) -> Result<Message> {
            Ok(self.replies[0].clone())
        }

        async fn chat_stream(
            &self,
            _: &[Message],
            _: &[ToolSpec],
            on_delta: DeltaFn<'_>,
        ) -> Result<Message> {
            let reply = self.replies[0].clone();
            if let Some(text) = &reply.content {
                on_delta(crate::stream::Delta::Text(text.clone()));
            }
            Ok(reply)
        }
    }

    #[tokio::test]
    async fn records_requests_and_replays_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.cassette.json");
        let inner = Arc::new(Stub {
            replies: vec![msg("hi there")],
        });
        let recorder = RecordingProvider::new(inner);
        let messages = vec![Message::user("hello")];
        recorder.chat(&messages, &[]).await.unwrap();
        recorder.save(&path, "a").unwrap();

        let cassette = Cassette::load(&path).unwrap();
        assert_eq!(cassette.version, 1);
        assert_eq!(cassette.name, "a");
        assert_eq!(cassette.requests.len(), 1);

        let replay = ReplayProvider::new(cassette);
        let reply = replay.chat(&messages, &[]).await.unwrap();
        assert_eq!(reply.content.as_deref(), Some("hi there"));
        assert_eq!(replay.remaining(), 0);
    }

    #[tokio::test]
    async fn replay_fails_at_the_first_divergence_naming_the_turn() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("b.cassette.json");
        let inner = Arc::new(Stub {
            replies: vec![msg("ok")],
        });
        let recorder = RecordingProvider::new(inner);
        let messages = vec![Message::user("hello")];
        recorder.chat(&messages, &[]).await.unwrap();
        recorder.save(&path, "b").unwrap();

        let replay = ReplayProvider::new(Cassette::load(&path).unwrap());
        let err = replay
            .chat(&[Message::user("changed")], &[])
            .await
            .unwrap_err();
        let text = err.to_string();
        assert!(text.contains("diverged at turn 0"), "{text}");
        assert!(text.contains("cassette `b`"), "{text}");
    }

    #[tokio::test]
    async fn replay_refuses_a_turn_the_recording_does_not_have() {
        let inner = Arc::new(Stub {
            replies: vec![msg("one")],
        });
        let recorder = RecordingProvider::new(inner);
        let messages = vec![Message::user("hello")];
        recorder.chat(&messages, &[]).await.unwrap();
        let effects = recorder.effects();
        let replay = ReplayProvider::new(Cassette {
            version: 1,
            name: "c".into(),
            requests: effects,
        });
        replay.chat(&messages, &[]).await.unwrap();
        let err = replay.chat(&messages, &[]).await.unwrap_err();
        assert!(err.to_string().contains("ran out"), "{err}");
    }

    #[tokio::test]
    async fn replay_delivers_deltas_for_streamed_replies() {
        let inner = Arc::new(Stub {
            replies: vec![msg("hello world")],
        });
        let recorder = RecordingProvider::new(inner);
        recorder.chat(&[Message::user("hi")], &[]).await.unwrap();
        let cassette = Cassette {
            version: 1,
            name: "d".into(),
            requests: recorder.effects(),
        };
        let replay = ReplayProvider::new(cassette);
        let deltas = std::sync::Mutex::new(Vec::new());
        let collected = |d: crate::stream::Delta| deltas.lock().unwrap().push(d);
        let reply = replay
            .chat_stream(&[Message::user("hi")], &[], &collected)
            .await
            .unwrap();
        assert_eq!(reply.content.as_deref(), Some("hello world"));
        let got = deltas.into_inner().unwrap();
        assert!(!got.is_empty());
        let text: String = got
            .iter()
            .filter_map(|d| match d {
                crate::stream::Delta::Text(t) => Some(t.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "hello world");
    }

    #[tokio::test]
    async fn recorded_tool_calls_are_not_lost() {
        let inner = Arc::new(Stub {
            replies: vec![tool_call("read_file", "{\"path\":\"a\"}")],
        });
        let recorder = RecordingProvider::new(inner);
        recorder.chat(&[Message::user("hi")], &[]).await.unwrap();
        let cassette = Cassette {
            version: 1,
            name: "e".into(),
            requests: recorder.effects(),
        };
        assert_eq!(cassette.requests[0].reply.tool_calls.len(), 1);
        let replay = ReplayProvider::new(cassette);
        let reply = replay.chat(&[Message::user("hi")], &[]).await.unwrap();
        assert_eq!(reply.tool_calls.len(), 1);
        assert_eq!(reply.tool_calls[0].function.name, "read_file");
    }
}
