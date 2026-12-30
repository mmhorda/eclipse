//! `eclipse-gateway`: the dashboard, the OpenAI-compatible API and the scheduled upgrade
//! check, served from **one pid**.
//!
//! The dashboard's routes come from `eclipse_web` so the two binaries cannot drift; this
//! crate owns the API, the health extension's background probe and the schedule. The unit a
//! user installs (`eclipse gateway install`) runs this binary.

mod api;
mod schedule;
mod telegram;

use axum::extract::DefaultBodyLimit;
use axum::middleware;
use axum::routing::post;
use axum::Router;
use clap::Parser;
use eclipse_web::app::{self, Shared};
use eclipse_web::startup::{self, Options};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "eclipse-gateway",
    version,
    about = "Dashboard, API and scheduled checks on one pid"
)]
struct Args {
    /// Path to config file (default: $XDG_CONFIG_HOME/eclipse/config.toml)
    #[arg(long, env = "ECLIPSE_CONFIG")]
    config: Option<PathBuf>,
    /// Override web.host (must be a loopback address)
    #[arg(long)]
    host: Option<String>,
    /// Override web.port
    #[arg(long)]
    port: Option<u16>,
    /// Use a profile: its config overlay, its own sessions, its own plugins
    #[arg(long, env = "ECLIPSE_PROFILE")]
    profile: Option<String>,
}

/// The dashboard's routes plus the API's, all behind the same loopback origin guard. The
/// dashboard's own layers already cover its routes; the API is merged in with its own copy of
/// the guard, because a layer applied before a merge does not reach what is merged after it.
fn gateway_router(state: Shared) -> Router {
    let api = Router::new()
        .route("/v1/chat/completions", post(api::chat_completions))
        // `#2999`: a client that lists models before chatting. Same bearer guard, same
        // loopback origin guard — it is `/v1/*` like the rest.
        .route("/v1/models", axum::routing::get(api::models))
        // The token is checked before the body is buffered (#574): the handler's own check is
        // correct, but its `Bytes` extractor has already read the request by the time it runs,
        // so an unauthenticated caller over the limit was answered by the limit.
        .layer(middleware::from_fn_with_state(
            state.clone(),
            api::require_bearer,
        ))
        // And the body limit the dashboard gives its own chat route (#220) had never been
        // applied here: a merged router does not inherit a layer applied before the merge, so
        // `/v1` was still on axum's 2 MiB default and refused a legitimate base64 picture
        // (2 MiB raw is about 2.67 MiB encoded) with a bare 413.
        .layer(DefaultBodyLimit::max(app::CHAT_BODY_LIMIT))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            app::guard_local_origin,
        ));
    app::routes(state.clone()).merge(api).with_state(state)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // `#2425`: the journal is where this process's records land — a pick, a hop, a compaction, a
    // session pin. Without a subscriber they go nowhere, which is what they did before.
    eclipse_web::logging::install("eclipse-gateway");
    let args = Args::parse();
    let opts = Options {
        config: args.config,
        host: args.host,
        port: args.port,
        profile: args.profile,
    };
    let prepared = startup::prepare(&opts).await?;
    let state = prepared.state.clone();
    let addr = prepared.addr;
    // `#1324`: what systemd knows that this process cannot — how many times it has been started
    // before now. Asked once, here, because a page load must not fork `systemctl`, and `None` when
    // there is no unit is "nobody could tell me", never "nothing restarted".
    state
        .life()
        .set_restarts(eclipse_web::status::restarts_from_systemd(
            "eclipse-gateway",
        ));
    schedule::spawn_model_probe(state.clone(), prepared.cfg.clone());
    // The plain state directory, not a profile's: the install marker and the update cache belong
    // to the machine user, and the dashboard reads the same two files.
    if let Some(dir) = eclipse_core::config::state_dir(&eclipse_core::config::process_env) {
        schedule::spawn_upgrade_check(prepared.cfg.clone(), dir);
    }
    schedule::spawn_session_prune(state.clone(), prepared.cfg.clone());
    // `#1612`, `#1613`: a restart or an upgrade asked for from a chat owes that chat one line. The
    // binary wrote the marker before it restarted this gateway; it is spent here, once, and only
    // while it is still current — so a stale file says nothing rather than announcing a build this
    // process is not running.
    if let Some(dir) = eclipse_core::config::state_dir(&eclipse_core::config::process_env) {
        let sessions = state.store.list().map(|rows| rows.len()).unwrap_or(0);
        telegram::announce_maintenance(&prepared.cfg, &dir, sessions);
    }
    let telegram_adapters = telegram::spawn_from_config(state.clone(), &prepared.cfg);
    let served = startup::serve(
        prepared,
        gateway_router(state),
        &format!("eclipse gateway on http://{addr} — dashboard, /v1/chat/completions, health"),
    )
    .await;
    telegram_adapters.shutdown().await;
    served
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use eclipse_core::error::Result as CoreResult;
    use eclipse_core::message::Message;
    use eclipse_core::provider::ChatProvider;
    use eclipse_core::runtime::Agent;
    use eclipse_core::session::SessionStore;
    use eclipse_core::tools::{ToolRegistry, ToolSpec};
    use eclipse_web::app::AppState;
    use std::sync::Arc;
    use tower::ServiceExt;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    struct Canned;

    #[async_trait]
    impl ChatProvider for Canned {
        async fn chat(&self, _: &[Message], _: &[ToolSpec]) -> CoreResult<Message> {
            Ok(Message::assistant("canned reply"))
        }
    }

    /// A backend that never answers, with the two things a failure text carries that a caller must
    /// not be handed: the endpoint and whatever the server said.
    struct Unreachable;

    #[async_trait]
    impl ChatProvider for Unreachable {
        async fn chat(&self, _: &[Message], _: &[ToolSpec]) -> CoreResult<Message> {
            Err(eclipse_core::Error::provider(
                "could not reach http://10.1.2.3:9/v1/chat/completions: connection refused",
            ))
        }
    }

    /// Counts how often the model was asked, so a test can assert a run *did not start* rather than
    /// infer it from a status two failures share.
    struct Counting(Arc<std::sync::atomic::AtomicUsize>);

    #[async_trait]
    impl ChatProvider for Counting {
        async fn chat(&self, _: &[Message], _: &[ToolSpec]) -> CoreResult<Message> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(Message::assistant("canned reply"))
        }
    }

    fn state(dir: &std::path::Path) -> Shared {
        state_with(dir, Arc::new(Canned))
    }

    fn state_with(dir: &std::path::Path, provider: Arc<dyn ChatProvider>) -> Shared {
        let store = SessionStore::new(dir.join("sessions"));
        let agent = Arc::new(Agent::new(
            provider,
            Arc::new(ToolRegistry::default()),
            store.clone(),
            "sys".into(),
            3,
        ));
        Arc::new(AppState::new(
            Some(agent),
            store,
            "test-<model>".into(),
            None,
            TOKEN.into(),
            std::time::Duration::from_secs(3600),
        ))
    }

    fn req(body: serde_json::Value, bearer: Option<&str>) -> Request<Body> {
        req_raw(&body.to_string(), bearer)
    }

    fn req_raw(body: &str, bearer: Option<&str>) -> Request<Body> {
        let mut b = Request::post("/v1/chat/completions")
            .header("host", "127.0.0.1:8787")
            .header("content-type", "application/json");
        if let Some(t) = bearer {
            b = b.header("authorization", format!("Bearer {t}"));
        }
        b.body(Body::from(body.to_string())).unwrap()
    }

    async fn body_text(r: axum::response::Response) -> String {
        let bytes = axum::body::to_bytes(r.into_body(), 64 * 1024)
            .await
            .unwrap_or_default();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    #[tokio::test]
    async fn a_v1_call_with_the_bearer_token_gets_a_completion() {
        let dir = tempfile::tempdir().unwrap();
        let resp = gateway_router(state(dir.path()))
            .oneshot(req(
                serde_json::json!({"messages": [{"role": "user", "content": "hello"}]}),
                Some(TOKEN),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v: serde_json::Value = serde_json::from_str(&body_text(resp).await).unwrap();
        assert_eq!(v["object"], "chat.completion");
        assert_eq!(v["choices"][0]["message"]["content"], "canned reply");
    }

    /// `/bg` needs a composer to return to and a registry of its own. A headless caller has
    /// neither, so the line is refused here rather than answered as if it were a question.
    #[tokio::test]
    async fn a_v1_call_that_asks_for_a_background_task_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let resp = gateway_router(state(dir.path()))
            .oneshot(req(
                serde_json::json!({"messages": [{"role": "user", "content": "/bg count the files"}]}),
                Some(TOKEN),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let said = body_text(resp).await;
        assert!(said.contains("/bg"), "{said}");
        assert!(said.contains("the gateway"), "{said}");
    }

    /// The call is a run, and the loop stores every turn, so a session is left behind whatever the
    /// docs used to say. What matters is that it is *tagged*: a headless call must not look like a
    /// conversation in the listing, in `--continue`, or to the sweep that bounds the store.
    #[tokio::test]
    async fn a_v1_call_leaves_a_session_tagged_as_the_api_s() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let resp = gateway_router(state(dir.path()))
            .oneshot(req(
                serde_json::json!({"messages": [{"role": "user", "content": "hello"}]}),
                Some(TOKEN),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let sessions = store.list().unwrap();
        assert_eq!(sessions.len(), 1, "the run wrote one: {}", sessions.len());
        assert_eq!(sessions[0].origin, SessionStore::API_ORIGIN);
        assert!(
            sessions[0].subagent().is_none(),
            "an API call is not a subagent"
        );
    }

    #[tokio::test]
    async fn the_v1_route_takes_the_same_concurrency_slot_as_the_dashboard() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path());
        // Everything the cap allows, held — as if four dashboard chats were in flight.
        let held: Vec<_> = (0..eclipse_web::app::MAX_CONCURRENT_CHATS)
            .map(|n| {
                st.try_chat_slot()
                    .unwrap_or_else(|| panic!("slot {n} is free"))
            })
            .collect();
        let body = serde_json::json!({"messages": [{"role": "user", "content": "hello"}]});
        let resp = gateway_router(st.clone())
            .oneshot(req(body.clone(), Some(TOKEN)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        let text = body_text(resp).await;
        assert!(text.contains("too many chats"), "{text}");

        // The permits come back when the runs end, and the route works again.
        drop(held);
        let resp = gateway_router(st)
            .oneshot(req(body, Some(TOKEN)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn a_v1_call_without_a_bearer_token_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let resp = gateway_router(state(dir.path()))
            .oneshot(req(
                serde_json::json!({"messages": [{"role": "user", "content": "hello"}]}),
                None,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    /// `#393`: extractors run before the handler, so a `Json` body was parsed — and answered 422
    /// with serde's wording — before the bearer check could refuse the caller. An unauthenticated
    /// request is answered as one, whatever it sent.
    #[tokio::test]
    async fn a_body_that_will_not_parse_is_refused_for_its_token_not_its_json() {
        let dir = tempfile::tempdir().unwrap();
        let resp = gateway_router(state(dir.path()))
            .oneshot(req_raw("{\"messages\": [", None))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let said = body_text(resp).await;
        assert!(said.contains("auth_error"), "{said}");

        // And a caller that does hold the token gets the parse failure, in the OpenAI shape.
        let resp = gateway_router(state(dir.path()))
            .oneshot(req_raw("{\"messages\": [", Some(TOKEN)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let v: serde_json::Value = serde_json::from_str(&body_text(resp).await).unwrap();
        assert_eq!(v["error"]["type"], "invalid_request_error", "{v}");
        assert!(
            v["error"]["message"]
                .as_str()
                .unwrap_or("")
                .contains("body"),
            "{v}"
        );
    }

    /// Valid JSON of the wrong shape is the case the extractor answered 422 about — serde's wording
    /// in no envelope a client can read. Without the token it is still the token that is wrong.
    #[tokio::test]
    async fn a_body_of_the_wrong_shape_is_a_400_in_the_openai_envelope() {
        let dir = tempfile::tempdir().unwrap();
        let wrong_shape = "{\"messages\": \"not a list\"}";
        let resp = gateway_router(state(dir.path()))
            .oneshot(req_raw(wrong_shape, None))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        let resp = gateway_router(state(dir.path()))
            .oneshot(req_raw(wrong_shape, Some(TOKEN)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let v: serde_json::Value = serde_json::from_str(&body_text(resp).await).unwrap();
        assert_eq!(v["error"]["type"], "invalid_request_error", "{v}");
        assert!(
            v["error"]["message"]
                .as_str()
                .unwrap_or("")
                .starts_with("the request body"),
            "{v}"
        );
    }

    /// `#394`: a backend that does not answer is the upstream's failure, and the answer to the caller
    /// names that much and nothing else — the endpoint and the server's own words stay in the log,
    /// where the operator can read them and no client can map the machine.
    #[tokio::test]
    async fn a_backend_that_does_not_answer_is_a_502_without_its_address() {
        let dir = tempfile::tempdir().unwrap();
        let resp = gateway_router(state_with(dir.path(), Arc::new(Unreachable)))
            .oneshot(req(
                serde_json::json!({"messages": [{"role": "user", "content": "hello"}]}),
                Some(TOKEN),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
        let said = body_text(resp).await;
        let v: serde_json::Value = serde_json::from_str(&said).unwrap();
        assert_eq!(v["error"]["type"], "server_error", "{said}");
        assert!(!said.contains("10.1.2.3"), "the endpoint leaked: {said}");
        assert!(
            !said.contains("connection refused"),
            "the backend's words leaked: {said}"
        );
    }

    /// `#395`: the `api` tag is written before the run, and a call whose tag cannot be written is
    /// refused.
    ///
    /// **This test is cover, not a witness.** Reverting the guard does not fail it: a store broken
    /// enough to fail `begin_api` also fails the run's own first `append`, so the model is never
    /// asked either way and neither answer can be told from the other by a caller. The leak the
    /// issue describes needs a *transient* failure — a refused open or a locked database that has
    /// cleared by the time the loop writes — which no deterministic test can place between the two
    /// statements. What is worth pinning is the invariant: nothing runs that could end up untagged.
    #[tokio::test]
    async fn a_call_that_cannot_tag_its_session_is_refused_instead_of_run_untagged() {
        let dir = tempfile::tempdir().unwrap();
        // A file where the store's directory should be: opening it is an error, and it is an error
        // the caller must not be told the path of.
        std::fs::write(dir.path().join("sessions"), b"not a directory").unwrap();
        // What matters is that the run does not start: a status alone would not tell this apart
        // from a run that started and then failed to store what it had already spent the model on.
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let resp = gateway_router(state_with(dir.path(), Arc::new(Counting(asked.clone()))))
            .oneshot(req(
                serde_json::json!({"messages": [{"role": "user", "content": "hello"}]}),
                Some(TOKEN),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            asked.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the model was asked for a call that could not be tagged"
        );
        let said = body_text(resp).await;
        let v: serde_json::Value = serde_json::from_str(&said).unwrap();
        assert_eq!(v["error"]["type"], "server_error", "{said}");
        assert!(
            !said.contains("not a directory") && !said.contains(dir.path().to_str().unwrap()),
            "the store's complaint leaked: {said}"
        );
    }

    #[tokio::test]
    async fn a_v1_call_with_a_browser_cookie_only_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut r = req(
            serde_json::json!({"messages": [{"role": "user", "content": "hello"}]}),
            None,
        );
        r.headers_mut()
            .insert("cookie", "eclipse_session=whatever".parse().unwrap());
        let resp = gateway_router(state(dir.path())).oneshot(r).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_v1_call_asking_for_a_stream_is_answered_with_sse_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let resp = gateway_router(state(dir.path()))
            .oneshot(req(
                serde_json::json!({"messages": [{"role": "user", "content": "hi"}], "stream": true}),
                Some(TOKEN),
            ))
            .await
            .unwrap();
        // `#2999`: this used to be a 400. Every streaming SDK sends `stream: true` by default.
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_text(resp).await;
        assert!(
            body.contains("data:"),
            "no SSE frames in the answer: {body}"
        );
        assert!(
            body.contains("[DONE]"),
            "the stream did not terminate with [DONE]: {body}"
        );
    }

    /// `#2999`: a client that lists models before chatting. Without the bearer it is a 401 like
    /// every other `/v1` route, and with it the model in force is at least named.
    #[tokio::test]
    async fn v1_models_lists_what_the_endpoint_serves_behind_the_bearer() {
        use axum::body::Body as _B;
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path());
        let ask = |bearer: Option<&str>| {
            let mut b = Request::get("/v1/models").header("host", "127.0.0.1:8787");
            if let Some(t) = bearer {
                b = b.header("authorization", format!("Bearer {t}"));
            }
            b.body(_B::empty()).unwrap()
        };
        let resp = gateway_router(st.clone()).oneshot(ask(None)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        let resp = gateway_router(st).oneshot(ask(Some(TOKEN))).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v: serde_json::Value = serde_json::from_str(&body_text(resp).await).unwrap();
        assert_eq!(v["object"], "list");
        let ids: Vec<&str> = v["data"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["id"].as_str())
            .collect();
        assert!(ids.contains(&"test-<model>"), "models: {ids:?}");
    }

    /// A provider that asks for the caller's own function: the shape an OpenAI client sends when it
    /// has defined a tool of its own and expects the model to call it.
    struct CallsTheCallersTool;

    #[async_trait]
    impl ChatProvider for CallsTheCallersTool {
        async fn chat(&self, _: &[Message], _: &[ToolSpec]) -> CoreResult<Message> {
            Ok(Message::assistant_tool_calls(
                Some("let me look".into()),
                vec![eclipse_core::message::ToolCall {
                    id: "call-1".into(),
                    kind: "function".into(),
                    function: eclipse_core::message::FunctionCall {
                        name: "the_callers_tool".into(),
                        arguments: r#"{"q":"x"}"#.into(),
                    },
                }],
            ))
        }
    }

    /// `#2999`: a call naming the *caller's* tool is never executed by Eclipse's registry — it
    /// comes back as `tool_calls` with `finish_reason: "tool_calls"`.
    #[tokio::test]
    async fn a_call_to_the_callers_own_tool_comes_back_un_executed() {
        let dir = tempfile::tempdir().unwrap();
        let st = state_with(dir.path(), Arc::new(CallsTheCallersTool));
        let resp = gateway_router(st)
            .oneshot(req(
                serde_json::json!({
                    "messages": [{"role": "user", "content": "use my tool"}],
                    "tools": [{
                        "type": "function",
                        "function": {
                            "name": "the_callers_tool",
                            "description": "the caller's own",
                            "parameters": {"type": "object"}
                        }
                    }]
                }),
                Some(TOKEN),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v: serde_json::Value = serde_json::from_str(&body_text(resp).await).unwrap();
        assert_eq!(v["choices"][0]["finish_reason"], "tool_calls");
        let calls = v["choices"][0]["message"]["tool_calls"].as_array().unwrap();
        assert_eq!(calls.len(), 1, "{v}");
        assert_eq!(calls[0]["function"]["name"], "the_callers_tool");
        assert_eq!(calls[0]["id"], "call-1");
    }

    /// `#2999`: without the tool in the request, the same call is an unknown tool to Eclipse and
    /// the registry answers it as one — the pass-through is what makes it the caller's.
    #[tokio::test]
    async fn the_callers_tool_is_only_theirs_when_they_sent_it() {
        let dir = tempfile::tempdir().unwrap();
        let st = state_with(dir.path(), Arc::new(CallsTheCallersTool));
        let resp = gateway_router(st)
            .oneshot(req(
                serde_json::json!({"messages": [{"role": "user", "content": "use my tool"}]}),
                Some(TOKEN),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v: serde_json::Value = serde_json::from_str(&body_text(resp).await).unwrap();
        assert_eq!(
            v["choices"][0]["finish_reason"], "stop",
            "with no tool declared it is an ordinary answer: {v}"
        );
    }

    /// Records the tool names the request offered, so a test can assert what a `tool_choice`
    /// withheld — the caller's constraint has to reach the registry, not just the JSON body.
    struct RecordsOffered(Arc<std::sync::Mutex<Vec<Vec<String>>>>);

    #[async_trait]
    impl ChatProvider for RecordsOffered {
        async fn chat(&self, _: &[Message], tools: &[ToolSpec]) -> CoreResult<Message> {
            self.0
                .lock()
                .unwrap()
                .push(tools.iter().map(|t| t.function.name.clone()).collect());
            Ok(Message::assistant("recorded"))
        }

        /// `#2999`: the caller's `tool_choice` rides a `RequestPatch`, and a provider that cannot
        /// apply a patch refuses the turn — so this recorder has to take one, the way the real
        /// OpenAI provider does.
        async fn chat_stream_patched(
            &self,
            messages: &[Message],
            tools: &[ToolSpec],
            on_delta: eclipse_core::stream::DeltaFn<'_>,
            _patch: &eclipse_core::hooks::RequestPatch,
        ) -> CoreResult<(Message, Option<eclipse_core::usage::TurnUsage>)> {
            let reply = self.chat(messages, tools).await?;
            let _ = on_delta;
            Ok((reply, None))
        }
    }

    /// `#2999`: `tool_choice: "none"` suppresses Eclipse's own tools too — and the caller's tool
    /// rides the request when it is declared.
    #[tokio::test]
    async fn tool_choice_none_withholds_every_tool_and_a_declared_one_is_offered() {
        let dir = tempfile::tempdir().unwrap();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let st = state_with(dir.path(), Arc::new(RecordsOffered(seen.clone())));

        // `none`: nothing at all is offered, Eclipse's included.
        let resp = gateway_router(st.clone())
            .oneshot(req(
                serde_json::json!({
                    "messages": [{"role": "user", "content": "hi"}],
                    "tool_choice": "none",
                    "tools": [{"type": "function", "function": {
                        "name": "the_callers_tool", "description": "d", "parameters": {}}}]
                }),
                Some(TOKEN),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        {
            let rows = seen.lock().unwrap();
            assert!(
                rows[0].is_empty(),
                "tool_choice none still offered: {:?}",
                rows[0]
            );
        }

        // `auto` (no choice): the caller's tool is in the request beside Eclipse's.
        let resp = gateway_router(st)
            .oneshot(req(
                serde_json::json!({
                    "messages": [{"role": "user", "content": "hi"}],
                    "tools": [{"type": "function", "function": {
                        "name": "the_callers_tool", "description": "d", "parameters": {}}}]
                }),
                Some(TOKEN),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let rows = seen.lock().unwrap();
        assert!(
            rows[1].iter().any(|n| n == "the_callers_tool"),
            "the caller's tool was not offered: {:?}",
            rows[1]
        );
    }

    /// `#756`: `max_tokens` and `max_completion_tokens` were parsed and never read, so a client
    /// that capped its output got a full-length reply marked `finish_reason: "stop"`. The run
    /// returns the model's whole reply, so the cap is refused by name rather than ignored.
    #[tokio::test]
    async fn a_v1_call_asking_to_cap_the_reply_is_refused_not_ignored() {
        let dir = tempfile::tempdir().unwrap();
        for field in ["max_tokens", "max_completion_tokens"] {
            let resp = gateway_router(state(dir.path()))
                .oneshot(req(
                    serde_json::json!({"messages": [{"role": "user", "content": "hi"}], field: 5}),
                    Some(TOKEN),
                ))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{field}");
            let body = axum::body::to_bytes(resp.into_body(), 8192).await.unwrap();
            let said = String::from_utf8_lossy(&body);
            assert!(
                said.contains("max_tokens = 5 is not supported"),
                "{field}: {said}"
            );
        }
    }

    /// `#425`: `n` was not even parsed, so a caller asking for three choices got one and no way to
    /// know. Refused in the request's own terms rather than answered with a number it did not ask
    /// for.
    #[tokio::test]
    async fn a_v1_call_asking_for_several_choices_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let resp = gateway_router(state(dir.path()))
            .oneshot(req(
                serde_json::json!({"messages": [{"role": "user", "content": "hi"}], "n": 3}),
                Some(TOKEN),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(resp.into_body(), 8192).await.unwrap();
        assert!(
            String::from_utf8_lossy(&body).contains("n = 3 is not supported"),
            "{}",
            String::from_utf8_lossy(&body)
        );
        // `n: 1` is what this build does, so it is not a refusal.
        let resp = gateway_router(state(dir.path()))
            .oneshot(req(
                serde_json::json!({"messages": [{"role": "user", "content": "hi"}], "n": 1}),
                Some(TOKEN),
            ))
            .await
            .unwrap();
        assert_ne!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn a_v1_call_with_no_text_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let resp = gateway_router(state(dir.path()))
            .oneshot(req(
                serde_json::json!({"messages": [{"role": "user", "content": ""}]}),
                Some(TOKEN),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn the_dashboard_is_still_served_from_the_same_router() {
        let dir = tempfile::tempdir().unwrap();
        let resp = gateway_router(state(dir.path()))
            .oneshot(
                Request::get("/healthz")
                    .header("host", "127.0.0.1:8787")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    /// `#574`: the token, then the body. An extractor buffers before the handler runs, so the
    /// handler's own check could not answer an unauthenticated caller whose body was too large —
    /// the limit did, with a bare 413 for a request nobody had authenticated to.
    #[tokio::test]
    async fn an_unauthenticated_body_over_the_limit_is_refused_for_its_token() {
        let dir = tempfile::tempdir().unwrap();
        let big = "x".repeat(eclipse_web::app::CHAT_BODY_LIMIT + 4096);
        let resp = gateway_router(state(dir.path()))
            .oneshot(req_raw(&big, None))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let said = body_text(resp).await;
        assert!(
            said.contains("auth_error"),
            "an OpenAI-shaped refusal, not a plain-text 413: {said}"
        );
    }

    /// The other half of `#574`: `/v1` was still on axum's 2 MiB default, which is smaller than
    /// one 2 MiB picture once base64 has had it (about 2.67 MiB). The dashboard's own chat route
    /// takes `CHAT_BODY_LIMIT`; the API route now takes the same number.
    #[tokio::test]
    async fn a_legitimate_large_body_with_the_token_is_answered() {
        let dir = tempfile::tempdir().unwrap();
        let filler = "y".repeat(2 * 1024 * 1024 + 1024);
        let body = serde_json::json!({"messages": [{"role": "user", "content": filler}]});
        assert!(body.to_string().len() > 2 * 1024 * 1024);
        let resp = gateway_router(state(dir.path()))
            .oneshot(req(body, Some(TOKEN)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }
}
