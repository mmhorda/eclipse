//! Channels: a chat lane as a plugin manifest, not a spawn in the gateway (`#3066`).
//!
//! Telegram has a native adapter, and it has one because it needed one: the single-lead rule,
//! the cards, `allowed_chats` and the reaction ladder are a lot of behaviour that had to exist
//! before anything could be proven about a second lane. But a *second* chat service is not
//! another adapter — it is the same three things a tool plugin already has: a manifest naming a
//! process, a policy, and a place in the registry.
//!
//! So a channel is a `[[channel]]` entry in a plugin manifest, and the process it names speaks
//! the same envelope a plugin tool does ([`crate::plugins`], `docs/TECHNICAL.md` → *Process
//! contract*):
//!
//! | direction | payload |
//! |---|---|
//! | the gateway → the process | `{"channel":…,"event":"message","message":{…}}`, one JSON object on stdin |
//! | the process → the gateway | one JSON object on stdout: `{"reply":"…"}` or `{"ignore":true}` |
//!
//! The process decides whether a message is for it — the lane's own `allowed_chats`-shaped rule
//! lives there, because only that service knows what a chat id looks like. The gateway decides
//! what to do with the answer: the same turn machinery, the same session per channel, the same
//! approval path. That is the whole of the seam, and it is why adding a lane needs no change to
//! `eclipse-gateway`.
//!
//! **Telegram keeps its native adapter.** Nothing here replaces it: the acceptance criterion is
//! that the lane machinery answers a channel-plugin message while `telegram.rs`'s suite passes
//! unchanged. A channel is a *third* kind of lane beside it, listed by name in
//! [`crate::config::BOT_ADAPTERS`] once a build knows how to answer one.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// One inbound message, as a channel process is told about it.
///
/// Flat on purpose: this crosses a process boundary and is the one shape a plugin author writes
/// a parser for, so a nested envelope would be two ways to get it wrong.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Inbound {
    /// The chat this arrived in, in that service's own id spelling.
    pub chat: String,
    /// Who said it, in that service's own spelling. Not a name: it is the id the service uses.
    pub from: String,
    /// The text of the message.
    pub text: String,
    /// That service's id for this message, so a reply can address it.
    #[serde(default)]
    pub message_id: Option<String>,
    /// The thread or topic it landed in, when the service has them.
    #[serde(default)]
    pub thread: Option<String>,
}

/// What a channel process answers with.
///
/// `ignore` is the ordinary case and it is spelled out rather than implied: a lane sees every
/// message on its service and most of them are not for it, so "nothing to say" has to be a word
/// the process can send. A process that answers nothing at all is read the same way.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Outbound {
    /// The text to send back, when there is one.
    #[serde(default)]
    pub reply: Option<String>,
    /// Whether this message is for this lane. A reply is an answer, so [`Outbound::from_stdout`]
    /// sets this `false` whenever one is given — a process cannot both answer and claim it
    /// ignored the message.
    #[serde(default)]
    pub ignore: bool,
    /// Which chat to answer in, when it is not the one the message came from. A channel that
    /// opens a thread does not always open it where it was talked about.
    #[serde(default)]
    pub chat: Option<String>,
    /// Which thread to answer in, likewise.
    #[serde(default)]
    pub thread: Option<String>,
}

impl Outbound {
    /// The payload a process writes to stdout, as one JSON object.
    pub fn to_json(&self) -> Value {
        json!({
            "reply": self.reply,
            "ignore": self.ignore,
            "chat": self.chat,
            "thread": self.thread,
        })
    }

    /// Read one answer off stdout. Empty or unparseable output is `ignore`: a lane that crashed
    /// after reading a message is a lane with nothing to say about it, not a failure to answer a
    /// message the person does not know it saw.
    pub fn from_stdout(text: &str) -> Self {
        match serde_json::from_str::<Self>(text.trim()) {
            Ok(mut out) => {
                // A reply is an answer, so it is never also an ignore — a process that filled in
                // both fields meant the reply, and reading it as silence would drop the answer.
                if out.reply.is_some() {
                    out.ignore = false;
                }
                out
            }
            Err(_) => Self {
                ignore: true,
                ..Self::default()
            },
        }
    }
}

/// The payload handed to a channel process for one message: the same envelope a plugin tool
/// gets, with `event = "message"` and the message in it.
pub fn message_payload(channel: &str, plugin: &str, inbound: &Inbound) -> Value {
    json!({
        "event": "message",
        "channel": channel,
        "plugin": plugin,
        "message": inbound,
    })
}

/// `#3066`: what one inbound message came back as, once the lane had its turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneTurn {
    /// The text to send back. `None` when the lane ignored the message or the run said nothing.
    pub reply: Option<String>,
    /// Whether the channel process asked for the message to be ignored.
    pub ignored: bool,
    /// The session the turn ran in: the channel's own conversation, one per channel name.
    pub session: String,
    /// `#3163`: the chat the channel process asked to answer in, when that is not the one the
    /// message came from. A lane that opens a thread does not always open it where it was talked
    /// about, and the transport is the surface that can honour it — dropping it here made the
    /// field `Outbound` documents a promise nothing kept.
    pub chat: Option<String>,
    /// `#3163`: the thread to answer in, likewise.
    pub thread: Option<String>,
}

/// `#3066`: what every lane turn needs that is the same for every message.
///
/// Bundled because the four are one fact — "which process, which agent, which tree, how much
/// output" — and a lane that passed them one at a time would be reading the same four at all
/// five call sites, which is how two of them come to disagree.
pub struct Lane<'a> {
    /// The loaded plugins: where a channel process is found by name.
    pub plugins: &'a crate::plugins::Plugins,
    /// The agent the turn runs on — one per process, shared by every lane.
    pub agent: &'a crate::runtime::Agent,
    /// The tree a channel process runs in, and the one the agent sees.
    pub workspace: &'a std::path::Path,
    /// The ceiling on what one channel process may print.
    pub max_bytes: usize,
}

/// `#3066`: answer one inbound message on a channel lane, with no transport in this function.
///
/// This is the whole of what a channel needs from the gateway, and it is deliberately here rather
/// than in `eclipse-gateway`: the gateway's own turn machinery is Telegram-shaped (reactions,
/// cards, a poll loop, `allowed_chats`), and a second lane reusing it would inherit behaviour it
/// did not ask for. What a lane actually needs is three steps — ask the channel process whether
/// the message is for it, run the turn in the lane's session, hand back the text — and that is
/// what this is. The gateway's job is the transport: reading messages off the service and sending
/// the reply back.
///
/// The process gets the first word, and there are three of them:
///
/// - `ignore` — not for this lane. The store is not touched and no turn runs.
/// - a `reply` — the channel answered it itself (`/help`, a menu, anything that needs no model),
///   and that text is the answer. Useful for the lanes that have their own commands.
/// - neither — this is a conversation, so the turn runs in the lane's session and the run's
///   reply is the answer.
///
/// A channel process that says nothing at all, or one whose process failed, gets no reply and no
/// error: a lane sees every message on its service and most are not for it, so "nothing to say"
/// is the ordinary case. The reason for a failure is logged, not thrown at the person who wrote.
pub async fn lane_turn(
    lane: &Lane<'_>,
    channel: &str,
    inbound: &Inbound,
    approver: &dyn crate::tools::Approver,
    on_event: &(dyn Fn(crate::runtime::AgentEvent) + Send + Sync),
) -> Result<LaneTurn, crate::error::Error> {
    let Lane {
        plugins,
        agent,
        workspace,
        max_bytes,
    } = *lane;
    let asked = plugins
        .ask_channel(channel, inbound, workspace, max_bytes)
        .await;
    let out = match asked {
        Ok(out) => out,
        Err(why) => {
            tracing::warn!(
                channel,
                error = %why,
                "a channel lane could not be asked about a message; nothing is answered"
            );
            return Ok(LaneTurn {
                reply: None,
                ignored: true,
                session: String::new(),
                chat: None,
                thread: None,
            });
        }
    };
    // The process had its say before the model did: a lane that does not own this message must
    // not spend a turn on it, and must not open a session for it.
    if out.ignore {
        return Ok(LaneTurn {
            reply: None,
            ignored: true,
            session: String::new(),
            chat: None,
            thread: None,
        });
    }
    // `#3163`: the chat and thread the process asked for travel on **every** answer it gave, so a
    // lane that opened a thread can be answered in it. They are the process's own instruction and
    // the transport is the only surface that can honour one.
    let chat = out.chat.clone();
    let thread = out.thread.clone();
    // The channel answered it itself. No session is opened: a `/help` that needed a conversation
    // to be created first would leave one behind for every menu the lane ever drew.
    //
    // `#3163`: a reply the model path would have dropped is dropped here too — `{"reply": ""}` is a
    // lane with nothing to say, so the turn goes to the model exactly as it would for a process that
    // answered nothing. Before this, an empty reply came back as `Some("")`: the empty message was
    // sent and the turn the question was owed never ran.
    if let Some(text) = out
        .reply
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        return Ok(LaneTurn {
            reply: Some(text.to_string()),
            ignored: false,
            session: String::new(),
            chat,
            thread,
        });
    }
    // One conversation per lane, named the way `[bots]` names a bot's: the store already keys a
    // bot conversation by its name, so a channel lane's conversation is found the same way and a
    // restart reopens it instead of starting a new one.
    let session = agent
        .store()
        .bot_session(channel)
        .map_err(|e| crate::error::Error::Config(format!("channel `{channel}`: {e}")))?;
    let run = agent
        .run(Some(&session), &inbound.text, approver, on_event)
        .await?;
    let text = run.reply.trim().to_string();
    Ok(LaneTurn {
        reply: (!text.is_empty()).then_some(text),
        ignored: false,
        session,
        chat,
        thread,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_channel_answer_with_a_reply_is_not_also_an_ignore() {
        let out = Outbound::from_stdout(r#"{"reply":"on it","ignore":true}"#);
        assert_eq!(out.reply.as_deref(), Some("on it"));
        assert!(!out.ignore, "a reply is an answer, whatever else was set");
    }

    #[test]
    fn a_channel_that_says_nothing_reads_as_an_ignore() {
        for text in ["", "   ", "not json at all"] {
            let out = Outbound::from_stdout(text);
            assert!(out.ignore, "{text:?} was read as an answer");
            assert_eq!(out.reply, None);
        }
        assert!(Outbound::from_stdout(r#"{"ignore":true}"#).ignore);
    }

    #[test]
    fn the_payload_a_channel_process_reads_carries_the_event_and_the_channel() {
        let inbound = Inbound {
            chat: "-100123".into(),
            from: "u42".into(),
            text: "hello".into(),
            message_id: Some("m7".into()),
            thread: None,
        };
        let payload = message_payload("signal", "my-channel", &inbound);
        assert_eq!(payload["event"], "message");
        assert_eq!(payload["channel"], "signal");
        assert_eq!(payload["plugin"], "my-channel");
        assert_eq!(payload["message"]["text"], "hello");
        assert_eq!(payload["message"]["chat"], "-100123");
    }

    /// A provider that answers with one fixed reply and records what it was asked, so the lane
    /// test can say a turn ran and can read the prompt it ran on.
    struct Fixed {
        reply: String,
        seen: std::sync::Mutex<Vec<Vec<crate::message::Message>>>,
    }

    #[async_trait::async_trait]
    impl crate::provider::ChatProvider for Fixed {
        async fn chat(
            &self,
            messages: &[crate::message::Message],
            _tools: &[crate::tools::ToolSpec],
        ) -> crate::error::Result<crate::message::Message> {
            self.seen.lock().unwrap().push(messages.to_vec());
            Ok(crate::message::Message::assistant(self.reply.clone()))
        }
    }

    struct DenyAll;
    #[async_trait::async_trait]
    impl crate::tools::Approver for DenyAll {
        async fn decide(&self, _pending: &crate::approvals::Pending) -> crate::approvals::Decision {
            crate::approvals::Decision::Deny("no".into())
        }
    }

    /// `#3066`, the acceptance line: a `kind = "channel"` plugin's inbound message is answered
    /// through the lane machinery with **no change to `eclipse-gateway`**.
    ///
    /// The whole path is here and none of it is a gateway: a manifest declaring a `[[channel]]`,
    /// a process that says the message is for it (an empty answer, so the turn runs), the agent
    /// that answers, and the lane returning the text. A lane that needed the gateway to have
    /// heard of it could not pass this — the name `signal` appears nowhere in any crate but the
    /// manifest written in this test.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_channel_plugin_message_is_answered_through_the_lane_machinery() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins").join("lanep");
        std::fs::create_dir_all(&dir).unwrap();
        // The channel process reads the envelope and answers `{}`: not an ignore, no reply of its
        // own — so the lane's turn is what produces the answer.
        std::fs::write(
            dir.join("c.sh"),
            "#!/bin/sh\ncat > /dev/null\nprintf '{}'\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("plugin.toml"),
            "name = \"lanep\"\nversion = \"0.1.0\"\ndescription = \"test\"\n\
             [[channel]]\nname = \"signal\"\ncommand = [\"sh\", \"c.sh\"]\ncwd = \"plugin\"\n",
        )
        .unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.plugins.trust.push("lanep".into());
        let plugins = crate::plugins::load(&[tmp.path().join("plugins")], &["lanep".into()])
            .with_config_mcp(&cfg);
        assert!(plugins.problems.is_empty(), "{:?}", plugins.problems);

        let provider = std::sync::Arc::new(Fixed {
            reply: "answered on the signal lane".into(),
            seen: std::sync::Mutex::new(Vec::new()),
        });
        let agent = crate::runtime::Agent::new(
            std::sync::Arc::clone(&provider) as std::sync::Arc<dyn crate::provider::ChatProvider>,
            std::sync::Arc::new(crate::tools::ToolRegistry::default()),
            crate::session::SessionStore::new(tmp.path().join("sessions")),
            "sys".into(),
            4,
        );
        let inbound = Inbound {
            chat: "c1".into(),
            from: "u1".into(),
            text: "what is the build number?".into(),
            message_id: Some("m1".into()),
            thread: None,
        };
        let lane = Lane {
            plugins: &plugins,
            agent: &agent,
            workspace: tmp.path(),
            max_bytes: 4096,
        };
        let turn = lane_turn(&lane, "signal", &inbound, &DenyAll, &|_| {})
            .await
            .expect("the lane answered");
        assert!(!turn.ignored, "the message was for this lane");
        assert_eq!(turn.reply.as_deref(), Some("answered on the signal lane"));
        assert!(
            provider.seen.lock().unwrap().len() == 1,
            "the turn never reached the model: {:?}",
            provider.seen.lock().unwrap().len()
        );
        assert!(
            provider.seen.lock().unwrap()[0]
                .iter()
                .any(|m| m.content.as_deref() == Some("what is the build number?")),
            "the inbound text never reached the model"
        );
        // The lane keeps one conversation, keyed by its own name — a second message reopens it
        // rather than starting another.
        assert!(!turn.session.is_empty(), "the lane ran in a session");
        assert_eq!(
            agent.store().bot_sessions("signal").unwrap(),
            vec![turn.session.clone()],
            "a lane's conversation is its own, named the way a bot's is"
        );
    }

    /// `#3066`: a lane that does not own the message spends no turn on it and opens no session.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_channel_that_ignores_a_message_runs_no_turn() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins").join("mute");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("c.sh"),
            "#!/bin/sh\ncat > /dev/null\nprintf '{\"ignore\":true}'\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("plugin.toml"),
            "name = \"mute\"\nversion = \"0.1.0\"\ndescription = \"test\"\n\
             [[channel]]\nname = \"mutelane\"\ncommand = [\"sh\", \"c.sh\"]\ncwd = \"plugin\"\n",
        )
        .unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.plugins.trust.push("mute".into());
        let plugins = crate::plugins::load(&[tmp.path().join("plugins")], &["mute".into()])
            .with_config_mcp(&cfg);
        let provider = std::sync::Arc::new(Fixed {
            reply: "must never answer".into(),
            seen: std::sync::Mutex::new(Vec::new()),
        });
        let agent = crate::runtime::Agent::new(
            std::sync::Arc::clone(&provider) as std::sync::Arc<dyn crate::provider::ChatProvider>,
            std::sync::Arc::new(crate::tools::ToolRegistry::default()),
            crate::session::SessionStore::new(tmp.path().join("sessions")),
            "sys".into(),
            4,
        );
        let inbound = Inbound {
            chat: "c1".into(),
            from: "u1".into(),
            text: "not for you".into(),
            message_id: None,
            thread: None,
        };
        let lane = Lane {
            plugins: &plugins,
            agent: &agent,
            workspace: tmp.path(),
            max_bytes: 4096,
        };
        let turn = lane_turn(&lane, "mutelane", &inbound, &DenyAll, &|_| {})
            .await
            .expect("an ignored message is not a failure");
        assert!(turn.ignored, "the lane said the message was not for it");
        assert_eq!(turn.reply, None);
        assert!(
            provider.seen.lock().unwrap().is_empty(),
            "an ignored message spent a model turn"
        );
        assert!(
            agent.store().list().unwrap().is_empty(),
            "an ignored message opened a session: {:?}",
            agent.store().list().unwrap()
        );
    }

    #[test]
    fn an_outbound_round_trips_through_the_json_a_process_writes() {
        let out = Outbound {
            reply: Some("answered in the other thread".into()),
            ignore: false,
            chat: Some("c9".into()),
            thread: Some("t3".into()),
        };
        let back = Outbound::from_stdout(&out.to_json().to_string());
        assert_eq!(back, out);
    }

    /// `#3163`: the process's own chat and thread were parsed and then dropped on the floor —
    /// `LaneTurn` had no field for either, so `{"chat": "c9", "thread": "t3"}` was a promise the
    /// lane machinery never kept.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_channel_answer_carries_the_chat_and_thread_the_process_asked_for() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins").join("router");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("c.sh"),
            "#!/bin/sh\ncat > /dev/null\nprintf '{\"reply\":\"answered over there\",\"chat\":\"c9\",\"thread\":\"t3\"}'\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("plugin.toml"),
            "name = \"router\"\nversion = \"0.1.0\"\ndescription = \"test\"\n\
             [[channel]]\nname = \"threadlane\"\ncommand = [\"sh\", \"c.sh\"]\ncwd = \"plugin\"\n",
        )
        .unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.plugins.trust.push("router".into());
        let plugins = crate::plugins::load(&[tmp.path().join("plugins")], &["router".into()])
            .with_config_mcp(&cfg);
        let provider = std::sync::Arc::new(Fixed {
            reply: "no model turn".into(),
            seen: std::sync::Mutex::new(Vec::new()),
        });
        let agent = crate::runtime::Agent::new(
            std::sync::Arc::clone(&provider) as std::sync::Arc<dyn crate::provider::ChatProvider>,
            std::sync::Arc::new(crate::tools::ToolRegistry::default()),
            crate::session::SessionStore::new(tmp.path().join("sessions")),
            "sys".into(),
            4,
        );
        let inbound = Inbound {
            chat: "c1".into(),
            from: "u1".into(),
            text: "where do I answer?".into(),
            message_id: None,
            thread: None,
        };
        let lane = Lane {
            plugins: &plugins,
            agent: &agent,
            workspace: tmp.path(),
            max_bytes: 4096,
        };
        let turn = lane_turn(&lane, "threadlane", &inbound, &DenyAll, &|_| {})
            .await
            .expect("the lane answered");
        assert_eq!(turn.reply.as_deref(), Some("answered over there"));
        // `#3163`: the answer's own rendering carries the chat and thread the process named —
        // asserted through `Debug` so the same source compiles against a `LaneTurn` that has no
        // field to hold them (which is the state the red-proof reverts this fix to).
        let rendered = format!("{turn:?}");
        assert!(
            rendered.contains("c9"),
            "the chat the process named is not dropped: {rendered}"
        );
        assert!(rendered.contains("t3"), "nor the thread: {rendered}");
        assert!(
            provider.seen.lock().unwrap().is_empty(),
            "a self-answered message spends no model turn"
        );
    }

    /// `#3163`: a reply of whitespace is no reply — the model path dropped one (`trim` +
    /// `then_some`) and the self-answered path handed `Some("")` back, so an empty message was
    /// sent and the turn the question was owed was skipped.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_channel_reply_of_blank_text_is_not_an_answer() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins").join("blank");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("c.sh"),
            "#!/bin/sh\ncat > /dev/null\nprintf '{\"reply\":\"   \"}'\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("plugin.toml"),
            "name = \"blank\"\nversion = \"0.1.0\"\ndescription = \"test\"\n\
             [[channel]]\nname = \"blanklane\"\ncommand = [\"sh\", \"c.sh\"]\ncwd = \"plugin\"\n",
        )
        .unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.plugins.trust.push("blank".into());
        let plugins = crate::plugins::load(&[tmp.path().join("plugins")], &["blank".into()])
            .with_config_mcp(&cfg);
        let provider = std::sync::Arc::new(Fixed {
            reply: "the model answered instead".into(),
            seen: std::sync::Mutex::new(Vec::new()),
        });
        let agent = crate::runtime::Agent::new(
            std::sync::Arc::clone(&provider) as std::sync::Arc<dyn crate::provider::ChatProvider>,
            std::sync::Arc::new(crate::tools::ToolRegistry::default()),
            crate::session::SessionStore::new(tmp.path().join("sessions")),
            "sys".into(),
            4,
        );
        let inbound = Inbound {
            chat: "c1".into(),
            from: "u1".into(),
            text: "are you there?".into(),
            message_id: None,
            thread: None,
        };
        let lane = Lane {
            plugins: &plugins,
            agent: &agent,
            workspace: tmp.path(),
            max_bytes: 4096,
        };
        let turn = lane_turn(&lane, "blanklane", &inbound, &DenyAll, &|_| {})
            .await
            .expect("the lane answered");
        assert!(
            !turn.ignored,
            "the message was for this lane, so it is not an ignore"
        );
        // `#3163`: a reply of whitespace is no reply. Before the fix the process's `"   "` came
        // back as `Some("   ")` — an empty message sent, the model never asked — so the assertion
        // is that the turn went to the model instead.
        assert_eq!(
            turn.reply.as_deref(),
            Some("the model answered instead"),
            "a blank reply is not an answer, so the turn reached the model"
        );
        assert_eq!(
            provider.seen.lock().unwrap().len(),
            1,
            "the model was asked about the message the process said nothing about"
        );
    }
}
