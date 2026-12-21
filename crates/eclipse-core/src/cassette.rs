//! A cassette is one run's provider traffic, recorded and replayed.
//!
//! The point of a cassette is that a prompt does not change by accident: replay the
//! recorded requests, and the first divergence — in the messages, in the tools offered, in the
//! settings that are not messages (`#2334`), or in the number of turns — fails the run with the
//! effect named. That is a test that cannot rot, unlike a snapshot of the output.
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
//! except that it is slightly slower. The exception is a request patch (`#2191`): a cassette has
//! no slot for it, so a patched turn is refused rather than recorded as though it were unpatched.
//!
//! # Replay
//!
//! [`ReplayProvider`] answers from the cassette instead of the network. Each recorded
//! request is checked against the live one, so a changed preamble, a different tool
//! surface, a different history or a differently configured provider — another model,
//! another temperature — fails with the turn named.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::message::Message;
use crate::provider::ChatProvider;
use crate::stream::DeltaFn;
use crate::tools::ToolSpec;
use crate::usage::TurnUsage;

/// One recorded request: the messages, the tools offered, the settings that are not messages, and
/// the reply that came back.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecordedRequest {
    pub messages: Vec<Message>,
    pub tools: Vec<serde_json::Value>,
    /// What the provider said it would send apart from the conversation
    /// ([`ChatProvider::request_settings`]): the model, the temperature, the reply cap, the
    /// profile's body (`#2334`).
    ///
    /// Absent in a cassette written before the field existed. That build compared `(messages,
    /// tools)` alone, so an absent field passes on `(messages, tools)` alone and the cassette stays
    /// loadable: no version bump, because the field only *adds* a claim.
    #[serde(default)]
    pub settings: Option<serde_json::Value>,
    pub reply: Message,
}

/// The cassette format this build writes. Bumped to 2 when a picture started being stored as its
/// digest rather than its bytes (`#375`): a version-1 file carries base64, so it is not silently
/// accepted and quietly compared against stubs.
pub const CASSETTE_VERSION: u32 = 2;

/// A cassette file on disk: a name plus the effects of one run, in order.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Cassette {
    pub version: u32,
    pub name: String,
    /// Whether the model the run was recorded against could read a picture (`#1409`).
    ///
    /// A replay is the same run, so it has to answer [`ChatProvider::can_see`] the way the
    /// recorded provider did: `vision::Choice::plan` asks before the turn is built, so a cassette
    /// recorded against a vision model was refused before `ReplayProvider` was ever called, and
    /// no native-vision run could be replayed.
    ///
    /// Absent in a cassette written before the field existed, and `false` is what that build did,
    /// so it stays loadable: no version bump, because the field only *adds* a claim.
    #[serde(default)]
    pub can_see: bool,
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
        // `#456`: a cassette is the run verbatim — every message of every prompt, the tool specs
        // and the replies — and it is a debugging artifact people copy around and commit. Left to
        // the umask it lands 0644, so the whole conversation is readable by anyone on the box. It is
        // created 0600 instead. Redaction is deliberately *not* applied on the way in: `check`
        // compares the live request with the recorded one, so a redacted cassette diverges from the
        // run it is supposed to replay at the first turn that carried a secret. A shareable
        // cassette, if it is ever wanted, is a separate verb that rewrites a copy.
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(path)
            .map_err(|e| Error::Config(format!("cannot write cassette {path:?}: {e}")))?;
        std::io::Write::write_all(&mut file, json.as_bytes())
            .map_err(|e| Error::Config(format!("cannot write cassette {path:?}: {e}")))?;
        Ok(())
    }

    pub fn load(path: &std::path::Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| Error::Config(format!("cannot read cassette {path:?}: {e}")))?;
        let cassette: Cassette = serde_json::from_str(&text)
            .map_err(|e| Error::Config(format!("cannot read cassette {path:?}: {e}")))?;
        if cassette.version != CASSETTE_VERSION {
            return Err(Error::Config(format!(
                "cassette {path:?} is version {} and this build reads {CASSETTE_VERSION}: a version-1 \
                 cassette stores a picture's bytes where this one stores its digest. Re-record it",
                cassette.version
            )));
        }
        Ok(cassette)
    }
}

impl RecordedRequest {
    fn same_request(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        settings: Option<&serde_json::Value>,
    ) -> bool {
        let live: Vec<serde_json::Value> = tools
            .iter()
            .map(|t| serde_json::to_value(t).expect("a tool spec serializes"))
            .collect();
        // The live side is stubbed too, so a picture is compared by its digest (`#375`).
        self.messages == stubbed(messages) && self.tools == live && self.same_settings(settings)
    }

    /// Whether the live provider would ask with what this request was recorded under (`#2334`).
    ///
    /// `(messages, tools)` are not the whole request: the same conversation against another model,
    /// a different temperature or a different cap was a different question, and the replay answered
    /// it with the old reply. A recording with no settings predates the field and has nothing to
    /// compare, so it passes as it did when it was written.
    fn same_settings(&self, live: Option<&serde_json::Value>) -> bool {
        match (&self.settings, live) {
            (None, _) => true,
            (Some(recorded), Some(live)) => recorded == live,
            // The recording knows what it was asked with; a live provider that cannot say cannot be
            // shown to match it.
            (Some(_), None) => false,
        }
    }

    /// Which settings differ, key by key, for a report that has to name the divergence (`#2334`).
    fn settings_note(&self, live: Option<&serde_json::Value>) -> String {
        let Some(recorded) = &self.settings else {
            return String::new();
        };
        let Some(live) = live else {
            return "; the recording carries request settings and this provider declares none"
                .into();
        };
        let (Some(recorded), Some(live)) = (recorded.as_object(), live.as_object()) else {
            return "; request settings differ".to_string();
        };
        let mut keys: Vec<&str> = recorded
            .keys()
            .chain(live.keys())
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        keys.dedup();
        let changed: Vec<&str> = keys
            .into_iter()
            .filter(|key| recorded.get(*key) != live.get(*key))
            .collect();
        if changed.is_empty() {
            String::new()
        } else {
            format!("; request settings differ in {}", changed.join(", "))
        }
    }
}

/// What a cassette stores in place of a picture's bytes (`#375`).
///
/// A cassette is a fixture that gets committed: a screenshot's base64 in one is megabytes in a
/// diff, a repository that grows on every re-record, and a person's picture sitting in version
/// control. Replay does not need the bytes — the reply is what it replays — but it does need to
/// notice that the picture changed, and the SHA-256 of the payload does that exactly.
///
/// The `stubbed:` scheme keeps the result from being mistakable for a picture: nothing that reads
/// a `data:` URL will accept it back.
fn stub(url: &str) -> String {
    let Some(rest) = url.strip_prefix("data:") else {
        return url.to_string();
    };
    let Some((meta, payload)) = rest.split_once(',') else {
        return url.to_string();
    };
    // The type, not the encoding: the `;base64` in a data URL's meta describes bytes that are no
    // longer here.
    let mime = meta.split(';').next().unwrap_or("");
    let digest = ring::digest::digest(&ring::digest::SHA256, payload.as_bytes());
    let mut hex = String::with_capacity(digest.as_ref().len() * 2);
    for byte in digest.as_ref() {
        hex.push_str(&format!("{byte:02x}"));
    }
    format!("stubbed:{mime};len={};sha256={hex}", payload.len())
}

/// The messages as a cassette stores them: each picture replaced by its stub.
fn stubbed(messages: &[Message]) -> Vec<Message> {
    messages
        .iter()
        .map(|message| {
            let mut message = message.clone();
            for image in &mut message.images {
                image.url = stub(&image.url);
            }
            message
        })
        .collect()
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
        self.effect
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Save the recorded effects to a cassette file.
    pub fn save(&self, path: &std::path::Path, name: &str) -> Result<()> {
        let effects = self
            .effect
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let cassette = Cassette {
            version: CASSETTE_VERSION,
            name: name.to_string(),
            can_see: self.inner.can_see(),
            requests: effects,
        };
        cassette.save(path)
    }
}

#[async_trait]
impl ChatProvider for RecordingProvider {
    async fn chat(&self, messages: &[Message], tools: &[ToolSpec]) -> Result<Message> {
        let reply = self.inner.chat(messages, tools).await?;
        self.effect
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(RecordedRequest {
                messages: stubbed(messages),
                tools: tools
                    .iter()
                    .map(|t| serde_json::to_value(t).expect("a tool spec serializes"))
                    .collect(),
                settings: self.inner.request_settings(),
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
        self.effect
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(RecordedRequest {
                messages: stubbed(messages),
                tools: tools
                    .iter()
                    .map(|t| serde_json::to_value(t).expect("a tool spec serializes"))
                    .collect(),
                settings: self.inner.request_settings(),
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
    ) -> Result<(Message, Option<TurnUsage>)> {
        // A cassette has no slot for a patch, and the settings it does store are the provider's
        // standing ones — so a patched turn recorded here would replay as an *unpatched* one and
        // answer with a reply only the patch could have produced (`#2191`). `ReplayProvider`
        // refuses a patch for the same reason; refusing at record time says so before a cassette
        // exists, instead of at the replay nobody expected to differ.
        if !patch.is_empty() {
            return Err(Error::provider(format!(
                "a cassette recording cannot store a request patch ({} set); record with the hook \
                 observing only, or replay the patched call without a cassette",
                patch.describe()
            )));
        }
        let reply = self
            .inner
            .chat_stream_patched(messages, tools, on_delta, patch)
            .await?;
        self.effect
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(RecordedRequest {
                messages: stubbed(messages),
                tools: tools
                    .iter()
                    .map(|t| serde_json::to_value(t).expect("a tool spec serializes"))
                    .collect(),
                settings: self.inner.request_settings(),
                reply: reply.0.clone(),
            });
        Ok((reply.0, reply.1))
    }

    /// Whatever the wrapped provider declares (`#361`). Without this, a recording run refuses a
    /// picture the model it is recording can read, and the cassette has no turn to replay.
    fn can_see(&self) -> bool {
        self.inner.can_see()
    }

    /// `#2333`: recording is invisible, usage included. This inherited the trait's default `None`,
    /// so a usage-reporting provider behind a cassette lost every turn's numbers for a caller that
    /// reads them with `chat` / `chat_stream` and then `take_usage`.
    fn take_usage(&self) -> Option<TurnUsage> {
        self.inner.take_usage()
    }

    /// `#2334`: invisible here too, for the same reason — a recorder describes the request the
    /// provider it wraps would send, not nothing.
    fn request_settings(&self) -> Option<serde_json::Value> {
        self.inner.request_settings()
    }
}

/// A provider that answers from a cassette instead of the network.
///
/// The first request that does not match a recorded request fails the run with the turn
/// named — the cassette is not a hint, it is the test.
pub struct ReplayProvider {
    cassette: Cassette,
    /// What the live provider would ask with, apart from the conversation (`#2334`): the model,
    /// the temperature, the cap. Compared turn by turn, so a replay under another configuration
    /// fails instead of answering with a reply some other request produced.
    settings: Option<serde_json::Value>,
    index: Mutex<usize>,
}

impl ReplayProvider {
    pub fn new(cassette: Cassette, settings: Option<serde_json::Value>) -> Self {
        Self {
            cassette,
            settings,
            index: Mutex::new(0),
        }
    }

    /// How many recorded requests remain.
    pub fn remaining(&self) -> usize {
        self.cassette.requests.len() - *self.index.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn recorded(&self) -> Result<&RecordedRequest> {
        let mut index = self.index.lock().unwrap_or_else(|p| p.into_inner());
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
        if !recorded.same_request(messages, tools, self.settings.as_ref()) {
            let turn = *self.index.lock().unwrap_or_else(|p| p.into_inner()) - 1;
            return Err(Error::Provider(crate::error::ProviderFailure::Response {
                message: format!(
                    "cassette `{}` diverged at turn {turn}: the request does not match the recording",
                    self.cassette.name
                ),
                body: Some(format!(
                    "recorded {} messages / {} tools, live {} messages / {} tools{}",
                    recorded.messages.len(),
                    recorded.tools.len(),
                    messages.len(),
                    tools.len(),
                    recorded.settings_note(self.settings.as_ref())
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
            // `#417`: `len()` is bytes, so half of it is regularly *inside* a character — `日本語`
            // is 9 bytes and its midpoint is 4 — and slicing there panics. The split only exists to
            // exercise the two-chunk rendering path, so it is moved to the nearest boundary below.
            let mid = text.floor_char_boundary(text.len() / 2);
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
        patch: &crate::hooks::RequestPatch,
    ) -> Result<(Message, Option<TurnUsage>)> {
        // A recorded run was a no-patch run, and this provider cannot apply one — so refusing is
        // the whole of the honest answer. Dropping it returned the unpatched reply, which hides a
        // live-only patch failure and makes the model look irrational for a reason nothing in the
        // transcript records (`#1408`); `ChatProvider`'s default refuses for the same reason.
        if !patch.is_empty() {
            return Err(Error::provider(format!(
                "a cassette replay cannot apply a request patch ({} set); record the run again \
                 with the hook that sets it, or make the hook observe only",
                patch.describe()
            )));
        }
        // A recording carries no usage numbers, so this one is honest and says so.
        let reply = self.chat_stream(messages, tools, on_delta).await?;
        Ok((reply, None))
    }

    /// The cassette's own answer (`#1409`): a replay is the recorded run, so it sees what the
    /// provider that was recorded saw. Without this the default `false` made
    /// `vision::Choice::plan` refuse a replayed picture turn before this provider was asked.
    fn can_see(&self) -> bool {
        self.cassette.can_see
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
        assert_eq!(cassette.version, CASSETTE_VERSION);
        assert_eq!(cassette.name, "a");
        assert_eq!(cassette.requests.len(), 1);

        let replay = ReplayProvider::new(cassette, None);
        let reply = replay.chat(&messages, &[]).await.unwrap();
        assert_eq!(reply.content.as_deref(), Some("hi there"));
        assert_eq!(replay.remaining(), 0);
    }

    /// `#2333`: a recorder is invisible, usage included. `take_usage` inherited the trait's `None`,
    /// so wrapping a metering provider in a cassette dropped every number a caller read afterwards.
    #[tokio::test]
    async fn a_recorder_reports_the_usage_the_provider_it_wrapped_reported() {
        struct Metered;
        #[async_trait]
        impl ChatProvider for Metered {
            async fn chat(&self, _: &[Message], _: &[ToolSpec]) -> Result<Message> {
                Ok(msg("hi"))
            }

            fn take_usage(&self) -> Option<TurnUsage> {
                Some(TurnUsage {
                    total_tokens: Some(7),
                    ..Default::default()
                })
            }
        }
        let recorder = RecordingProvider::new(Arc::new(Metered));
        recorder.chat(&[Message::user("hello")], &[]).await.unwrap();
        let usage = recorder
            .take_usage()
            .expect("the numbers the wrapped provider measured must survive the recording");
        assert_eq!(usage.total_tokens, Some(7));
    }

    /// `#456`: a cassette holds every message of every request it recorded, so it must not be
    /// readable by everyone on the box. `fs::write` left it at the umask's 0644.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_cassette_is_readable_by_its_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret.cassette.json");
        let inner = Arc::new(Stub {
            replies: vec![msg("hi")],
        });
        let recorder = RecordingProvider::new(inner);
        recorder.chat(&[Message::user("hello")], &[]).await.unwrap();
        recorder.save(&path, "secret").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "a cassette is a secret: mode {mode:o}");
    }

    /// `#456`: the index is a counter, not a fact worth failing a run over. A panic while the guard
    /// was held poisoned it and every later call died on `PoisonError` rather than on anything about
    /// the recording.
    #[tokio::test]
    async fn a_poisoned_index_still_replays() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.cassette.json");
        let inner = Arc::new(Stub {
            replies: vec![msg("hi there")],
        });
        let recorder = RecordingProvider::new(inner);
        let messages = vec![Message::user("hello")];
        recorder.chat(&messages, &[]).await.unwrap();
        recorder.save(&path, "c").unwrap();
        let replay = ReplayProvider::new(Cassette::load(&path).unwrap(), None);
        assert_eq!(replay.remaining(), 1);

        // Poison the index exactly as a panic inside a recording would: take the guard, panic.
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _held = replay.index.lock().unwrap();
            panic!("a panic while the index was held");
        }));
        assert!(poisoned.is_err(), "the guard was held across a panic");
        assert!(replay.index.is_poisoned(), "and it is poisoned");

        assert_eq!(replay.remaining(), 1, "the count survived the poisoning");
        let reply = replay.chat(&messages, &[]).await.unwrap();
        assert_eq!(reply.content.as_deref(), Some("hi there"));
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

        let replay = ReplayProvider::new(Cassette::load(&path).unwrap(), None);
        let err = replay
            .chat(&[Message::user("changed")], &[])
            .await
            .unwrap_err();
        let text = err.to_string();
        assert!(text.contains("diverged at turn 0"), "{text}");
        assert!(text.contains("cassette `b`"), "{text}");
    }

    /// `#2334`: `same_request` keyed on `(messages, tools)` alone, and those do not spell a request.
    /// A cassette recorded against one model at one temperature replayed, silently, under another
    /// configuration: the turn matched and the old reply came back as though the question had not
    /// changed.
    #[tokio::test]
    async fn a_replay_under_another_model_or_temperature_is_a_divergence() {
        /// A provider with settings of its own, so a recording has something to store.
        struct Configured(serde_json::Value);

        #[async_trait]
        impl ChatProvider for Configured {
            async fn chat(&self, _: &[Message], _: &[ToolSpec]) -> Result<Message> {
                Ok(msg("hi"))
            }

            fn request_settings(&self) -> Option<serde_json::Value> {
                Some(self.0.clone())
            }
        }

        let recorded_with = serde_json::json!({"model": "m", "temperature": 0.2});
        let recorder = RecordingProvider::new(Arc::new(Configured(recorded_with.clone())));
        let messages = vec![Message::user("hello")];
        recorder.chat(&messages, &[]).await.unwrap();
        let cassette = Cassette {
            version: CASSETTE_VERSION,
            name: "settings".into(),
            can_see: false,
            requests: recorder.effects(),
        };
        assert_eq!(
            cassette.requests[0].settings.as_ref(),
            Some(&recorded_with),
            "the recording carries what the provider said it would ask with"
        );

        // The same configuration is the same request.
        let replay = ReplayProvider::new(cassette.clone(), Some(recorded_with));
        let reply = replay.chat(&messages, &[]).await.unwrap();
        assert_eq!(reply.content.as_deref(), Some("hi"));

        // Another model is another request — named at the turn, and by the key that changed.
        let replay = ReplayProvider::new(
            cassette.clone(),
            Some(serde_json::json!({"model": "other", "temperature": 0.2})),
        );
        let err = replay.chat(&messages, &[]).await.unwrap_err();
        assert!(err.to_string().contains("diverged at turn 0"), "{err}");
        let body = match &err {
            Error::Provider(crate::error::ProviderFailure::Response { body, .. }) => {
                body.clone().unwrap_or_default()
            }
            other => panic!("expected a provider divergence, got {other}"),
        };
        assert!(body.contains("request settings differ in model"), "{body}");

        // A temperature change is caught by the same comparison.
        let replay = ReplayProvider::new(
            cassette.clone(),
            Some(serde_json::json!({"model": "m", "temperature": 0.7})),
        );
        let err = replay.chat(&messages, &[]).await.unwrap_err();
        assert!(err.to_string().contains("diverged at turn 0"), "{err}");

        // A live provider that cannot say what it would ask with cannot be shown to match a
        // recording that does.
        let replay = ReplayProvider::new(cassette, None);
        let err = replay.chat(&messages, &[]).await.unwrap_err();
        assert!(err.to_string().contains("diverged at turn 0"), "{err}");
    }

    /// `#2334`: a cassette written before the field existed stores no settings, and there is nothing
    /// to compare — so it keeps replaying on `(messages, tools)`, which is what that build checked,
    /// instead of failing every old file.
    #[tokio::test]
    async fn a_cassette_without_settings_replays_on_messages_and_tools() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.cassette.json");
        let inner = Arc::new(Stub {
            replies: vec![msg("hi")],
        });
        let recorder = RecordingProvider::new(inner);
        let messages = vec![Message::user("hello")];
        recorder.chat(&messages, &[]).await.unwrap();
        recorder.save(&path, "old").unwrap();

        // Strip the field exactly as a build that never wrote it would have left it.
        let mut json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        for request in json["requests"].as_array_mut().unwrap() {
            request.as_object_mut().unwrap().remove("settings");
        }
        std::fs::write(&path, serde_json::to_string(&json).unwrap()).unwrap();

        let old = Cassette::load(&path).unwrap();
        assert!(
            old.requests[0].settings.is_none(),
            "an absent setting is not a setting"
        );
        let replay = ReplayProvider::new(old, Some(serde_json::json!({"model": "other"})));
        let reply = replay.chat(&messages, &[]).await.unwrap();
        assert_eq!(reply.content.as_deref(), Some("hi"));
    }

    /// `#2468`: the settings `OpenAiProvider::request_settings` stores left out `stream`,
    /// `stream_usage`, `send_reasoning` and `tool_images` — all of which change the wire request
    /// but none of which `request_body(&[], &[])` can see — so a recording made under one setting
    /// replayed under another without reporting a divergence.
    #[tokio::test]
    async fn a_replay_under_another_stream_or_tool_images_setting_is_a_divergence() {
        let config = |stream: bool| crate::config::ProviderConfig {
            base_url: "http://h/v1".into(),
            model: "m".into(),
            api_key: Some("k".into()),
            stream,
            ..crate::config::ProviderConfig::default()
        };
        let plain = crate::provider::OpenAiProvider::new(&config(false)).unwrap();
        let streamed = crate::provider::OpenAiProvider::new(&config(true)).unwrap();
        let mut native_config = config(false);
        native_config.tool_images = crate::config::ToolImages::Native;
        let native = crate::provider::OpenAiProvider::new(&native_config).unwrap();

        let messages = vec![Message::user("hello")];
        let cassette = Cassette {
            version: CASSETTE_VERSION,
            name: "stream".into(),
            can_see: false,
            requests: vec![RecordedRequest {
                messages: messages.clone(),
                tools: Vec::new(),
                settings: plain.request_settings(),
                reply: msg("hi"),
            }],
        };

        // The same configuration replays the recorded turn.
        let replay = ReplayProvider::new(cassette.clone(), plain.request_settings());
        assert_eq!(
            replay
                .chat(&messages, &[])
                .await
                .unwrap()
                .content
                .as_deref(),
            Some("hi")
        );

        // Streaming instead of not, and the other picture placement, are other requests:
        // the settings note rides in the failure's body, not its message.
        for (changed, key) in [
            (streamed.request_settings(), "stream"),
            (native.request_settings(), "tool_images"),
        ] {
            let replay = ReplayProvider::new(cassette.clone(), changed);
            let err = replay.chat(&messages, &[]).await.unwrap_err();
            let text = err.to_string();
            assert!(text.contains("diverged at turn 0"), "{text}");
            match &err {
                crate::error::Error::Provider(crate::error::ProviderFailure::Response {
                    body,
                    ..
                }) => {
                    assert!(
                        body.as_deref().is_some_and(
                            |b| b.contains(&format!("request settings differ in {key}"))
                        ),
                        "{body:?}"
                    )
                }
                other => panic!("expected a provider response failure, got {other:?}"),
            }
        }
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
        let replay = ReplayProvider::new(
            Cassette {
                version: CASSETTE_VERSION,
                name: "c".into(),
                can_see: false,
                requests: effects,
            },
            None,
        );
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
            version: CASSETTE_VERSION,
            name: "d".into(),
            can_see: false,
            requests: recorder.effects(),
        };
        let replay = ReplayProvider::new(cassette, None);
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

    /// `#417`: the two-chunk split took `text.len() / 2`, and `len()` is bytes — a reply in any
    /// non-ASCII script lands that midpoint inside a character regularly (`日本語` is 9 bytes, so
    /// the midpoint is 4) and the slice panicted. Every recorded reply in that script crashed
    /// `--replay-cassette`.
    #[tokio::test]
    async fn replay_splits_a_reply_at_a_character_boundary() {
        let inner = Arc::new(Stub {
            replies: vec![msg("日本語")],
        });
        let recorder = RecordingProvider::new(inner);
        recorder.chat(&[Message::user("hi")], &[]).await.unwrap();
        let cassette = Cassette {
            version: CASSETTE_VERSION,
            name: "d".into(),
            can_see: false,
            requests: recorder.effects(),
        };
        let replay = ReplayProvider::new(cassette, None);
        let deltas = std::sync::Mutex::new(Vec::new());
        let collected = |d: crate::stream::Delta| deltas.lock().unwrap().push(d);
        let reply = replay
            .chat_stream(&[Message::user("hi")], &[], &collected)
            .await
            .expect("a reply in a non-ASCII script is not a slice error");
        assert_eq!(reply.content.as_deref(), Some("日本語"));
        let text: String = deltas
            .into_inner()
            .unwrap()
            .iter()
            .filter_map(|d| match d {
                crate::stream::Delta::Text(t) => Some(t.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "日本語", "the chunks still add up to the reply");
    }

    #[tokio::test]
    async fn recorded_tool_calls_are_not_lost() {
        let inner = Arc::new(Stub {
            replies: vec![tool_call("read_file", "{\"path\":\"a\"}")],
        });
        let recorder = RecordingProvider::new(inner);
        recorder.chat(&[Message::user("hi")], &[]).await.unwrap();
        let cassette = Cassette {
            version: CASSETTE_VERSION,
            name: "e".into(),
            can_see: false,
            requests: recorder.effects(),
        };
        assert_eq!(cassette.requests[0].reply.tool_calls.len(), 1);
        let replay = ReplayProvider::new(cassette, None);
        let reply = replay.chat(&[Message::user("hi")], &[]).await.unwrap();
        assert_eq!(reply.tool_calls.len(), 1);
        assert_eq!(reply.tool_calls[0].function.name, "read_file");
    }

    /// `#375`: a cassette is a fixture that gets committed. A screenshot in one is megabytes in a
    /// diff, a repository that grows on every re-record, and a person's picture in version control.
    /// What replay actually needs is to notice the picture changed, so the payload is stored as a
    /// length and a digest.
    #[tokio::test]
    async fn a_picture_is_recorded_as_a_digest_and_still_catches_a_different_one() {
        let png = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8DwHwAFAAH/q842iQAAAABJRU5ErkJggg==";
        let shot = |url: &str| {
            Message::user("what is this?").with_image(crate::message::ImagePart::new(
                "shot.png",
                "image/png",
                url,
            ))
        };
        let inner = Arc::new(Stub {
            replies: vec![msg("a red square")],
        });
        let recorder = RecordingProvider::new(inner);
        let live = shot(png);
        recorder
            .chat(std::slice::from_ref(&live), &[])
            .await
            .unwrap();
        let cassette = Cassette {
            version: CASSETTE_VERSION,
            name: "p".into(),
            can_see: false,
            requests: recorder.effects(),
        };

        let json = serde_json::to_string(&cassette).unwrap();
        assert!(
            !json.contains("iVBORw0KGgo"),
            "the picture's bytes are not in the file: {json}"
        );
        assert!(json.contains("stubbed:image/png;len="), "{json}");
        assert!(json.contains("sha256="), "{json}");

        // The same picture replays, because the digest matches.
        let replay = ReplayProvider::new(cassette.clone(), None);
        replay.chat(&[live], &[]).await.unwrap();

        // A different picture is a divergence, named at the turn — not a silent pass on the
        // strength of "a picture was attached".
        let replay = ReplayProvider::new(cassette, None);
        let other = shot("data:image/png;base64,iVBORw0KGgo=");
        let err = replay.chat(&[other], &[]).await.unwrap_err();
        assert!(err.to_string().contains("diverged at turn 0"), "{err}");

        // And a stub can never be sent as a picture by mistake.
        assert!(
            crate::message::ImagePart::from_data_url("shot.png", &stub(png)).is_err(),
            "a stubbed part is not a data URL"
        );
    }

    /// A provider that claims vision, so a recording has something to record (`#1409`).
    struct VisionStub;

    #[async_trait]
    impl ChatProvider for VisionStub {
        async fn chat(&self, _: &[Message], _: &[ToolSpec]) -> Result<Message> {
            Ok(msg("a red square"))
        }

        fn can_see(&self) -> bool {
            true
        }
    }

    /// `#1409`: `ReplayProvider` inherited the default `can_see() == false`, so
    /// `vision::Choice::plan` refused a replayed picture turn *before* the provider was asked,
    /// and a run recorded against a vision model could not be replayed at all. The cassette now
    /// carries what the recorded provider said, and the replay answers with it.
    #[tokio::test]
    async fn a_replay_sees_what_the_recording_could_see() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v.cassette.json");
        let recorder = RecordingProvider::new(Arc::new(VisionStub));
        recorder.chat(&[Message::user("look")], &[]).await.unwrap();
        recorder.save(&path, "v").unwrap();

        let recorded = Cassette::load(&path).unwrap();
        assert!(recorded.can_see, "the recording says what made it");
        assert!(
            ReplayProvider::new(recorded, None).can_see(),
            "a replayed vision run is not refused for being a replay"
        );

        // A cassette written before the field existed still loads, with the answer that build
        // gave — which is what it did.
        let mut json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        json.as_object_mut().unwrap().remove("can_see");
        std::fs::write(&path, serde_json::to_string(&json).unwrap()).unwrap();
        let old = Cassette::load(&path).unwrap();
        assert!(!old.can_see, "an absent claim is not a claim");
        assert!(!ReplayProvider::new(old, None).can_see());
    }

    /// `#1408`: a patched replay dropped the patch and returned the unpatched reply, so a
    /// patch that only fails live was hidden and the replayed run was not the run it replayed.
    /// It refuses instead, on the same terms as `ChatProvider`'s default.
    #[tokio::test]
    async fn a_patched_replay_refuses_the_patch_it_cannot_apply() {
        let recorder = RecordingProvider::new(Arc::new(Stub {
            replies: vec![msg("hello")],
        }));
        recorder.chat(&[Message::user("hi")], &[]).await.unwrap();
        let effects = recorder.effects();
        let sink = |_: crate::stream::Delta| {};
        let patch = crate::hooks::RequestPatch {
            temperature: Some(0.2),
            ..Default::default()
        };

        let replay = ReplayProvider::new(
            Cassette {
                version: CASSETTE_VERSION,
                name: "patched".into(),
                can_see: false,
                requests: effects.clone(),
            },
            None,
        );
        let err = replay
            .chat_stream_patched(&[Message::user("hi")], &[], &sink, &patch)
            .await
            .unwrap_err();
        let text = err.to_string();
        assert!(text.contains("cannot apply a request patch"), "{text}");
        assert!(
            text.contains("temperature"),
            "it names what was set: {text}"
        );

        // An empty patch *is* an unpatched run, and a recorded run was exactly that.
        let replay = ReplayProvider::new(
            Cassette {
                version: CASSETTE_VERSION,
                name: "patched".into(),
                can_see: false,
                requests: effects,
            },
            None,
        );
        let (reply, usage) = replay
            .chat_stream_patched(
                &[Message::user("hi")],
                &[],
                &sink,
                &crate::hooks::RequestPatch::default(),
            )
            .await
            .unwrap();
        assert_eq!(reply.content.as_deref(), Some("hello"));
        assert!(usage.is_none(), "a recording carries no usage");
    }

    /// `#2191`: a patched turn was recorded as if it were unpatched, and the settings a cassette
    /// stores are the provider's standing ones — so replaying that cassette through
    /// `chat`/`chat_stream` returned a reply only the patch could have produced. Recording refuses a
    /// patch now, as playback does, and refuses it before asking the provider, so no cassette is
    /// written around a call it cannot describe.
    #[tokio::test]
    async fn a_patched_recording_refuses_the_patch_it_cannot_store() {
        /// A provider that would happily take a patch — so the refusal is the recorder's, not the
        /// trait default's.
        struct AcceptsPatch(std::sync::atomic::AtomicUsize);

        #[async_trait]
        impl ChatProvider for AcceptsPatch {
            async fn chat(&self, _: &[Message], _: &[ToolSpec]) -> Result<Message> {
                Ok(msg("hello"))
            }

            async fn chat_stream_patched(
                &self,
                _: &[Message],
                _: &[ToolSpec],
                _: DeltaFn<'_>,
                _: &crate::hooks::RequestPatch,
            ) -> Result<(Message, Option<crate::usage::TurnUsage>)> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok((msg("hello"), None))
            }
        }

        let inner = Arc::new(AcceptsPatch(std::sync::atomic::AtomicUsize::new(0)));
        let recorder = RecordingProvider::new(inner.clone());
        let sink = |_: crate::stream::Delta| {};
        let patch = crate::hooks::RequestPatch {
            temperature: Some(0.2),
            ..Default::default()
        };
        let err = recorder
            .chat_stream_patched(&[Message::user("hi")], &[], &sink, &patch)
            .await
            .unwrap_err();
        let text = err.to_string();
        assert!(text.contains("cannot store a request patch"), "{text}");
        assert!(
            text.contains("temperature"),
            "it names what was set: {text}"
        );
        assert_eq!(
            inner.0.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the provider was never asked"
        );

        // An empty patch *is* an unpatched run, and that one records like any other turn.
        let (reply, usage) = recorder
            .chat_stream_patched(
                &[Message::user("hi")],
                &[],
                &sink,
                &crate::hooks::RequestPatch::default(),
            )
            .await
            .unwrap();
        assert_eq!(reply.content.as_deref(), Some("hello"));
        assert!(usage.is_none());
        assert_eq!(recorder.effects().len(), 1);
    }
}
