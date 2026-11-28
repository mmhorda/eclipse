//! The agent runtime: model <-> tool loop with session persistence.

use crate::config::{process_env, Config, EnvFn};
use crate::error::{Error, Result};
use crate::message::Message;
use crate::provider::{ChatProvider, OpenAiProvider};
use crate::session::SessionStore;
use crate::tools::{Approver, ToolRegistry};
use std::sync::Arc;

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
    /// Final assistant text for this turn.
    Message(String),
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
        }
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
        ))
    }

    pub fn store(&self) -> &SessionStore {
        &self.store
    }

    pub fn tools(&self) -> &ToolRegistry {
        &self.tools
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
        let mut history = if self.store.exists(&session_id) {
            self.store.load(&session_id)?
        } else {
            Vec::new()
        };
        let user = Message::user(prompt);
        self.store.append(&session_id, &user)?;
        history.push(user);

        let specs = self.tools.specs();
        for _ in 0..self.max_iterations {
            let mut messages = Vec::with_capacity(history.len() + 1);
            messages.push(Message::system(&self.system_prompt));
            messages.extend(history.iter().cloned());

            let reply = self.provider.chat(&messages, &specs).await?;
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
}
