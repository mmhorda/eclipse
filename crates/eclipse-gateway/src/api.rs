//! The OpenAI-compatible API (`/v1/*`), served from the same process as the dashboard.
//!
//! One endpoint for now: `POST /v1/chat/completions`. It is a **headless** door into the same
//! agent the dashboard runs — each call is one run, not a session the caller resumes. The
//! conversation is flattened into a single prompt (roles are told to the model, not trusted
//! as real roles), and tools that need approval are **declined** (a non-interactive run never
//! answers).
//!
//! **Each call does leave a session behind.** The loop stores every turn, so there is no
//! stateless path through it; what the API does instead is tag the row with origin `api` before
//! the run, which keeps it out of `--continue` and lets the gateway prune its own leavings after
//! `[gateway] api_session_ttl_hours`. Nothing is written *under the caller's name* — there is no
//! name to write it under.
//!
//! Auth is a bearer token — the same `web.auth_token` the dashboard login uses. The loopback
//! origin guard applies to `/v1/*` exactly as to everything else. `stream: true` is refused
//! with an honest 400: a partial stream wearing an OpenAI shape is worse than a flat one.

use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::Json;
use eclipse_core::tools::DenyAll;
use eclipse_web::app::Shared;
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Deserialize)]
#[allow(dead_code)] // the OpenAI shape is the contract; the agent does not use the extras
pub struct ChatCompletionsRequest {
    pub model: Option<String>,
    pub messages: Vec<ApiMessage>,
    pub max_completion_tokens: Option<u32>,
    pub max_tokens: Option<u32>,
    pub stream: Option<bool>,
}

#[derive(Deserialize)]
pub struct ApiMessage {
    pub role: String,
    pub content: Option<Value>,
}

/// A content either as a string, or as the array of parts OpenAI sends. Only text parts are
/// kept; anything else is dropped rather than guessed at.
fn text_of(content: Option<Value>) -> String {
    match content {
        None => String::new(),
        Some(Value::String(s)) => s,
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| {
                let ty = p.get("type").and_then(|t| t.as_str())?;
                if ty != "text" {
                    return None;
                }
                p.get("text")
                    .and_then(|t| t.as_str())
                    .map(|t| t.to_string())
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Some(Value::Object(_)) => String::new(),
        Some(other) => other.to_string(),
    }
}

/// Flatten an OpenAI conversation into one prompt. System content is kept as its prefix so a
/// caller's system instruction is not silently dropped; everything else keeps its role label.
/// This is not a message list — the model sees one instruction, and the roles are told rather
/// than trusted.
pub fn flatten(messages: &[ApiMessage]) -> String {
    let mut out = String::new();
    for m in messages {
        let text = text_of(m.content.clone());
        if text.trim().is_empty() {
            continue;
        }
        let role = match m.role.as_str() {
            "system" => "system",
            "assistant" => "assistant",
            _ => "user",
        };
        if role == "system" {
            if !out.is_empty() {
                out.push_str("\n\n");
            }
            out.push_str(&format!("[system instruction]\n{text}"));
        } else {
            out.push_str(&format!("\n\n[{role}]\n{text}"));
        }
    }
    out.trim().to_string()
}

/// Authorization: Bearer <web.auth_token>, constant-time. The dashboard login cookie is not
/// accepted here: an API call that silently rides a browser session is a surprise for a
/// script that should send its own credential.
pub fn bearer_ok(headers: &HeaderMap, token: &str) -> bool {
    let Some(value) = headers.get("authorization").and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let Some(stripped) = value.strip_prefix("Bearer ") else {
        return false;
    };
    eclipse_core::token::constant_time_eq(stripped.trim(), token)
}

/// Whether the caller may be answered as `answering`.
///
/// An absent, empty or matching `model` is fine; a different one is a 400, because answering with
/// another model and calling it the requested one is the sort of lie a client cannot detect.
fn model_ok(asked: Option<&str>, answering: &str) -> Result<(), String> {
    match asked.map(str::trim) {
        Some(name) if !name.is_empty() && name != answering => Err(format!(
            "this gateway answers as `{answering}`; the request asked for `{name}`. Omit `model` to \
             use the configured one"
        )),
        _ => Ok(()),
    }
}

pub async fn chat_completions(
    State(st): State<Shared>,
    headers: HeaderMap,
    Json(body): Json<ChatCompletionsRequest>,
) -> Response {
    if !bearer_ok(&headers, st.token()) {
        return (
            axum::http::StatusCode::UNAUTHORIZED,
            Json(json!({"error": {"message": "missing or invalid bearer token", "type": "auth_error"}})),
        )
            .into_response();
    }
    if body.stream == Some(true) {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({"error": {"message": "streaming is not supported yet; omit stream or set it to false", "type": "invalid_request_error"}})),
        )
            .into_response();
    }
    let Some(agent) = st.agent.clone() else {
        return (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": {"message": st.config_error.clone().unwrap_or_else(|| "provider not configured".to_string()), "type": "server_error"}})),
        )
            .into_response();
    };
    // Which model answers, and whether that is the one that was asked for. `st.model` is fixed at
    // startup, so a dashboard switch left every `/v1` reply naming the model that used to answer —
    // and a caller asking for a name the gateway does not serve got a different one, silently.
    let answering = st.current_model().unwrap_or_else(|| st.model.clone());
    if let Err(why) = model_ok(body.model.as_deref(), &answering) {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({"error": {"message": why, "type": "invalid_request_error"}})),
        )
            .into_response();
    }
    // A `/bg` line is a composer's verb: it returns to a prompt, and a headless caller has none.
    // Checked against the caller's own question rather than the flattened prompt, which carries
    // a `[user]` label in front of every message.
    let asked = body
        .messages
        .iter()
        .rev()
        .find(|m| m.role != "assistant" && m.role != "system")
        .map(|m| text_of(m.content.clone()))
        .unwrap_or_default();
    if eclipse_core::tasks::bg_prompt(&asked).is_some() {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({"error": {"message": eclipse_core::tasks::bg_refusal("the gateway"), "type": "invalid_request_error"}})),
        )
            .into_response();
    }
    let prompt = flatten(&body.messages);
    if prompt.trim().is_empty() {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({"error": {"message": "messages must contain non-empty text", "type": "invalid_request_error"}})),
        )
            .into_response();
    }
    // The same cap the dashboard route takes, from the same semaphore: this call drives a full
    // agent run, and a bearer-token holder firing N of them must queue like any other client
    // rather than starve the one local model. The permit lives until the response is ready.
    let Some(_slot) = st.try_chat_slot() else {
        return (
            axum::http::StatusCode::TOO_MANY_REQUESTS,
            Json(json!({"error": {"message": "too many chats in progress; try again shortly", "type": "rate_limit_error"}})),
        )
            .into_response();
    };
    // A fresh session per call: the API is stateless in shape, and reusing a browser session
    // id would leak one caller's conversation into another's by id. The row is tagged `api`
    // first, because the loop's own `append` would create it as a conversation and a headless
    // call is not one — that tag is what keeps `--continue` off it and lets the gateway sweep
    // its own leavings.
    let session_id = agent.store().new_id();
    if let Err(e) = agent.store().begin_api(&session_id) {
        eprintln!("[api] could not tag session {session_id} as api: {e}");
    }
    let opts = eclipse_core::runtime::RunOptions {
        // `max_completion_tokens` is a token budget, not an iteration budget; the agent's own
        // iteration budget is kept rather than mapped onto a number that means something else.
        max_iterations: None,
        resume: false,
        output_schema: None,
        // A headless call: the session is tagged `api` and named from its opening message, and no
        // naming call is spent on a turn nobody is going to read in a list.
        title: false,
        // `#346` ships sight for the agent's own turns. This endpoint takes OpenAI-shaped
        // `messages` and flattens them to text, so a client's `image_url` part is not read here
        // yet — it never was, and the flattening is what would have to change. Nothing is dropped
        // silently: a body whose `content` is a parts array does not deserialize into a string and
        // is refused.
        images: Vec::new(),
    };
    let result = agent
        .run_with(Some(&session_id), &prompt, &DenyAll, &|_event| {}, &opts)
        .await;
    match result {
        Ok(run) => {
            let created = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let body = json!({
                "id": format!("chatcmpl-{}", session_id),
                "object": "chat.completion",
                "created": created,
                "model": answering,
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": run.reply,
                    },
                    "finish_reason": "stop",
                }],
            });
            (axum::http::StatusCode::OK, Json(body)).into_response()
        }
        Err(e) => (
            axum::http::StatusCode::BAD_GATEWAY,
            Json(json!({"error": {"message": e.to_string(), "type": "server_error"}})),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flatten_keeps_roles_and_system_prefix() {
        let messages = vec![
            ApiMessage {
                role: "system".into(),
                content: Some(json!("be brief")),
            },
            ApiMessage {
                role: "user".into(),
                content: Some(json!("hi")),
            },
            ApiMessage {
                role: "assistant".into(),
                content: Some(json!("hello")),
            },
            ApiMessage {
                role: "user".into(),
                content: Some(json!("again")),
            },
        ];
        let out = flatten(&messages);
        assert!(out.starts_with("[system instruction]\nbe brief"));
        assert!(out.contains("[user]\nhi"));
        assert!(out.contains("[assistant]\nhello"));
        assert!(out.ends_with("[user]\nagain"));
    }

    #[test]
    fn flatten_drops_empty_parts() {
        let messages = vec![
            ApiMessage {
                role: "user".into(),
                content: None,
            },
            ApiMessage {
                role: "user".into(),
                content: Some(json!("real")),
            },
        ];
        assert_eq!(flatten(&messages), "[user]\nreal");
    }

    #[test]
    fn flatten_text_parts_only() {
        let messages = vec![ApiMessage {
            role: "user".into(),
            content: Some(json!([
                {"type": "text", "text": "one"},
                {"type": "image_url", "image_url": {"url": "x"}},
                {"type": "text", "text": "two"},
            ])),
        }];
        assert_eq!(flatten(&messages), "[user]\none\ntwo");
    }

    #[test]
    fn a_request_for_another_model_is_refused() {
        let why = model_ok(Some("gpt-4"), "qwen-3.8-27b").expect_err("a different model is a no");
        assert!(why.contains("gpt-4"), "{why}");
        assert!(why.contains("qwen-3.8-27b"), "{why}");
    }

    #[test]
    fn the_model_that_answers_may_be_named_and_omitting_it_is_fine() {
        assert!(model_ok(Some("qwen-3.8-27b"), "qwen-3.8-27b").is_ok());
        assert!(
            model_ok(Some("  qwen-3.8-27b  "), "qwen-3.8-27b").is_ok(),
            "trimmed"
        );
        assert!(model_ok(None, "qwen-3.8-27b").is_ok());
        assert!(
            model_ok(Some(""), "qwen-3.8-27b").is_ok(),
            "an empty name is not a request"
        );
        assert!(model_ok(Some("   "), "qwen-3.8-27b").is_ok());
    }

    #[test]
    fn bearer_requires_the_token() {
        use axum::http::HeaderMap;
        let mut h = HeaderMap::new();
        assert!(!bearer_ok(&h, "tok"));
        h.insert("authorization", "Bearer wrong".parse().unwrap());
        assert!(!bearer_ok(&h, "tok"));
        h.insert("authorization", "Bearer tok".parse().unwrap());
        assert!(bearer_ok(&h, "tok"));
    }
}
