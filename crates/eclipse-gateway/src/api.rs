//! The OpenAI-compatible API (`/v1/*`), served from the same process as the dashboard.
//!
//! Three routes: `POST /v1/chat/completions`, `GET /v1/models`, and the same chat route with
//! `stream: true` answered as server-sent events. It is a **headless** door into the same agent
//! the dashboard runs: the caller's conversation is flattened into one prompt (roles are told to
//! the model, not trusted as real roles), and tools that need approval are **declined** (a
//! non-interactive run has nobody to ask).
//!
//! **Each call does leave a session behind.** The loop stores every turn, so there is no
//! stateless path through it; what the API does instead is tag the row with origin `api` before
//! the run, which keeps it out of `--continue` and lets the gateway prune its own leavings after
//! `[gateway] api_session_ttl_hours`. Nothing is written *under the caller's name* — there is no
//! name to write it under.
//!
//! `#2999`: `stream: true` answers `data: <chunk>` events ending `data: [DONE]`, built from the
//! loop's own `AgentEvent`s; `tools` is passed through as the caller's own function definitions —
//! Eclipse never runs one, a call naming one comes back as `finish_reason: "tool_calls"`; and
//! `GET /v1/models` lists what the endpoint serves, in the OpenAI model-list shape.
//!
//! Auth is a bearer token — the same `web.auth_token` the dashboard login uses. The loopback
//! origin guard applies to `/v1/*` exactly as to everything else.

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
    /// How many choices the caller wants. One is all this build answers, and asking for more used
    /// to be ignored in silence — a client that reads `choices[0]` and counts three gets one and no
    /// way to know (`#425`).
    pub n: Option<u32>,
    pub stream: Option<bool>,
    /// `#2999`: the caller's own function definitions. Passed through to the run, never executed
    /// by Eclipse's registry — a call naming one comes back as `tool_calls`.
    #[serde(default)]
    pub tools: Vec<ApiTool>,
    /// `#2999`: `auto` · `none` · `required`, or `{"type":"function","function":{"name":…}}`.
    /// `none` withholds Eclipse's own tools too, or the caller's constraint is a lie.
    #[serde(default)]
    pub tool_choice: Option<Value>,
    /// `#2999`: `{"include_usage": true}` asks for `usage` on the final chunk. `TurnStats` is the
    /// only honest number this endpoint has, so it is sent there and nowhere else.
    #[serde(default)]
    pub stream_options: Option<Value>,
}

/// One of the caller's function definitions, in the shape OpenAI sends.
#[derive(Deserialize, Clone)]
pub struct ApiTool {
    #[serde(rename = "type", default = "function_kind")]
    pub kind: String,
    pub function: ApiFunction,
}

fn function_kind() -> String {
    "function".into()
}

#[derive(Deserialize, Clone)]
pub struct ApiFunction {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub parameters: Value,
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

/// The `image_url` parts of a content, as parts the message can carry (`#364`).
///
/// A client sending a picture to an OpenAI-shaped endpoint sends it here, and this endpoint used to
/// throw the part away — the request succeeded and the model answered about a picture it never saw,
/// which is the worst shape a bug can take. The rule is the core's, the same one the dashboard's
/// composer applies, so both surfaces refuse the same thing in the same words.
fn images_of(content: Option<&Value>) -> Result<Vec<eclipse_core::message::ImagePart>, String> {
    let Some(Value::Array(parts)) = content else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for part in parts {
        if part.get("type").and_then(|ty| ty.as_str()) != Some("image_url") {
            continue;
        }
        let url = part
            .get("image_url")
            .and_then(|value| value.get("url"))
            .and_then(|value| value.as_str())
            .ok_or_else(|| {
                "an `image_url` part has no `url`; send {\"type\": \"image_url\", \"image_url\":                  {\"url\": \"data:image/png;base64,...\"}}"
                    .to_string()
            })?;
        out.push(eclipse_core::message::ImagePart::from_data_url("", url)?);
    }
    Ok(out)
}

/// How many `image_url` parts a content declares, without reading them. Used only to say what did
/// not travel, so a malformed part is reported by `images_of` rather than counted twice.
fn picture_count(content: Option<&Value>) -> usize {
    match content {
        Some(Value::Array(parts)) => parts
            .iter()
            .filter(|part| part.get("type").and_then(|ty| ty.as_str()) == Some("image_url"))
            .count(),
        _ => 0,
    }
}

/// Flatten an OpenAI conversation into one prompt. System content is kept as its prefix so a
/// caller's system instruction is not silently dropped; everything else keeps its role label.
/// This is not a message list — the model sees one instruction, and the roles are told rather
/// than trusted.
///
/// `carried` is the message whose pictures ride this call (`#364`). One flattened prompt cannot
/// tell a picture attached now from one attached ten minutes ago, so only that message's pictures
/// travel as pictures; a picture on any other message is named in the text where it stood. Either
/// way it is not dropped without a word.
pub fn flatten_carrying(messages: &[ApiMessage], carried: Option<usize>) -> String {
    let mut out = String::new();
    for (index, m) in messages.iter().enumerate() {
        let mut text = text_of(m.content.clone());
        let pictures = picture_count(m.content.as_ref());
        if pictures > 0 {
            if Some(index) == carried {
                if text.trim().is_empty() {
                    text = "(the attached picture)".to_string();
                }
            } else {
                if !text.trim().is_empty() {
                    text.push('\n');
                }
                text.push_str(&format!(
                    "[{pictures} picture(s) attached to this message did not travel: one flattened \
                     prompt can only carry the last message's pictures]"
                ));
            }
        }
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

/// `#2999`: the caller's own tool definitions, as the loop's specs. A name that collides with a
/// tool Eclipse already has is dropped rather than shadowing it — an Eclipse tool under a
/// client's description would be a call that runs something the caller did not describe.
fn caller_specs(tools: &[ApiTool], eclipse_names: &[String]) -> Vec<eclipse_core::tools::ToolSpec> {
    tools
        .iter()
        .filter(|t| t.kind == "function")
        .filter(|t| !t.function.name.trim().is_empty())
        .filter(|t| !eclipse_names.iter().any(|n| n == &t.function.name))
        .map(|t| eclipse_core::tools::ToolSpec {
            kind: "function",
            function: eclipse_core::tools::ToolSpecFunction {
                name: t.function.name.clone(),
                description: t.function.description.clone(),
                parameters: t.function.parameters.clone(),
            },
        })
        .collect()
}

/// `#2999`: the caller's `tool_choice`, as the core's. `auto` · `none` · `required`, or the
/// function object; anything else is refused with the sentence naming what was understood rather
/// than guessed at.
fn caller_tool_choice(
    choice: Option<&Value>,
) -> Result<Option<eclipse_core::hooks::ToolChoice>, String> {
    use eclipse_core::hooks::ToolChoice;
    let Some(choice) = choice else {
        return Ok(None);
    };
    if let Some(word) = choice.as_str() {
        return match word.trim() {
            "auto" => Ok(Some(ToolChoice::Auto)),
            "none" => Ok(Some(ToolChoice::None)),
            "required" => Ok(Some(ToolChoice::Required)),
            other => Err(format!(
                "tool_choice = `{other}` is not one of auto, none, required, or a named function"
            )),
        };
    }
    if let Some(name) = choice
        .get("function")
        .and_then(|f| f.get("name"))
        .and_then(|n| n.as_str())
    {
        return Ok(Some(ToolChoice::Function(name.to_string())));
    }
    Err(format!(
        "tool_choice {choice} is not one of auto, none, required, or a named function"
    ))
}

/// `#2999`: one OpenAI chunk frame. `delta` is the content fragment (or empty), and the caller
/// decides the finish reason on the last one.
fn chunk_frame(id: &str, created: u64, model: &str, delta: Value, finish: Option<&str>) -> Value {
    json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": created,
        "model": model,
        "choices": [{
            "index": 0,
            "delta": delta,
            "finish_reason": finish,
        }],
    })
}

/// `#2999`: the OpenAI `tool_calls` array for the calls a caller's own function was asked for.
fn tool_calls_json(calls: &[eclipse_core::message::ToolCall]) -> Value {
    Value::Array(
        calls
            .iter()
            .enumerate()
            .map(|(index, call)| {
                json!({
                    "index": index,
                    "id": call.id,
                    "type": "function",
                    "function": {
                        "name": call.function.name,
                        "arguments": call.function.arguments,
                    },
                })
            })
            .collect(),
    )
}

/// `#2999`: `GET /v1/models` — what this endpoint serves, in the OpenAI model-list shape.
pub async fn models(State(st): State<Shared>, headers: HeaderMap) -> Response {
    if !bearer_ok(&headers, st.token()) {
        return (
            axum::http::StatusCode::UNAUTHORIZED,
            Json(json!({"error": {"message": "missing or invalid bearer token", "type": "auth_error"}})),
        )
            .into_response();
    }
    let Some(agent) = st.agent() else {
        return (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": {"message": st.config_error().unwrap_or_else(|| "provider not configured".to_string()), "type": "server_error"}})),
        )
            .into_response();
    };
    let in_force = st.current_model().unwrap_or_else(|| st.model());
    // The endpoint's own answer, because a client that lists before chatting is asking what it
    // may send. An unreachable endpoint is not an empty list: the model in force is still a true
    // answer to "what does this gateway serve", so it is named either way.
    let mut ids: Vec<String> = agent.list_models().await.unwrap_or_default();
    if !ids.iter().any(|m| m == &in_force) && !in_force.is_empty() {
        ids.insert(0, in_force.clone());
    }
    let data: Vec<Value> = ids
        .iter()
        .map(|id| {
            json!({
                "id": id,
                "object": "model",
                "owned_by": "eclipse",
            })
        })
        .collect();
    (
        axum::http::StatusCode::OK,
        Json(json!({"object": "list", "data": data})),
    )
        .into_response()
}

/// Authorization: Bearer <web.auth_token>, constant-time. The dashboard login cookie is not
/// accepted here: an API call that silently rides a browser session is a surprise for a
/// script that should send its own credential.
pub fn bearer_ok(headers: &HeaderMap, token: &str) -> bool {
    let Some(value) = headers.get("authorization").and_then(|v| v.to_str().ok()) else {
        return false;
    };
    // `#425`: RFC 7235 makes the scheme case-insensitive, and `bearer <token>` is what curl
    // examples and several SDKs produce. Matching only the capitalised form answered them 401.
    let Some((scheme, rest)) = value.split_once(' ') else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("bearer") {
        return false;
    }
    let stripped = rest;
    eclipse_core::token::constant_time_eq(stripped.trim(), token)
}

/// The token, checked as a layer rather than only inside the handler.
///
/// `#574`: the handler's check ran after its `Bytes` extractor, and an extractor buffers the
/// body before the handler is entered. A caller with no token and a body past the limit was
/// therefore answered `413` — by a limit on a request it had never authenticated to — instead
/// of the `401` every other refusal here is. A middleware runs before extraction, so this is
/// the first thing the request meets.
pub async fn require_bearer(
    State(st): State<Shared>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if !bearer_ok(request.headers(), st.token()) {
        return (
            axum::http::StatusCode::UNAUTHORIZED,
            Json(json!({"error": {"message": "missing or invalid bearer token", "type": "auth_error"}})),
        )
            .into_response();
    }
    next.run(request).await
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

/// `#394`: how a failed run is answered.
///
/// Every failure used to be a 502 carrying `e.to_string()`, which said three wrong things at once:
/// that this process's own failure (a store, a config, a file) is the upstream's fault; that a
/// refusal the core words for a person is a server error; and — in the text — the provider's URL,
/// whatever the model server answered with, and paths on this machine. The class is what a caller
/// can act on, the sentence the core wrote for a refusal is what it needs to read, and everything
/// else is the operator's business in the log.
fn failure(err: &eclipse_core::Error) -> (axum::http::StatusCode, &'static str, String) {
    match err {
        // The model did not answer: the caller's request was fine and nothing else can be said
        // about it without handing out the endpoint or the server's body.
        eclipse_core::Error::Provider(_) => (
            axum::http::StatusCode::BAD_GATEWAY,
            "server_error",
            "the model backend failed to answer; the gateway log has the detail".to_string(),
        ),
        // Not a failure of the machinery at all: the turn was refused before it ran, and the
        // sentence exists so every surface prints it word for word (`#346`).
        eclipse_core::Error::Vision(sentence) => (
            axum::http::StatusCode::BAD_REQUEST,
            "invalid_request_error",
            sentence.clone(),
        ),
        // The model's own doing, and the number is the only thing that explains it.
        eclipse_core::Error::MaxIterations(iterations) => (
            axum::http::StatusCode::BAD_GATEWAY,
            "server_error",
            format!("the model did not produce a final answer within {iterations} iterations"),
        ),
        _ => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            "the gateway could not run the request; the gateway log has the detail".to_string(),
        ),
    }
}

/// `#393`: the body arrives as bytes, not as a parsed `Json`.
///
/// Extractors run before the handler does, in argument order, so `Json<…>` parsed (and answered
/// 415 without a JSON content-type, 400 on a syntax error, 422 on the wrong shape, each with
/// serde's own wording and no envelope) before the bearer check could run — an unauthenticated
/// caller was told its JSON was wrong by an endpoint it had not authenticated to, and no OpenAI
/// client could read the answer. The token is now the first thing consulted and the parse is the
/// caller's own business afterwards.
pub async fn chat_completions(
    State(st): State<Shared>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if !bearer_ok(&headers, st.token()) {
        return (
            axum::http::StatusCode::UNAUTHORIZED,
            Json(json!({"error": {"message": "missing or invalid bearer token", "type": "auth_error"}})),
        )
            .into_response();
    }
    let body: ChatCompletionsRequest = match serde_json::from_slice(&body) {
        Ok(body) => body,
        Err(e) => {
            return (
                axum::http::StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": format!("the request body is not a chat-completions request: {e}"), "type": "invalid_request_error"}})),
            )
                .into_response();
        }
    };
    if let Some(n) = body.n.filter(|n| *n != 1) {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({"error": {"message": format!("n = {n} is not supported: this build answers one choice, so omit n or set it to 1"), "type": "invalid_request_error"}})),
        )
            .into_response();
    }
    // Refused rather than ignored: the run produces the model's whole reply, so a cap here would
    // be honoured by nothing and the client would read `finish_reason: "stop"` on an answer it
    // asked to be shorter (`#756`). Saying no is the same treatment `n` and `stream` get.
    if let Some(cap) = body.max_completion_tokens.or(body.max_tokens) {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({"error": {"message": format!(
                "max_tokens = {cap} is not supported: this build returns the model's whole reply, \
                 so a cap here would be ignored — omit it and cap the output on your side"
            ), "type": "invalid_request_error"}})),
        )
            .into_response();
    }
    let Some(agent) = st.agent() else {
        return (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": {"message": st.config_error().unwrap_or_else(|| "provider not configured".to_string()), "type": "server_error"}})),
        )
            .into_response();
    };
    // Which model answers, and whether that is the one that was asked for. `st.model` is fixed at
    // startup, so a dashboard switch left every `/v1` reply naming the model that used to answer —
    // and a caller asking for a name the gateway does not serve got a different one, silently.
    let answering = st.current_model().unwrap_or_else(|| st.model());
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
    let carried = body
        .messages
        .iter()
        .rposition(|m| m.role != "assistant" && m.role != "system");
    let asked = carried
        .map(|index| text_of(body.messages[index].content.clone()))
        .unwrap_or_default();
    if eclipse_core::tasks::bg_prompt(&asked).is_some() {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({"error": {"message": eclipse_core::tasks::bg_refusal("the gateway"), "type": "invalid_request_error"}})),
        )
            .into_response();
    }
    // `#364`: a caller's `image_url` part rides the turn instead of being dropped. Refused with a
    // sentence naming the part when it is not a picture this build can carry, because a client that
    // sent a bad attachment and got a confident answer about it has no way to find out.
    let images = match carried.map(|index| images_of(body.messages[index].content.as_ref())) {
        Some(Ok(images)) => images,
        Some(Err(sentence)) => {
            return (
                axum::http::StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": sentence, "type": "invalid_request_error"}})),
            )
                .into_response();
        }
        None => Vec::new(),
    };
    let prompt = flatten_carrying(&body.messages, carried);
    if prompt.trim().is_empty() {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({"error": {"message": "messages must contain non-empty text", "type": "invalid_request_error"}})),
        )
            .into_response();
    }
    // `#2999`, `#3179`: the caller's own function definitions, and what it said about using them.
    // Derive Eclipse's tool names from the live `agent` (including built-ins, plugins, and MCP
    // tools) so colliding caller tool names are actually dropped rather than shadowing them.
    let eclipse_names: Vec<String> = agent.tool_names();
    let caller_tools = caller_specs(&body.tools, &eclipse_names);
    let tool_choice = match caller_tool_choice(body.tool_choice.as_ref()) {
        Ok(choice) => choice,
        Err(sentence) => {
            return (
                axum::http::StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": sentence, "type": "invalid_request_error"}})),
            )
                .into_response();
        }
    };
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
        // `#395`: the tag is the only thing that keeps this call's session out of the user's
        // conversation list and inside `prune_api_sessions`, and the loop's `append` would create
        // the row untagged if the run started anyway. A call that cannot be tagged is not worth
        // running: it would leave a conversation nobody can tell from one a person had.
        let (status, kind, message) = failure(&e);
        eprintln!("[api] could not tag session {session_id} as api: {e}");
        return (
            status,
            Json(json!({"error": {"message": message, "type": kind}})),
        )
            .into_response();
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
        // `#364`: the last message's `image_url` parts, already checked by the core's rule. From
        // here on the turn is an ordinary one — the same sight plan, the same describe route, the
        // same refusal when the answering model cannot see.
        images,
        // `#646`: the channel exists on this path too, and an API caller simply never fills it —
        // an assistant API has no keyboard between its requests.
        steer: Default::default(),
        // `#3087`: and no front holds a card for a call made here, so the registry is the run's own.
        calls: Default::default(),
        // `#1344`: the gateway outlives the response, and the response was being held open for the
        // bank. A caller that hangs up after the answer is not cancelling a write.
        retain_in_background: true,
        // `#1485`: nothing to draw here. An API caller reads one JSON body, and there is no surface
        // for the write's line — the run still reports it to the borrowed sink, which is a no-op.
        retain_events: None,
        // `#2999`: the caller's own tools ride the request and come back un-executed; and its
        // `tool_choice`, which `none` means over Eclipse's own tools as well.
        caller_tools,
        tool_choice,
        // `#3015`: the OpenAI door takes the agent's own wall clock. A caller's own timeout is the
        // HTTP client's business, and `[agent] turn_timeout_secs` ships as 0 — no bound — until
        // the key lands in the release commit.
        turn_timeout: None,
    };
    // `#2999`: `stream: true` answers server-sent events built from the loop's own events. The
    // status line is 200 by the time the first chunk is written, so a failure from here on is a
    // final `data:` frame naming the cause — the same rule `failure(&e)` follows.
    if body.stream == Some(true) {
        return stream_completions(st, agent, &session_id, &prompt, &opts, answering, &body).await;
    }
    let result = agent
        .run_with(Some(&session_id), &prompt, &DenyAll, &|_event| {}, &opts)
        .await;
    match result {
        Ok(run) => {
            let created = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            // `#2999`: a call to one of the caller's own tools comes back as `tool_calls` with
            // `finish_reason: "tool_calls"` — Eclipse ran none of them and has no answer to give.
            let (finish, message) = if run.ended == eclipse_core::runtime::RunEnd::CallerTools {
                (
                    "tool_calls",
                    json!({
                        "role": "assistant",
                        "content": run.reply,
                        "tool_calls": tool_calls_json(&run.caller_calls),
                    }),
                )
            } else {
                (
                    // `#425`: always `stop`, because nothing here can tell a truncated reply from a
                    // finished one — the agent's reply is whatever the model said last, and the
                    // provider's own `finish_reason` is not carried out of the loop. Documented
                    // rather than guessed: a client that branches on `length` gets no `length`,
                    // never a wrong `stop` from a reply this endpoint cut.
                    "stop",
                    json!({
                        "role": "assistant",
                        "content": run.reply,
                    }),
                )
            };
            let body = json!({
                "id": format!("chatcmpl-{}", session_id),
                "object": "chat.completion",
                "created": created,
                "model": answering,
                "choices": [{
                    "index": 0,
                    "message": message,
                    "finish_reason": finish,
                }],
                // No `usage`: this endpoint drives a whole agent run, so the tokens spent are the
                // run's (several requests, tool calls, a compaction) and not one completion's. An
                // estimate here would be a number a client meters against that is not the bill.
                // Omitted on purpose — `usage` is optional in the shape.
            });
            (axum::http::StatusCode::OK, Json(body)).into_response()
        }
        Err(e) => {
            let (status, kind, message) = failure(&e);
            // The detail a caller must not have: the provider's URL, whatever the model server
            // answered with, a path on this machine.
            eprintln!("[api] the run failed: {e}");
            (
                status,
                Json(json!({"error": {"message": message, "type": kind}})),
            )
                .into_response()
        }
    }
}

/// `#2999`: `stream: true`, as OpenAI sends it — `data: <chunk>` lines, then `data: [DONE]`.
///
/// The run is the same `run_with` the flat answer uses, with an `on_event` that turns the loop's
/// own events into chunk frames: `Delta` becomes a content delta, `ReasoningDelta` is dropped
/// (OpenAI has no field a client expects — it never becomes content), and the end is a final
/// chunk carrying the finish reason (and, with `stream_options.include_usage`, the run's own
/// `TurnStats` as `usage`). A failure mid-stream cannot become a 400 — the status line is already
/// 200 — so it arrives as a last `data:` frame in the same `{"error":{…}}` shape `failure` uses.
async fn stream_completions(
    st: Shared,
    agent: std::sync::Arc<eclipse_core::runtime::Agent>,
    session_id: &str,
    prompt: &str,
    opts: &eclipse_core::runtime::RunOptions,
    answering: String,
    body: &ChatCompletionsRequest,
) -> Response {
    use axum::response::sse::{Event, KeepAlive, Sse};
    use futures_util::StreamExt;
    let _ = &st;
    let id = format!("chatcmpl-{session_id}");
    let created = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let want_usage = body
        .stream_options
        .as_ref()
        .and_then(|o| o.get("include_usage"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    // `#3178`: use an unbounded channel so fast streaming `Delta` and `TurnStats` frames are never
    // silently dropped by `try_send` while the receiver is still open.
    // `#3180`: tie a `Cancel` token to the SSE receiver's drop so a disconnected client (or
    // shutdown dropping open streams) cancels the spawned agent run instead of leaking it.
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let cancel = eclipse_core::cancel::Cancel::new();
    let run_cancel = cancel.clone();
    let session = session_id.to_string();
    let model = answering.clone();
    let prompt = prompt.to_string();
    let opts = opts.clone();
    tokio::spawn(async move {
        let events = tx.clone();
        // The sink is handed to the run, so it keeps its own copies of the id and the model —
        // the tail of the run still needs them for the final chunk.
        let sink_id = id.clone();
        let sink_model = model.clone();
        let sink = move |event: eclipse_core::runtime::AgentEvent| {
            let frame = match event {
                eclipse_core::runtime::AgentEvent::Delta(text) if !text.is_empty() => {
                    Some(chunk_frame(
                        &sink_id,
                        created,
                        &sink_model,
                        json!({"content": text}),
                        None,
                    ))
                }
                // `#2999`: the run's own `TurnStats` is the only honest `usage` this endpoint
                // has — one turn is several provider requests — so it is sent only when the
                // caller asked for it (`stream_options.include_usage`), on a chunk of its own.
                eclipse_core::runtime::AgentEvent::TurnStats { usage, .. } if want_usage => {
                    Some(json!({
                        "id": sink_id,
                        "object": "chat.completion.chunk",
                        "created": created,
                        "model": sink_model,
                        "choices": [],
                        "usage": {
                            "prompt_tokens": usage.prompt_tokens,
                            "completion_tokens": usage.completion_tokens,
                            "total_tokens": usage.total_tokens,
                        },
                    }))
                }
                // `#2999`: reasoning is Eclipse's own and has no field an OpenAI client expects,
                // so it streams as nothing — never as content.
                _ => None,
            };
            if let Some(frame) = frame {
                let _ = events.send(frame.to_string());
            }
        };
        let result = agent
            .run_cancellable_with(
                Some(&session),
                &prompt,
                &eclipse_core::tools::DenyAll,
                &sink,
                &run_cancel,
                &opts,
            )
            .await;
        match result {
            Ok(run) => {
                let finish = if run.ended == eclipse_core::runtime::RunEnd::CallerTools {
                    "tool_calls"
                } else {
                    "stop"
                };
                let delta = if run.ended == eclipse_core::runtime::RunEnd::CallerTools {
                    json!({"tool_calls": tool_calls_json(&run.caller_calls)})
                } else {
                    json!({})
                };
                let _ = tx.send(chunk_frame(&id, created, &model, delta, Some(finish)).to_string());
                let _ = tx.send("[DONE]".to_string());
            }
            Err(e) => {
                let (_, kind, message) = failure(&e);
                eprintln!("[api] the streamed run failed: {e}");
                let _ = tx.send(json!({"error": {"message": message, "type": kind}}).to_string());
                let _ = tx.send("[DONE]".to_string());
            }
        }
    });
    struct CancelOnDrop {
        rx: tokio::sync::mpsc::UnboundedReceiver<String>,
        cancel: eclipse_core::cancel::Cancel,
    }
    impl Drop for CancelOnDrop {
        fn drop(&mut self) {
            self.cancel.cancel();
        }
    }
    let state = CancelOnDrop { rx, cancel };
    let stream = futures_util::stream::unfold(state, |mut state| async move {
        state.rx.recv().await.map(|line| {
            (
                Ok::<_, std::convert::Infallible>(Event::default().data(line)),
                state,
            )
        })
    });
    Sse::new(stream.boxed())
        .keep_alive(KeepAlive::default())
        .into_response()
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
        let out = flatten_carrying(&messages, None);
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
        assert_eq!(flatten_carrying(&messages, None), "[user]\nreal");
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
        // The text parts are joined in order and the picture part never leaks in as text. Since no
        // message here is the one carrying pictures (`#364`), the part is named as left behind —
        // it is not text, and it is not silently nothing either.
        let out = flatten_carrying(&messages, None);
        assert!(out.starts_with("[user]\none\ntwo\n"), "{out}");
        assert!(
            out.contains("1 picture(s) attached to this message did not travel"),
            "{out}"
        );
        assert!(!out.contains("\"x\""), "the part's url is not text: {out}");
        // And when this message is the one carrying them, the note is gone.
        assert_eq!(flatten_carrying(&messages, Some(0)), "[user]\none\ntwo");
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

    /// `#425`: RFC 7235 makes the scheme case-insensitive, and `bearer` lowercase is what curl
    /// examples and several SDKs emit. It was a 401.
    #[test]
    fn the_bearer_scheme_is_case_insensitive_and_the_token_is_not() {
        use axum::http::HeaderMap;
        for scheme in ["Bearer", "bearer", "BEARER", "BeArEr"] {
            let mut h = HeaderMap::new();
            h.insert("authorization", format!("{scheme} tok").parse().unwrap());
            assert!(bearer_ok(&h, "tok"), "{scheme} must authenticate");
            assert!(!bearer_ok(&h, "TOK"), "the token itself is exact");
        }
        for bad in ["Bearer", "BearerX tok", "Basic tok", ""] {
            let mut h = HeaderMap::new();
            h.insert("authorization", bad.parse().unwrap());
            assert!(!bearer_ok(&h, "tok"), "{bad:?} must not authenticate");
        }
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

    /// `#394`: the class of a failed run is the status, and none of the text is something a caller
    /// can use to map the machine or read a backend's answer.
    #[test]
    fn a_failed_run_is_answered_by_its_class_and_not_by_its_payload() {
        use eclipse_core::Error;

        let (status, kind, message) = failure(&Error::provider(
            "could not reach http://10.1.2.3:9/v1: refused",
        ));
        assert_eq!(status, axum::http::StatusCode::BAD_GATEWAY);
        assert_eq!(kind, "server_error");
        assert!(
            !message.contains("10.1.2.3"),
            "the endpoint is not the caller's business: {message}"
        );

        let (status, _, message) = failure(&Error::Session(
            "no such table: messages at /home/someone/x.db".into(),
        ));
        assert_eq!(status, axum::http::StatusCode::INTERNAL_SERVER_ERROR);
        assert!(
            !message.contains("messages") && !message.contains("/home/"),
            "a store failure is this process's own: {message}"
        );

        // A refusal is not a server error, and its sentence is written to be printed as it is.
        let (status, kind, message) =
            failure(&Error::Vision("say why, then what to change".into()));
        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);
        assert_eq!(kind, "invalid_request_error");
        assert_eq!(message, "say why, then what to change");

        let (status, _, message) = failure(&Error::MaxIterations(3));
        assert_eq!(status, axum::http::StatusCode::BAD_GATEWAY);
        assert!(message.contains('3'), "{message}");
    }

    /// `#364`: a caller's picture is not text and must not go through the text path. This is the
    /// shape an OpenAI client sends, and the endpoint used to answer about a picture it never saw.
    #[test]
    fn an_image_part_becomes_a_picture_the_turn_carries() {
        let content = json!([
            {"type": "text", "text": "what does the sign say?"},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBORw0KGgo="}},
        ]);
        let images = images_of(Some(&content)).expect("a data URL is a picture");
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].mime, "image/png");
        assert_eq!(images[0].url, "data:image/png;base64,iVBORw0KGgo=");
        // Named, not invented: the part carries no filename, and the description block needs one.
        assert_eq!(images[0].name, "picture");

        let messages: Vec<ApiMessage> = vec![ApiMessage {
            role: "user".to_string(),
            content: Some(content),
        }];
        let prompt = flatten_carrying(&messages, Some(0));
        assert!(prompt.contains("what does the sign say?"), "{prompt}");
        assert!(
            !prompt.contains("data:image/png"),
            "the bytes are the part's, not the prompt's: {prompt}"
        );
    }

    /// A picture the endpoint will not carry is refused in the same words the dashboard uses,
    /// rather than being answered about as if it had been seen.
    #[test]
    fn a_picture_that_is_not_a_data_url_is_refused_not_dropped() {
        let content =
            json!([{"type": "image_url", "image_url": {"url": "https://example.com/a.png"}}]);
        let sentence = images_of(Some(&content)).expect_err("a link is not a picture");
        assert!(sentence.contains("base64 data: URL"), "{sentence}");

        let content = json!([{"type": "image_url", "image_url": {"url": "data:application/pdf;base64,iVBORw0KGgo="}}]);
        let sentence = images_of(Some(&content)).expect_err("a PDF is not a picture");
        assert!(
            sentence.contains("not a picture this build can carry"),
            "{sentence}"
        );

        let content = json!([{"type": "image_url"}]);
        let sentence = images_of(Some(&content)).expect_err("no url at all");
        assert!(sentence.contains("has no `url`"), "{sentence}");
    }

    /// One flattened prompt cannot carry two pictures from two messages without lying about when
    /// they arrived: the last message's travel, and an earlier one is named where it stood.
    #[test]
    fn only_the_last_messages_pictures_travel_and_the_rest_are_named() {
        let with = |text: &str| ApiMessage {
            role: "user".to_string(),
            content: Some(json!([
                {"type": "text", "text": text},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBORw0KGgo="}},
            ])),
        };
        let messages = vec![with("earlier"), with("now")];
        let prompt = flatten_carrying(&messages, Some(1));
        assert!(prompt.contains("earlier"), "{prompt}");
        assert!(prompt.contains("did not travel"), "{prompt}");
        assert!(
            prompt.matches("did not travel").count() == 1,
            "the carried message is not named as left behind: {prompt}"
        );

        // A picture-only message is not skipped: the prompt says the turn had one.
        let bare = vec![ApiMessage {
            role: "user".to_string(),
            content: Some(json!([
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBORw0KGgo="}},
            ])),
        }];
        let prompt = flatten_carrying(&bare, Some(0));
        assert!(prompt.contains("(the attached picture)"), "{prompt}");
    }
}
