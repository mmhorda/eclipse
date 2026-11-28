//! The agent runtime: model <-> tool loop with session persistence.

use crate::config::{process_env, Config, EnvFn};
use crate::error::{Error, Result};
use crate::message::Message;
use crate::provider::{ChatProvider, OpenAiProvider};
use crate::session::SessionStore;
use crate::tools::{Approver, ToolRegistry};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Progress notifications emitted while a prompt is being processed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentEvent {
    ToolCall {
        name: String,
        arguments: String,
    },
    ToolResult {
        name: String,
        output: String,
        is_error: bool,
    },
    /// A piece of assistant text, as generated. Only sent by streaming providers; may be
    /// followed by tool calls instead of a final [`Message`](Self::Message).
    Delta(String),
    /// Complete assistant text for this turn (always sent, streamed or not).
    Message(String),
    /// Older turns were left out of the request to respect
    /// `provider.context_budget_tokens`. Sent when the amount changes, not on every call.
    ContextTrimmed {
        turns: usize,
        messages: usize,
    },
}

#[derive(Debug, Clone)]
pub struct RunResult {
    pub session_id: String,
    pub reply: String,
}

pub struct Agent {
    provider: Arc<dyn ChatProvider>,
    tools: Arc<ToolRegistry>,
    store: SessionStore,
    system_prompt: String,
    max_iterations: usize,
    context_budget_tokens: usize,
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl Agent {
    pub fn new(
        provider: Arc<dyn ChatProvider>,
        tools: Arc<ToolRegistry>,
        store: SessionStore,
        system_prompt: String,
        max_iterations: usize,
    ) -> Self {
        Self {
            provider,
            tools,
            store,
            system_prompt,
            max_iterations: max_iterations.max(1),
            context_budget_tokens: 0,
            locks: Mutex::default(),
        }
    }

    /// Bound each request to roughly this many estimated tokens (0 = no limit); see
    /// [`crate::context`].
    pub fn with_context_budget(mut self, tokens: usize) -> Self {
        self.context_budget_tokens = tokens;
        self
    }

    pub fn from_config(cfg: &Config) -> Result<Self> {
        Self::from_config_with_env(cfg, &process_env)
    }

    pub fn from_config_with_env(cfg: &Config, env: EnvFn) -> Result<Self> {
        cfg.require_provider()?;
        let provider = OpenAiProvider::new(&cfg.provider)?;
        let tools = ToolRegistry::from_config(&cfg.tools, cfg.workspace_root(env));
        let store = SessionStore::new(cfg.sessions_dir(env)?);
        Ok(Self::new(
            Arc::new(provider),
            Arc::new(tools),
            store,
            cfg.agent.system_prompt.clone(),
            cfg.agent.max_iterations,
        )
        .with_context_budget(cfg.provider.context_budget_tokens))
    }

    pub fn store(&self) -> &SessionStore {
        &self.store
    }

    /// Serialises runs on the same session so concurrent prompts cannot interleave
    /// their messages (which would break tool-call/result pairing in the history).
    async fn lock_session(&self, id: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self.locks.lock().unwrap_or_else(|e| e.into_inner());
            locks.retain(|_, l| Arc::strong_count(l) > 1);
            locks.entry(id.to_string()).or_default().clone()
        };
        lock.lock_owned().await
    }

    /// If a previous run was interrupted between a tool-call message and its results,
    /// answer the unanswered calls so the provider accepts the history again.
    fn repair_dangling_tool_calls(&self, id: &str, history: &mut Vec<Message>) -> Result<()> {
        let Some(last_call) = history.iter().rposition(|m| !m.tool_calls.is_empty()) else {
            return Ok(());
        };
        let missing: Vec<String> = history[last_call]
            .tool_calls
            .iter()
            .filter(|c| {
                !history[last_call + 1..]
                    .iter()
                    .any(|m| m.tool_call_id.as_deref() == Some(c.id.as_str()))
            })
            .map(|c| c.id.clone())
            .collect();
        for call_id in missing {
            let msg = Message::tool_result(call_id, "interrupted before the tool finished");
            self.store.append(id, &msg)?;
            history.push(msg);
        }
        Ok(())
    }

    /// Run one user prompt to completion, continuing `session_id` if it exists
    /// (or creating it under that id), otherwise starting a new session.
    pub async fn run(
        &self,
        session_id: Option<&str>,
        prompt: &str,
        approver: &dyn Approver,
        on_event: &(dyn Fn(AgentEvent) + Send + Sync),
    ) -> Result<RunResult> {
        let session_id = match session_id {
            Some(id) => {
                crate::session::validate_id(id)?;
                id.to_string()
            }
            None => self.store.new_id(),
        };
        let _guard = self.lock_session(&session_id).await;
        let mut history = if self.store.exists(&session_id) {
            self.store.load(&session_id)?
        } else {
            Vec::new()
        };
        self.repair_dangling_tool_calls(&session_id, &mut history)?;
        let user = Message::user(prompt);
        self.store.append(&session_id, &user)?;
        history.push(user);

        let specs = self.tools.specs();
        let spec_tokens = if self.context_budget_tokens == 0 {
            0
        } else {
            crate::context::estimate_text_tokens(&serde_json::to_string(&specs).unwrap_or_default())
        };
        let system = Message::system(&self.system_prompt);
        let mut last_trimmed = crate::context::Trimmed::default();
        for _ in 0..self.max_iterations {
            let (messages, trimmed) = crate::context::trim_to_budget(
                &system,
                &history,
                self.context_budget_tokens,
                spec_tokens,
            );
            if trimmed != last_trimmed && trimmed.turns > 0 {
                on_event(AgentEvent::ContextTrimmed {
                    turns: trimmed.turns,
                    messages: trimmed.messages,
                });
            }
            last_trimmed = trimmed;

            let on_delta = |text: &str| on_event(AgentEvent::Delta(text.to_string()));
            let reply = self
                .provider
                .chat_stream(&messages, &specs, &on_delta)
                .await?;
            self.store.append(&session_id, &reply)?;
            history.push(reply.clone());

            if reply.tool_calls.is_empty() {
                let text = reply.content.unwrap_or_default();
                on_event(AgentEvent::Message(text.clone()));
                return Ok(RunResult {
                    session_id,
                    reply: text,
                });
            }

            for call in &reply.tool_calls {
                let name = &call.function.name;
                on_event(AgentEvent::ToolCall {
                    name: name.clone(),
                    arguments: call.function.arguments.clone(),
                });
                let outcome = self
                    .tools
                    .dispatch(name, &call.function.arguments, approver)
                    .await;
                on_event(AgentEvent::ToolResult {
                    name: name.clone(),
                    output: outcome.output.clone(),
                    is_error: outcome.is_error,
                });
                let msg = Message::tool_result(&call.id, outcome.output);
                self.store.append(&session_id, &msg)?;
                history.push(msg);
            }
        }
        Err(Error::MaxIterations(self.max_iterations))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Policy, ToolsConfig};
    use crate::message::{FunctionCall, Role, ToolCall};
    use crate::tools::{AllowAll, DenyAll, ToolSpec};
    use async_trait::async_trait;
    use std::sync::Mutex;

    /// Replays scripted replies and records what it was sent.
    struct Scripted {
        replies: Mutex<Vec<Message>>,
        seen: Mutex<Vec<Vec<Message>>>,
    }

    impl Scripted {
        fn new(mut replies: Vec<Message>) -> Arc<Self> {
            replies.reverse();
            Arc::new(Self {
                replies: Mutex::new(replies),
                seen: Mutex::new(Vec::new()),
            })
        }
    }

    #[async_trait]
    impl ChatProvider for Scripted {
        async fn chat(&self, messages: &[Message], _: &[ToolSpec]) -> Result<Message> {
            self.seen.lock().unwrap().push(messages.to_vec());
            self.replies
                .lock()
                .unwrap()
                .pop()
                .ok_or_else(|| Error::Provider("script exhausted".into()))
        }
    }

    /// Streams its reply in word-sized deltas.
    struct Streaming;

    #[async_trait]
    impl ChatProvider for Streaming {
        async fn chat(&self, _: &[Message], _: &[ToolSpec]) -> Result<Message> {
            unreachable!("runtime must use chat_stream")
        }
        async fn chat_stream(
            &self,
            _: &[Message],
            _: &[ToolSpec],
            on_delta: crate::stream::DeltaFn<'_>,
        ) -> Result<Message> {
            on_delta("one ");
            on_delta("two");
            Ok(Message::assistant("one two"))
        }
    }

    #[tokio::test]
    async fn streamed_deltas_are_forwarded_before_the_final_message() {
        let dir = tempfile::tempdir().unwrap();
        let a = Agent::new(
            Arc::new(Streaming),
            Arc::new(ToolRegistry::default()),
            SessionStore::new(dir.path().join("sessions")),
            "sys".into(),
            3,
        );
        let events = Mutex::new(Vec::new());
        let r = a
            .run(None, "go", &DenyAll, &|e| events.lock().unwrap().push(e))
            .await
            .unwrap();
        assert_eq!(r.reply, "one two");
        assert_eq!(
            events.into_inner().unwrap(),
            [
                AgentEvent::Delta("one ".into()),
                AgentEvent::Delta("two".into()),
                AgentEvent::Message("one two".into()),
            ]
        );
    }

    fn tool_call(id: &str, name: &str, args: &str) -> Message {
        Message::assistant_tool_calls(
            None,
            vec![ToolCall {
                id: id.into(),
                kind: "function".into(),
                function: FunctionCall {
                    name: name.into(),
                    arguments: args.into(),
                },
            }],
        )
    }

    fn agent(provider: Arc<Scripted>, dir: &std::path::Path, max: usize) -> Agent {
        let cfg = ToolsConfig {
            write_file: Policy::Ask,
            ..ToolsConfig::default()
        };
        std::fs::create_dir_all(dir.join("ws")).unwrap();
        let tools = ToolRegistry::from_config(&cfg, dir.join("ws"));
        Agent::new(
            provider,
            Arc::new(tools),
            SessionStore::new(dir.join("sessions")),
            "sys".into(),
            max,
        )
    }

    #[tokio::test]
    async fn plain_reply_is_persisted() {
        let dir = tempfile::tempdir().unwrap();
        let p = Scripted::new(vec![Message::assistant("hello")]);
        let a = agent(p.clone(), dir.path(), 5);
        let r = a.run(None, "hi", &DenyAll, &|_| {}).await.unwrap();
        assert_eq!(r.reply, "hello");
        let saved = a.store().load(&r.session_id).unwrap();
        assert_eq!(
            saved,
            vec![Message::user("hi"), Message::assistant("hello")]
        );
        let sent = &p.seen.lock().unwrap()[0];
        assert_eq!(sent[0].role, Role::System);
        assert_eq!(sent[0].content.as_deref(), Some("sys"));
    }

    #[tokio::test]
    async fn tool_loop_dispatches_and_feeds_results_back() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("ws")).unwrap();
        std::fs::write(dir.path().join("ws/n.txt"), "note").unwrap();
        let p = Scripted::new(vec![
            tool_call("c1", "read_file", r#"{"path":"n.txt"}"#),
            Message::assistant("it says note"),
        ]);
        let a = agent(p.clone(), dir.path(), 5);
        let events = Mutex::new(Vec::new());
        let r = a
            .run(None, "read it", &DenyAll, &|e| {
                events.lock().unwrap().push(e)
            })
            .await
            .unwrap();
        assert_eq!(r.reply, "it says note");
        let events = events.into_inner().unwrap();
        assert!(matches!(&events[0], AgentEvent::ToolCall { name, .. } if name == "read_file"));
        assert_eq!(
            events[1],
            AgentEvent::ToolResult {
                name: "read_file".into(),
                output: "note".into(),
                is_error: false
            }
        );
        let second = &p.seen.lock().unwrap()[1];
        let last = second.last().unwrap();
        assert_eq!(last.role, Role::Tool);
        assert_eq!(last.tool_call_id.as_deref(), Some("c1"));
        assert_eq!(a.store().load(&r.session_id).unwrap().len(), 4);
    }

    #[tokio::test]
    async fn gated_tool_denied_without_approval_but_runs_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let args = r#"{"path":"o.txt","content":"x"}"#;
        let script = || {
            Scripted::new(vec![
                tool_call("c1", "write_file", args),
                Message::assistant("done"),
            ])
        };
        let a = agent(script(), dir.path(), 5);
        a.run(None, "w", &DenyAll, &|_| {}).await.unwrap();
        assert!(!dir.path().join("ws/o.txt").exists());

        let a = agent(script(), dir.path(), 5);
        a.run(None, "w", &AllowAll, &|_| {}).await.unwrap();
        assert!(dir.path().join("ws/o.txt").exists());
    }

    #[tokio::test]
    async fn session_continues_with_history() {
        let dir = tempfile::tempdir().unwrap();
        let p = Scripted::new(vec![Message::assistant("a1"), Message::assistant("a2")]);
        let a = agent(p.clone(), dir.path(), 5);
        let r1 = a.run(None, "q1", &DenyAll, &|_| {}).await.unwrap();
        a.run(Some(&r1.session_id), "q2", &DenyAll, &|_| {})
            .await
            .unwrap();
        let second = &p.seen.lock().unwrap()[1];
        assert_eq!(second.len(), 4); // system, q1, a1, q2
        assert_eq!(a.store().load(&r1.session_id).unwrap().len(), 4);
    }

    #[tokio::test]
    async fn context_budget_trims_old_turns_but_not_the_stored_session() {
        let dir = tempfile::tempdir().unwrap();
        let pad = "y".repeat(400);
        let replies = (0..4)
            .map(|i| Message::assistant(format!("a{i}")))
            .collect();
        let p = Scripted::new(replies);
        let a = agent(p.clone(), dir.path(), 5).with_context_budget(250);
        let events = Mutex::new(Vec::new());
        let mut sid = None;
        for i in 0..4 {
            let r = a
                .run(sid.as_deref(), &format!("q{i} {pad}"), &DenyAll, &|e| {
                    events.lock().unwrap().push(e)
                })
                .await
                .unwrap();
            sid = Some(r.session_id);
        }
        let seen = p.seen.lock().unwrap();
        let last = seen.last().unwrap();
        assert_eq!(last[0].role, Role::System);
        let sys = last[0].content.as_deref().unwrap();
        assert!(sys.starts_with("sys") && sys.contains("[trimmed "), "{sys}");
        assert_eq!(last.last().unwrap().role, Role::User);
        assert!(last
            .last()
            .unwrap()
            .content
            .as_deref()
            .unwrap()
            .starts_with("q3"));
        assert!(
            last.len() < 1 + 7,
            "older turns were dropped: {}",
            last.len()
        );
        // The first request had nothing to trim.
        assert!(!seen[0][0].content.as_deref().unwrap().contains("[trimmed"));
        assert!(events
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, AgentEvent::ContextTrimmed { turns, .. } if *turns > 0)));
        assert_eq!(a.store().load(sid.as_deref().unwrap()).unwrap().len(), 8);
    }

    #[tokio::test]
    async fn no_budget_means_the_whole_history_is_sent() {
        let dir = tempfile::tempdir().unwrap();
        let pad = "y".repeat(400);
        let p = Scripted::new(vec![Message::assistant("a"), Message::assistant("b")]);
        let a = agent(p.clone(), dir.path(), 5);
        let r = a.run(None, &pad, &DenyAll, &|_| {}).await.unwrap();
        a.run(Some(&r.session_id), "again", &DenyAll, &|_| {})
            .await
            .unwrap();
        let seen = p.seen.lock().unwrap();
        assert_eq!(seen[1].len(), 4);
        assert!(!seen[1][0].content.as_deref().unwrap().contains("[trimmed"));
    }

    #[tokio::test]
    async fn stops_after_max_iterations() {
        let dir = tempfile::tempdir().unwrap();
        let looping = (0..3)
            .map(|i| tool_call(&format!("c{i}"), "nope", "{}"))
            .collect();
        let a = agent(Scripted::new(looping), dir.path(), 3);
        let err = a.run(None, "x", &DenyAll, &|_| {}).await.unwrap_err();
        assert!(matches!(err, Error::MaxIterations(3)));
    }

    #[tokio::test]
    async fn rejects_invalid_session_id() {
        let dir = tempfile::tempdir().unwrap();
        let a = agent(Scripted::new(vec![]), dir.path(), 3);
        assert!(a.run(Some("../x"), "x", &DenyAll, &|_| {}).await.is_err());
    }

    #[tokio::test]
    async fn interrupted_tool_call_is_answered_on_resume() {
        let dir = tempfile::tempdir().unwrap();
        let p = Scripted::new(vec![Message::assistant("ok")]);
        let a = agent(p.clone(), dir.path(), 3);
        a.store().append("s", &Message::user("go")).unwrap();
        a.store()
            .append("s", &tool_call("c9", "shell", "{}"))
            .unwrap();
        a.run(Some("s"), "again", &DenyAll, &|_| {}).await.unwrap();
        let sent = &p.seen.lock().unwrap()[0];
        let roles: Vec<_> = sent.iter().map(|m| m.role).collect();
        assert_eq!(
            roles,
            [
                Role::System,
                Role::User,
                Role::Assistant,
                Role::Tool,
                Role::User
            ]
        );
        assert_eq!(sent[3].tool_call_id.as_deref(), Some("c9"));
    }

    /// Fails the test if two `chat` calls ever overlap.
    struct NoOverlap(std::sync::atomic::AtomicUsize);

    #[async_trait]
    impl ChatProvider for NoOverlap {
        async fn chat(&self, _: &[Message], _: &[ToolSpec]) -> Result<Message> {
            use std::sync::atomic::Ordering::SeqCst;
            assert_eq!(
                self.0.fetch_add(1, SeqCst),
                0,
                "concurrent runs on one session"
            );
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            self.0.fetch_sub(1, SeqCst);
            Ok(Message::assistant("r"))
        }
    }

    #[tokio::test]
    async fn runs_on_the_same_session_are_serialised() {
        let dir = tempfile::tempdir().unwrap();
        let a = Agent::new(
            Arc::new(NoOverlap(Default::default())),
            Arc::new(ToolRegistry::default()),
            SessionStore::new(dir.path().join("sessions")),
            "sys".into(),
            3,
        );
        let (r1, r2) = tokio::join!(
            a.run(Some("s"), "a", &DenyAll, &|_| {}),
            a.run(Some("s"), "b", &DenyAll, &|_| {})
        );
        r1.unwrap();
        r2.unwrap();
        let roles: Vec<_> = a
            .store()
            .load("s")
            .unwrap()
            .iter()
            .map(|m| m.role)
            .collect();
        assert_eq!(
            roles,
            [Role::User, Role::Assistant, Role::User, Role::Assistant]
        );
    }
}
