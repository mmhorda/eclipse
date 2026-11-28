//! HTTP routes for the local dashboard.

use agent_core::message::Message;
use agent_core::runtime::{Agent, AgentEvent};
use agent_core::tools::DenyAll;
use axum::extract::{Path, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::stream::{self, Stream};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::json;
use std::convert::Infallible;
use std::sync::Arc;
use tokio::sync::{mpsc, Semaphore};

const INDEX_HTML: &str = include_str!("index.html");

/// Agent runs allowed in flight at once; further chat requests get HTTP 429.
const MAX_CONCURRENT_CHATS: usize = 4;

pub struct AppState {
    /// `None` when the provider is not configured; the dashboard still starts.
    pub agent: Option<Arc<Agent>>,
    pub store: agent_core::session::SessionStore,
    pub model: String,
    pub config_error: Option<String>,
    chat_slots: Arc<Semaphore>,
}

impl AppState {
    pub fn new(
        agent: Option<Arc<Agent>>,
        store: agent_core::session::SessionStore,
        model: String,
        config_error: Option<String>,
    ) -> Self {
        Self {
            agent,
            store,
            model,
            config_error,
            chat_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_CHATS)),
        }
    }
}

pub type Shared = Arc<AppState>;

pub fn router(state: Shared) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/healthz", get(health))
        .route("/api/sessions", get(list_sessions))
        .route("/api/sessions/:id", get(get_session))
        .route("/api/chat", post(chat))
        .layer(middleware::from_fn(guard_local_origin))
        .with_state(state)
}

fn is_loopback_host(authority: &str) -> bool {
    let host = if let Some(rest) = authority.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    host == "127.0.0.1" || host == "::1" || host.eq_ignore_ascii_case("localhost")
}

/// Defends the local dashboard against DNS-rebinding and cross-site requests: the
/// `Host` header must name a loopback host and, if an `Origin` is sent, it must be the
/// dashboard's own origin (so another local web app on a different port is rejected too).
/// All responses also get headers that stop framing, sniffing and external loads.
async fn guard_local_origin(req: Request, next: Next) -> Response {
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .filter(|h| is_loopback_host(h));
    let origin_ok = match req.headers().get(header::ORIGIN) {
        None => true,
        Some(o) => o
            .to_str()
            .ok()
            .and_then(|o| o.strip_prefix("http://"))
            .zip(host)
            .is_some_and(|(auth, host)| auth.eq_ignore_ascii_case(host)),
    };
    let mut resp = if host.is_some() && origin_ok {
        next.run(req).await
    } else {
        (StatusCode::FORBIDDEN, "forbidden: non-local host or origin").into_response()
    };
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; \
             connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
        ),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    resp
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

async fn index(State(st): State<Shared>) -> Html<String> {
    let sessions = st
        .store
        .list()
        .unwrap_or_default()
        .into_iter()
        .map(|s| {
            let label = if s.preview.is_empty() {
                &s.id
            } else {
                &s.preview
            };
            format!(
                "<li data-id=\"{}\">{}</li>",
                escape_html(&s.id),
                escape_html(label)
            )
        })
        .collect::<String>();
    let status = st.config_error.as_deref().unwrap_or("");
    let model = if st.model.is_empty() {
        "(not configured)"
    } else {
        &st.model
    };
    Html(
        INDEX_HTML
            .replace("{{MODEL}}", &escape_html(model))
            .replace("{{STATUS}}", &escape_html(status))
            .replace("{{SESSIONS}}", &sessions),
    )
}

async fn health(State(st): State<Shared>) -> Json<serde_json::Value> {
    Json(json!({
        "status": "ok",
        "version": env!("CARGO_PKG_VERSION"),
        "configured": st.agent.is_some(),
    }))
}

async fn list_sessions(State(st): State<Shared>) -> Response {
    match st.store.list() {
        Ok(list) => Json(
            list.into_iter()
                .map(|s| {
                    json!({"id": s.id, "messages": s.messages, "updated_ms": s.updated_ms, "preview": s.preview})
                })
                .collect::<Vec<_>>(),
        )
        .into_response(),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn get_session(State(st): State<Shared>, Path(id): Path<String>) -> Response {
    if agent_core::session::validate_id(&id).is_err() {
        return error(StatusCode::BAD_REQUEST, "invalid session id").into_response();
    }
    if !st.store.exists(&id) {
        return error(StatusCode::NOT_FOUND, "no such session").into_response();
    }
    match st.store.load(&id) {
        Ok(msgs) => Json::<Vec<Message>>(msgs).into_response(),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

type ApiError = (StatusCode, Json<serde_json::Value>);

fn error(status: StatusCode, msg: impl Into<String>) -> ApiError {
    (status, Json(json!({"error": msg.into()})))
}

#[derive(Deserialize)]
struct ChatRequest {
    message: String,
    session_id: Option<String>,
}

enum Out {
    Event(AgentEvent),
    Failed(String),
    Done,
}

fn sse(name: &str, data: serde_json::Value) -> Event {
    Event::default().event(name).data(data.to_string())
}

/// Streams agent progress as server-sent events: `session`, then `delta` (assistant text
/// as it is generated, when the provider streams), `tool_call` / `tool_result` as they
/// happen, then `message` (the complete text, always sent) or `error`, then `done`.
async fn chat(
    State(st): State<Shared>,
    Json(req): Json<ChatRequest>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, ApiError> {
    let Some(agent) = st.agent.clone() else {
        let why = st
            .config_error
            .clone()
            .unwrap_or_else(|| "agent is not configured".into());
        return Err(error(StatusCode::SERVICE_UNAVAILABLE, why));
    };
    if req.message.trim().is_empty() {
        return Err(error(StatusCode::BAD_REQUEST, "message is empty"));
    }
    let session_id = match req.session_id.filter(|s| !s.is_empty()) {
        Some(id) => {
            agent_core::session::validate_id(&id)
                .map_err(|e| error(StatusCode::BAD_REQUEST, e.to_string()))?;
            id
        }
        None => agent.store().new_id(),
    };

    let Ok(permit) = st.chat_slots.clone().try_acquire_owned() else {
        return Err(error(
            StatusCode::TOO_MANY_REQUESTS,
            "too many chats in progress; try again shortly",
        ));
    };

    let (tx, rx) = mpsc::unbounded_channel::<Out>();
    let sid = session_id.clone();
    tokio::spawn(async move {
        let _permit = permit;
        let events = tx.clone();
        let sink = move |e: AgentEvent| {
            let _ = events.send(Out::Event(e));
        };
        // The dashboard has no approval UI yet, so tools with policy "ask" are declined.
        if let Err(e) = agent.run(Some(&sid), &req.message, &DenyAll, &sink).await {
            let _ = tx.send(Out::Failed(e.to_string()));
        }
        let _ = tx.send(Out::Done);
    });

    let first = stream::once(async move {
        Ok::<_, Infallible>(sse("session", json!({"session_id": session_id})))
    });
    let rest = stream::unfold(rx, |mut rx| async move {
        let item = rx.recv().await?;
        let ev = match item {
            Out::Event(AgentEvent::ToolCall { name, arguments }) => {
                sse("tool_call", json!({"name": name, "arguments": arguments}))
            }
            Out::Event(AgentEvent::ToolResult {
                name,
                output,
                is_error,
            }) => sse(
                "tool_result",
                json!({"name": name, "output": output, "is_error": is_error}),
            ),
            Out::Event(AgentEvent::Delta(text)) => sse("delta", json!({"text": text})),
            Out::Event(AgentEvent::Message(text)) => sse("message", json!({"text": text})),
            Out::Failed(message) => sse("error", json!({"message": message})),
            Out::Done => sse("done", json!({})),
        };
        Some((Ok::<_, Infallible>(ev), rx))
    });
    Ok(Sse::new(first.chain(rest)).keep_alive(KeepAlive::default()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_core::error::Result as CoreResult;
    use agent_core::provider::ChatProvider;
    use agent_core::session::SessionStore;
    use agent_core::tools::{ToolRegistry, ToolSpec};
    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use tower::ServiceExt;

    struct Canned;

    #[async_trait]
    impl ChatProvider for Canned {
        async fn chat(&self, _: &[Message], _: &[ToolSpec]) -> CoreResult<Message> {
            Ok(Message::assistant("canned reply"))
        }
    }

    struct Streaming;

    #[async_trait]
    impl ChatProvider for Streaming {
        async fn chat(&self, _: &[Message], _: &[ToolSpec]) -> CoreResult<Message> {
            unreachable!()
        }
        async fn chat_stream(
            &self,
            _: &[Message],
            _: &[ToolSpec],
            on_delta: agent_core::stream::DeltaFn<'_>,
        ) -> CoreResult<Message> {
            on_delta("tok");
            on_delta("ens");
            Ok(Message::assistant("tokens"))
        }
    }

    fn state(dir: &std::path::Path, configured: bool) -> Shared {
        let store = SessionStore::new(dir.join("sessions"));
        let agent = configured.then(|| {
            Arc::new(Agent::new(
                Arc::new(Canned),
                Arc::new(ToolRegistry::default()),
                store.clone(),
                "sys".into(),
                3,
            ))
        });
        Arc::new(AppState::new(
            agent,
            store,
            "test-<model>".into(),
            (!configured).then(|| "provider.base_url is not set".into()),
        ))
    }

    fn get_req(uri: &str, host: &str) -> HttpRequest<Body> {
        HttpRequest::get(uri)
            .header("host", host)
            .body(Body::empty())
            .unwrap()
    }

    fn chat_req(body: serde_json::Value) -> HttpRequest<Body> {
        HttpRequest::post("/api/chat")
            .header("host", "127.0.0.1:8787")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    async fn text(resp: Response) -> String {
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    #[tokio::test]
    async fn health_reports_configuration() {
        let dir = tempfile::tempdir().unwrap();
        let resp = router(state(dir.path(), true))
            .oneshot(get_req("/healthz", "127.0.0.1:8787"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v: serde_json::Value = serde_json::from_str(&text(resp).await).unwrap();
        assert_eq!(v["status"], "ok");
        assert_eq!(v["configured"], true);
    }

    #[tokio::test]
    async fn index_is_server_rendered_and_escaped() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        st.store.append("s1", &Message::user("<b>hi</b>")).unwrap();
        let html = text(
            router(st)
                .oneshot(get_req("/", "localhost:8787"))
                .await
                .unwrap(),
        )
        .await;
        assert!(html.contains("test-&lt;model&gt;"));
        assert!(html.contains("data-id=\"s1\">&lt;b&gt;hi&lt;/b&gt;"));
        assert!(!html.contains("{{"));
    }

    #[tokio::test]
    async fn rejects_foreign_host_and_origin() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(state(dir.path(), true));
        let r = app
            .clone()
            .oneshot(get_req("/healthz", "evil.example.com"))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        let req = HttpRequest::get("/healthz")
            .header("host", "127.0.0.1:8787")
            .header("origin", "https://evil.example.com")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            app.clone().oneshot(req).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
        // Another loopback origin (a different local web app) is foreign too.
        let req = HttpRequest::get("/healthz")
            .header("host", "127.0.0.1:8787")
            .header("origin", "http://127.0.0.1:9999")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            app.clone().oneshot(req).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
        let req = HttpRequest::get("/healthz")
            .header("host", "localhost:8787")
            .header("origin", "http://localhost:8787")
            .body(Body::empty())
            .unwrap();
        assert_eq!(app.oneshot(req).await.unwrap().status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn responses_carry_hardening_headers() {
        let dir = tempfile::tempdir().unwrap();
        let r = router(state(dir.path(), true))
            .oneshot(get_req("/", "127.0.0.1:8787"))
            .await
            .unwrap();
        let csp = r.headers()[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap();
        assert!(csp.contains("frame-ancestors 'none'") && csp.contains("default-src 'none'"));
        assert_eq!(r.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    }

    #[tokio::test]
    async fn chat_is_rejected_when_all_slots_are_busy() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        let _held = st
            .chat_slots
            .clone()
            .acquire_many_owned(MAX_CONCURRENT_CHATS as u32)
            .await
            .unwrap();
        let r = router(st)
            .oneshot(chat_req(json!({"message": "x"})))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    async fn chat_streams_events_and_persists_session() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        let resp = router(st.clone())
            .oneshot(chat_req(json!({"message": "hello"})))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = text(resp).await;
        let order: Vec<_> = ["event: session", "event: message", "event: done"]
            .iter()
            .map(|m| {
                body.find(m)
                    .unwrap_or_else(|| panic!("missing {m} in {body}"))
            })
            .collect();
        assert!(order.windows(2).all(|w| w[0] < w[1]));
        assert!(body.contains("canned reply"));

        let list = st.store.list().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].messages, 2);
    }

    #[tokio::test]
    async fn chat_emits_a_delta_event_per_chunk_before_the_final_message() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let agent = Agent::new(
            Arc::new(Streaming),
            Arc::new(ToolRegistry::default()),
            store.clone(),
            "sys".into(),
            3,
        );
        let st = Arc::new(AppState::new(
            Some(Arc::new(agent)),
            store,
            "m".into(),
            None,
        ));
        let body = text(
            router(st)
                .oneshot(chat_req(json!({"message": "hi"})))
                .await
                .unwrap(),
        )
        .await;
        let at = |needle: &str| {
            body.find(needle)
                .unwrap_or_else(|| panic!("missing {needle} in {body}"))
        };
        assert_eq!(body.matches("event: delta").count(), 2);
        assert!(at("data: {\"text\":\"tok\"}") < at("data: {\"text\":\"ens\"}"));
        assert!(at("event: delta") < at("event: message"));
        assert!(body.contains("data: {\"text\":\"tokens\"}"));
    }

    #[tokio::test]
    async fn chat_validates_input_and_configuration() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(state(dir.path(), true));
        let r = app
            .clone()
            .oneshot(chat_req(json!({"message": "  "})))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        let r = app
            .oneshot(chat_req(json!({"message": "x", "session_id": "../x"})))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);

        let r = router(state(dir.path(), false))
            .oneshot(chat_req(json!({"message": "x"})))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(text(r).await.contains("base_url"));
    }

    #[tokio::test]
    async fn session_endpoints() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path(), true);
        st.store.append("s1", &Message::user("q")).unwrap();
        let app = router(st);
        let r = app
            .clone()
            .oneshot(get_req("/api/sessions", "127.0.0.1:1"))
            .await
            .unwrap();
        assert!(text(r).await.contains("\"s1\""));
        let r = app
            .clone()
            .oneshot(get_req("/api/sessions/s1", "127.0.0.1:1"))
            .await
            .unwrap();
        assert!(text(r).await.contains("\"q\""));
        let r = app
            .clone()
            .oneshot(get_req("/api/sessions/nope", "127.0.0.1:1"))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        let r = app
            .oneshot(get_req("/api/sessions/a.b", "127.0.0.1:1"))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn loopback_host_parsing() {
        assert!(is_loopback_host("127.0.0.1:80"));
        assert!(is_loopback_host("localhost"));
        assert!(is_loopback_host("[::1]:8787"));
        assert!(!is_loopback_host("127.0.0.1.evil.com"));
        assert!(!is_loopback_host("example.com:80"));
    }
}
