//! OpenAI-compatible chat-completions client. The endpoint and key come only from config.

use crate::config::ProviderConfig;
use crate::error::{Error, Result};
use crate::message::{Message, Role};
use crate::stream::{DeltaFn, SseParser, StreamAccumulator};
use crate::tools::ToolSpec;
use crate::usage::TurnUsage;
use async_trait::async_trait;
use serde_json::{json, Value};
use std::fmt;
use std::time::Duration;

#[async_trait]
pub trait ChatProvider: Send + Sync {
    /// Send the conversation and return the assistant's reply (text and/or tool calls).
    async fn chat(&self, messages: &[Message], tools: &[ToolSpec]) -> Result<Message>;

    /// Like [`chat`](Self::chat), but reports assistant text through `on_delta` as it is
    /// generated. The returned message is always the complete reply. Providers that
    /// cannot stream just answer normally and emit no deltas.
    async fn chat_stream(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        on_delta: DeltaFn<'_>,
    ) -> Result<Message> {
        let _ = on_delta;
        self.chat(messages, tools).await
    }

    /// One streaming turn with a request patch applied.
    ///
    /// The default refuses a non-empty patch instead of dropping it: a hook that set
    /// `tool_choice` and a provider that ignored it would make the model look irrational for a
    /// reason nothing in the transcript records.
    async fn chat_stream_patched(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        on_delta: DeltaFn<'_>,
        patch: &crate::hooks::RequestPatch,
    ) -> Result<Message> {
        if !patch.is_empty() {
            return Err(Error::Provider(format!(
                "this provider cannot apply a request patch ({} set); use an \
                 OpenAI-compatible provider, or a hook that only observes",
                patch.describe()
            )));
        }
        self.chat_stream(messages, tools, on_delta).await
    }

    /// What the most recent call cost, if the server said. Taken rather than borrowed so a
    /// caller cannot show the same turn twice; providers that do not measure return `None`.
    fn take_usage(&self) -> Option<TurnUsage> {
        None
    }
}

pub struct OpenAiProvider {
    client: reqwest::Client,
    url: String,
    api_key: Option<String>,
    model: String,
    temperature: Option<f64>,
    max_tokens: Option<u32>,
    profile: ProviderProfile,
    stream: bool,
    max_retries: u32,
    retry_base_delay: Duration,
    /// Filled by every call, drained by [`ChatProvider::take_usage`].
    last_usage: std::sync::Mutex<Option<TurnUsage>>,
}

/// How a request is shaped for one backend dialect. Everything here is wire detail: the
/// conversation, the tools and the prompt never depend on it.
///
/// Built in: `openai` and `llamacpp`. A plugin may declare more, and a plugin profile with a
/// built-in's name replaces it, so a backend quirk needs no code change.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderProfile {
    pub name: String,
    /// Send `tool_choice: "auto"` alongside `tools`.
    pub tool_choice: bool,
    /// Ask for `stream_options: {include_usage: true}` (OpenAI reports token usage that way;
    /// some local servers reject the field).
    pub stream_usage: bool,
    /// Field name for [`ProviderConfig::max_tokens`]: `max_tokens` or
    /// `max_completion_tokens`.
    pub max_tokens_field: Option<String>,
    /// Advertise tools at all. `false` for backends that break on the `tools` array.
    pub supports_tools: bool,
    /// Merged into every request body last, so it wins over the fields above. This is the
    /// escape hatch for `chat_template_kwargs`, `reasoning_effort` and friends.
    pub body: serde_json::Value,
}

impl Default for ProviderProfile {
    fn default() -> Self {
        Self::builtin("openai").expect("openai is a built-in profile")
    }
}

impl ProviderProfile {
    fn make(name: &str, tool_choice: bool, stream_usage: bool, body: serde_json::Value) -> Self {
        Self {
            name: name.into(),
            tool_choice,
            stream_usage,
            max_tokens_field: Some("max_tokens".into()),
            supports_tools: true,
            body,
        }
    }

    /// One of the profiles compiled in, or `None` if there is no such built-in.
    pub fn builtin(name: &str) -> Option<Self> {
        match name {
            "openai" | "" => Some(Self::make("openai", true, true, json!({}))),
            // llama.cpp (and most local servers) accept `tools` but choke on
            // `stream_options`; they have no `tool_choice` knob worth sending.
            "llamacpp" => Some(Self::make("llamacpp", false, false, json!({}))),
            _ => None,
        }
    }

    /// Resolve `name` against the built-ins and the profiles plugins declared, plugins
    /// winning on a name collision.
    pub fn resolve(name: &str, from_plugins: &[ProviderProfile]) -> crate::Result<Self> {
        if let Some(p) = from_plugins.iter().find(|p| p.name == name) {
            return Ok(p.clone());
        }
        Self::builtin(name).ok_or_else(|| {
            crate::Error::Config(format!(
                "unknown provider profile {name:?}; built in: openai, llamacpp, or one a \
                 plugin declares"
            ))
        })
    }
}

/// Longest wait honoured from a `Retry-After` header; a server asking for more is
/// treated as a final failure rather than stalling the agent.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(30);

/// Only rate limiting and server-side failures are worth repeating.
fn is_retryable(status: reqwest::StatusCode) -> bool {
    status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
}

/// Wait before retry number `retry` (1-based): base, 2x base, 4x base, ...
fn backoff_delay(base: Duration, retry: u32) -> Duration {
    base.saturating_mul(1u32 << (retry - 1).min(16))
}

/// A `Retry-After` given in seconds (the HTTP-date form is ignored).
fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
        .map(Duration::from_secs)
}

impl fmt::Debug for OpenAiProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiProvider")
            .field("url", &self.url)
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

impl OpenAiProvider {
    pub fn new(cfg: &ProviderConfig) -> Result<Self> {
        Self::with_profiles(cfg, &[])
    }

    /// Build the provider, resolving `provider.profile` against the built-in profiles and
    /// the ones plugins declared.
    pub fn with_profiles(cfg: &ProviderConfig, from_plugins: &[ProviderProfile]) -> Result<Self> {
        let base = cfg.base_url.trim().trim_end_matches('/');
        if base.is_empty() {
            return Err(Error::Config("provider.base_url is not set".into()));
        }
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(cfg.timeout_secs))
            .build()
            .map_err(|e| Error::Provider(e.to_string()))?;
        let profile =
            ProviderProfile::resolve(cfg.profile.as_deref().unwrap_or("openai"), from_plugins)?;
        Ok(Self {
            client,
            url: format!("{base}/chat/completions"),
            api_key: cfg.api_key.clone().filter(|k| !k.is_empty()),
            model: cfg.model.clone(),
            temperature: cfg.temperature,
            max_tokens: cfg.max_tokens,
            profile,
            stream: cfg.stream,
            max_retries: cfg.max_retries,
            retry_base_delay: Duration::from_millis(cfg.retry_base_delay_ms),
            last_usage: std::sync::Mutex::new(None),
        })
    }

    /// The profile in force, for diagnostics.
    pub fn profile_name(&self) -> &str {
        &self.profile.name
    }

    pub fn request_body(&self, messages: &[Message], tools: &[ToolSpec]) -> Value {
        self.request_body_with(messages, tools, &crate::hooks::RequestPatch::default())
    }

    /// The request body with a turn's patch applied. Order matters: profile fields first, the
    /// turn's patch last, because a patch is a decision made for this turn and the profile is a
    /// standing one.
    pub fn request_body_with(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        patch: &crate::hooks::RequestPatch,
    ) -> Value {
        let mut body = json!({"model": self.model, "messages": messages});
        if self.profile.supports_tools && !tools.is_empty() {
            body["tools"] = json!(tools);
            if self.profile.tool_choice {
                body["tool_choice"] = json!("auto");
            }
        }
        if let Some(t) = self.temperature {
            body["temperature"] = json!(t);
        }
        if let (Some(max), Some(field)) = (self.max_tokens, &self.profile.max_tokens_field) {
            body[field] = json!(max);
        }
        // Last, so a profile's explicit fields win over the defaults above.
        merge_json(&mut body, self.profile.body.clone());
        // After the profile: a per-turn patch is the more specific decision.
        if let Some(t) = patch.temperature {
            body["temperature"] = json!(t);
        }
        if let (Some(max), Some(field)) = (patch.max_tokens, &self.profile.max_tokens_field) {
            body[field] = json!(max);
        }
        if let Some(choice) = &patch.tool_choice {
            // A choice needs tools to choose from; sending one without them is a 400 from most
            // servers, so say what happened instead of shipping an invalid request.
            if body.get("tools").is_none() {
                body["tools"] = json!([]);
            }
            body["tool_choice"] = choice.to_json();
        }
        for (key, value) in &patch.extra_params {
            body[key.as_str()] = value.clone();
        }
        body
    }
}

/// Merge `over` into `base`: objects merge key by key, anything else replaces.
fn merge_json(base: &mut Value, over: Value) {
    match (base, over) {
        (Value::Object(base), Value::Object(over)) => {
            for (key, value) in over {
                match base.get_mut(&key) {
                    Some(slot) => merge_json(slot, value),
                    None => {
                        base.insert(key, value);
                    }
                }
            }
        }
        (slot, over) => *slot = over,
    }
}

/// Extract the first choice's message from a chat-completions response body.
pub fn parse_response(body: &Value) -> Result<Message> {
    let msg = body
        .pointer("/choices/0/message")
        .ok_or_else(|| Error::Provider(format!("response has no choices: {}", clip(body))))?;
    let mut m: Message = serde_json::from_value(msg.clone())
        .map_err(|e| Error::Provider(format!("malformed message: {e}")))?;
    m.role = Role::Assistant;
    for (i, call) in m.tool_calls.iter_mut().enumerate() {
        if call.id.is_empty() {
            call.id = format!("call_{i}");
        }
    }
    Ok(m)
}

fn clip(v: &Value) -> String {
    let s = v.to_string();
    match s.char_indices().nth(300) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s,
    }
}

impl OpenAiProvider {
    /// POST the request. HTTP 429 and 5xx are retried up to `max_retries` times with
    /// exponential backoff (a `Retry-After` in seconds replaces the computed wait, capped
    /// at 30 s; a longer one ends the retries). Any other non-2xx status and any network
    /// error fails immediately. The error says how many attempts were made. Only the
    /// request is retried: a stream that breaks after it started is not resumed.
    async fn send(&self, body: &Value) -> Result<reqwest::Response> {
        let mut retries = 0u32;
        loop {
            let mut req = self.client.post(&self.url).json(body);
            if let Some(k) = &self.api_key {
                req = req.bearer_auth(k);
            }
            let resp = req.send().await.map_err(|e| {
                let earlier = if retries > 0 {
                    format!(" (after {retries} retried HTTP failure(s))")
                } else {
                    String::new()
                };
                Error::Provider(format!("request to {} failed: {e}{earlier}", self.url))
            })?;
            let status = resp.status();
            if status.is_success() {
                return Ok(resp);
            }
            let wait = retry_after(resp.headers());
            let text = resp.text().await.unwrap_or_default();
            let snippet: String = text.chars().take(300).collect();
            let mut msg = format!("HTTP {status}: {snippet}");
            if is_retryable(status) && self.max_retries > 0 {
                if retries < self.max_retries && wait.map_or(true, |w| w <= MAX_RETRY_AFTER) {
                    retries += 1;
                    let delay =
                        wait.unwrap_or_else(|| backoff_delay(self.retry_base_delay, retries));
                    tokio::time::sleep(delay).await;
                    continue;
                }
                msg.push_str(&format!(" (gave up after {} attempt(s))", retries + 1));
            }
            return Err(Error::Provider(msg));
        }
    }

    /// Read a reply body and what the server said it cost.
    async fn read_json_reply_timed(
        resp: reqwest::Response,
        started_ms: u64,
    ) -> Result<(Message, TurnUsage)> {
        let text = resp
            .text()
            .await
            .map_err(|e| Error::Provider(format!("reading response failed: {e}")))?;
        let body: Value = serde_json::from_str(&text)
            .map_err(|e| Error::Provider(format!("response is not JSON: {e}")))?;
        let msg = parse_response(&body)?;
        Ok((msg, TurnUsage::from_body(&body, started_ms)))
    }

    /// Remember what the last call cost. A poisoned lock is not worth failing a turn over:
    /// the numbers are diagnostics, so we drop them rather than the conversation.
    fn record_usage(&self, usage: TurnUsage) {
        if let Ok(mut slot) = self.last_usage.lock() {
            *slot = Some(usage);
        }
    }
}

#[async_trait]
impl ChatProvider for OpenAiProvider {
    async fn chat(&self, messages: &[Message], tools: &[ToolSpec]) -> Result<Message> {
        let started = std::time::Instant::now();
        let resp = self.send(&self.request_body(messages, tools)).await?;
        let (msg, usage) =
            Self::read_json_reply_timed(resp, started.elapsed().as_millis() as u64).await?;
        self.record_usage(usage);
        Ok(msg)
    }

    fn take_usage(&self) -> Option<TurnUsage> {
        self.last_usage.lock().ok().and_then(|mut slot| slot.take())
    }

    async fn chat_stream_patched(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        on_delta: DeltaFn<'_>,
        patch: &crate::hooks::RequestPatch,
    ) -> Result<Message> {
        if !self.stream {
            let started = std::time::Instant::now();
            let resp = self
                .send(&self.request_body_with(messages, tools, patch))
                .await?;
            let (msg, usage) =
                Self::read_json_reply_timed(resp, started.elapsed().as_millis() as u64).await?;
            self.record_usage(usage);
            return Ok(msg);
        }
        self.stream_with(messages, tools, on_delta, patch).await
    }

    async fn chat_stream(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        on_delta: DeltaFn<'_>,
    ) -> Result<Message> {
        if !self.stream {
            return self.chat(messages, tools).await;
        }
        self.stream_with(
            messages,
            tools,
            on_delta,
            &crate::hooks::RequestPatch::default(),
        )
        .await
    }
}

impl OpenAiProvider {
    /// The streaming turn with a patch applied, shared by both trait methods.
    async fn stream_with(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        on_delta: DeltaFn<'_>,
        patch: &crate::hooks::RequestPatch,
    ) -> Result<Message> {
        let mut body = self.request_body_with(messages, tools, patch);
        body["stream"] = json!(true);
        if self.profile.stream_usage {
            body["stream_options"] = json!({"include_usage": true});
        }
        let mut resp = self.send(&body).await?;
        let is_sse = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.to_ascii_lowercase().contains("text/event-stream"));
        let started = std::time::Instant::now();
        if !is_sse {
            // The server ignored `stream: true` and sent an ordinary reply.
            let (msg, usage) =
                Self::read_json_reply_timed(resp, started.elapsed().as_millis() as u64).await?;
            self.record_usage(usage);
            return Ok(msg);
        }
        let mut parser = SseParser::default();
        let mut acc = StreamAccumulator::default();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| Error::Provider(format!("reading stream failed: {e}")))?
        {
            for event in parser.push(&chunk) {
                acc.push_event(&event, on_delta)?;
            }
        }
        for event in parser.finish() {
            acc.push_event(&event, on_delta)?;
        }
        let usage_body = acc.usage_body();
        let msg = acc.finish()?;
        let usage = TurnUsage::from_body(&usage_body, started.elapsed().as_millis() as u64);
        // Only remember it when the server actually said something: the status line shows
        // `--` rather than a zero it would read as "this turn was free".
        if !usage.is_empty() {
            self.record_usage(usage);
        } else {
            self.record_usage(TurnUsage {
                latency_ms: usage.latency_ms,
                ..Default::default()
            });
        }
        Ok(msg)
    }
}

/// Which models an OpenAI-compatible server says it serves: `GET {base_url}/models`.
///
/// Written for `eclipse setup`, so it fails small and fast: the wizard wants "what can I
/// pick from?" and treats any failure as "ask the user to type a name". A server that
/// answers with something other than the OpenAI shape yields an empty list rather than an
/// error, because the endpoint exists but the answer is not usable either way.
pub async fn list_models(
    base_url: &str,
    api_key: Option<&str>,
    timeout: std::time::Duration,
) -> Result<Vec<String>> {
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let client = reqwest::Client::builder()
        .timeout(timeout)
        .build()
        .map_err(|e| Error::Provider(e.to_string()))?;
    let mut req = client.get(&url);
    if let Some(key) = api_key {
        req = req.bearer_auth(key);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| Error::Provider(format!("{url}: {e}")))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(Error::Provider(format!("{url}: HTTP {status}")));
    }
    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| Error::Provider(format!("{url}: {e}")))?;
    let mut out: Vec<String> = body
        .get("data")
        .and_then(serde_json::Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|r| r.get("id").and_then(serde_json::Value::as_str))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    out.dedup();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{ToolSpec, ToolSpecFunction};
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::Notify;

    fn cfg(base: &str) -> ProviderConfig {
        ProviderConfig {
            base_url: base.into(),
            model: "m".into(),
            api_key: Some("k".into()),
            retry_base_delay_ms: 20,
            ..ProviderConfig::default()
        }
    }

    /// A provider without patch support must refuse a non-empty patch: silently dropping it
    /// makes the model look irrational for a reason nothing records.
    #[tokio::test]
    async fn a_provider_that_cannot_patch_says_so_instead_of_dropping_it() {
        struct Plain;
        #[async_trait]
        impl ChatProvider for Plain {
            async fn chat(&self, _m: &[Message], _t: &[ToolSpec]) -> Result<Message> {
                Ok(Message::assistant("ok"))
            }
        }
        let patch = crate::hooks::RequestPatch {
            tool_choice: Some(crate::hooks::ToolChoice::Required),
            ..Default::default()
        };
        let err = Plain
            .chat_stream_patched(&[], &[], &|_| {}, &patch)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("cannot apply a request patch"), "{err}");
        assert!(
            err.contains("tool_choice"),
            "the error names what was set: {err}"
        );

        // An empty patch is no patch: the plain path still works.
        let ok = Plain
            .chat_stream_patched(&[], &[], &|_| {}, &crate::hooks::RequestPatch::default())
            .await
            .unwrap();
        assert_eq!(ok.content.as_deref(), Some("ok"));
    }

    #[test]
    fn requires_base_url_and_trims_slash() {
        assert!(OpenAiProvider::new(&ProviderConfig::default()).is_err());
        let p = OpenAiProvider::new(&cfg("http://h/v1/")).unwrap();
        assert_eq!(p.url, "http://h/v1/chat/completions");
    }

    #[test]
    fn request_body_shape() {
        let p = OpenAiProvider::new(&cfg("http://h/v1")).unwrap();
        let b = p.request_body(&[Message::user("hi")], &[]);
        assert_eq!(b["model"], "m");
        assert_eq!(b["messages"][0]["role"], "user");
        assert!(b.get("tools").is_none());
    }

    #[test]
    fn temperature_is_sent_without_float_noise() {
        let mut c = cfg("http://h/v1");
        c.temperature = Some(0.7);
        let p = OpenAiProvider::new(&c).unwrap();
        let b = p.request_body(&[Message::user("hi")], &[]);
        assert_eq!(b["temperature"].to_string(), "0.7");
    }

    #[test]
    fn parses_text_and_tool_call_replies() {
        let m =
            parse_response(&json!({"choices":[{"message":{"role":"assistant","content":"yo"}}]}))
                .unwrap();
        assert_eq!(m.content.as_deref(), Some("yo"));
        let m = parse_response(&json!({"choices":[{"message":{"role":"assistant","content":null,
            "tool_calls":[{"id":"","type":"function","function":{"name":"shell","arguments":"{}"}}]}}]}))
        .unwrap();
        assert_eq!(m.tool_calls[0].function.name, "shell");
        assert_eq!(m.tool_calls[0].id, "call_0");
        assert!(parse_response(&json!({"error":"x"})).is_err());
    }

    /// Reads one HTTP request (headers plus any content-length body) off `s`.
    async fn read_request(s: &mut tokio::net::TcpStream) -> String {
        let mut buf = Vec::new();
        loop {
            let mut chunk = [0u8; 4096];
            let n = s.read(&mut chunk).await.unwrap();
            buf.extend_from_slice(&chunk[..n]);
            let text = String::from_utf8_lossy(&buf).to_string();
            if let Some(idx) = text.find("\r\n\r\n") {
                let len = text[..idx]
                    .to_lowercase()
                    .lines()
                    .find_map(|l| {
                        l.strip_prefix("content-length: ")
                            .map(|v| v.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                if buf.len() >= idx + 4 + len {
                    break;
                }
            }
            if n == 0 {
                break;
            }
        }
        String::from_utf8_lossy(&buf).to_string()
    }

    /// One-shot HTTP server: returns the raw request it received.
    async fn serve_once(status: &str, body: &str) -> (String, tokio::task::JoinHandle<String>) {
        serve_once_typed(status, "application/json", body).await
    }

    async fn serve_once_typed(
        status: &str,
        content_type: &str,
        body: &str,
    ) -> (String, tokio::task::JoinHandle<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let response = format!(
            "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        let h = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let req = read_request(&mut s).await;
            s.write_all(response.as_bytes()).await.unwrap();
            req
        });
        (base, h)
    }

    /// Streaming server: sends `first`, holds `rest` back until `gate` is notified, then
    /// closes the connection (body delimited by close, like many SSE servers).
    async fn serve_sse(
        first: &'static str,
        gate: Arc<Notify>,
        rest: &'static str,
    ) -> (String, tokio::task::JoinHandle<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let h = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let req = read_request(&mut s).await;
            s.write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
            )
            .await
            .unwrap();
            s.write_all(first.as_bytes()).await.unwrap();
            s.flush().await.unwrap();
            gate.notified().await;
            s.write_all(rest.as_bytes()).await.unwrap();
            req
        });
        (base, h)
    }

    #[tokio::test]
    async fn chat_posts_to_configured_endpoint_with_bearer_key() {
        let (base, h) = serve_once(
            "200 OK",
            r#"{"choices":[{"message":{"role":"assistant","content":"pong"}}]}"#,
        )
        .await;
        let p = OpenAiProvider::new(&cfg(&base)).unwrap();
        let reply = p.chat(&[Message::user("ping")], &[]).await.unwrap();
        assert_eq!(reply.content.as_deref(), Some("pong"));
        let req = h.await.unwrap().to_lowercase();
        assert!(req.starts_with("post /v1/chat/completions"), "{req}");
        assert!(req.contains("authorization: bearer k"));
        assert!(req.contains("\"ping\""));
    }

    #[tokio::test]
    async fn chat_surfaces_http_errors() {
        let (base, _h) = serve_once("401 Unauthorized", r#"{"error":"bad key"}"#).await;
        let p = OpenAiProvider::new(&cfg(&base)).unwrap();
        let err = p
            .chat(&[Message::user("x")], &[])
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("401") && err.contains("bad key"), "{err}");
    }

    #[tokio::test]
    async fn stream_delivers_deltas_before_the_reply_is_complete() {
        let gate = Arc::new(Notify::new());
        let (base, h) = serve_sse(
            "data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n\
             data: {\"choices\":[{\"delta\":{\"content\":\"lo\"}}]}\n\nda",
            gate.clone(),
            "ta: {\"choices\":[{\"delta\":{\"content\":\"!\"},\"finish_reason\":\"stop\"}]}\n\n\
             data: [DONE]\n\n",
        )
        .await;
        let p = OpenAiProvider::new(&cfg(&base)).unwrap();
        let seen = Mutex::new(Vec::<String>::new());
        // Releases the rest of the body only once two deltas have been observed, so a
        // provider that buffered the whole response would hang until the timeout.
        let sink = |t: &str| {
            let mut seen = seen.lock().unwrap();
            seen.push(t.to_string());
            if seen.len() == 2 {
                gate.notify_one();
            }
        };
        let reply = tokio::time::timeout(
            Duration::from_secs(5),
            p.chat_stream(&[Message::user("hi")], &[], &sink),
        )
        .await
        .expect("stream was not delivered incrementally")
        .unwrap();
        assert_eq!(*seen.lock().unwrap(), ["Hel", "lo", "!"]);
        assert_eq!(reply.content.as_deref(), Some("Hello!"));
        let req = h.await.unwrap();
        assert!(req.contains("\"stream\":true"), "{req}");
    }

    #[tokio::test]
    async fn stream_assembles_tool_calls() {
        let gate = Arc::new(Notify::new());
        gate.notify_one();
        let (base, _h) = serve_sse(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"shell\",\"arguments\":\"{\\\"command\\\"\"}}]}}]}\n\n",
            gate,
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\":\\\"ls\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
        )
        .await;
        let p = OpenAiProvider::new(&cfg(&base)).unwrap();
        let reply = p
            .chat_stream(&[Message::user("x")], &[], &|_| {})
            .await
            .unwrap();
        assert_eq!(reply.tool_calls[0].id, "c1");
        assert_eq!(
            reply.tool_calls[0].function.arguments,
            r#"{"command":"ls"}"#
        );
    }

    #[tokio::test]
    async fn stream_cut_short_is_an_error_not_a_reply() {
        let gate = Arc::new(Notify::new());
        gate.notify_one();
        let (base, _h) = serve_sse(
            "data: {\"choices\":[{\"delta\":{\"content\":\"half\"}}]}\n\n",
            gate,
            "",
        )
        .await;
        let p = OpenAiProvider::new(&cfg(&base)).unwrap();
        let err = p
            .chat_stream(&[Message::user("x")], &[], &|_| {})
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("before the model finished"), "{err}");
    }

    #[tokio::test]
    async fn stream_falls_back_to_plain_json_replies() {
        let (base, h) = serve_once(
            "200 OK",
            r#"{"choices":[{"message":{"role":"assistant","content":"whole"}}]}"#,
        )
        .await;
        let p = OpenAiProvider::new(&cfg(&base)).unwrap();
        let deltas = Mutex::new(0);
        let reply = p
            .chat_stream(&[Message::user("x")], &[], &|_| {
                *deltas.lock().unwrap() += 1
            })
            .await
            .unwrap();
        assert_eq!(reply.content.as_deref(), Some("whole"));
        assert_eq!(*deltas.lock().unwrap(), 0);
        assert!(h.await.unwrap().contains("\"stream\":true"));
    }

    #[tokio::test]
    async fn streaming_can_be_disabled_and_errors_still_surface() {
        let mut c = cfg("http://unused/v1");
        c.stream = false;
        let (base, h) = serve_once(
            "200 OK",
            r#"{"choices":[{"message":{"role":"assistant","content":"plain"}}]}"#,
        )
        .await;
        c.base_url = base;
        let p = OpenAiProvider::new(&c).unwrap();
        let reply = p
            .chat_stream(&[Message::user("x")], &[], &|_| {})
            .await
            .unwrap();
        assert_eq!(reply.content.as_deref(), Some("plain"));
        assert!(!h.await.unwrap().contains("\"stream\""));

        let (base, _h) = serve_once("500 Internal Server Error", "boom").await;
        let mut c = cfg(&base);
        c.max_retries = 0;
        let p = OpenAiProvider::new(&c).unwrap();
        let err = p
            .chat_stream(&[Message::user("x")], &[], &|_| {})
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("500") && err.contains("boom"), "{err}");
    }

    /// Serves one canned `(status, extra headers, body)` per connection, in order, and
    /// returns how many requests it saw.
    async fn serve_script(
        script: Vec<(&'static str, &'static str, &'static str)>,
    ) -> (String, tokio::task::JoinHandle<usize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let h = tokio::spawn(async move {
            let mut seen = 0;
            for (status, headers, body) in script {
                let accepted = tokio::time::timeout(Duration::from_millis(500), listener.accept());
                let Ok(Ok((mut s, _))) = accepted.await else {
                    break;
                };
                read_request(&mut s).await;
                seen += 1;
                let resp = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                s.write_all(resp.as_bytes()).await.unwrap();
            }
            seen
        });
        (base, h)
    }

    const OK_BODY: &str = r#"{"choices":[{"message":{"role":"assistant","content":"ok"}}]}"#;

    #[test]
    fn backoff_doubles_from_the_base() {
        let base = Duration::from_secs(2);
        let waits: Vec<_> = (1..=3).map(|n| backoff_delay(base, n).as_secs()).collect();
        assert_eq!(waits, [2, 4, 8]);
        assert!(is_retryable(reqwest::StatusCode::TOO_MANY_REQUESTS));
        assert!(is_retryable(reqwest::StatusCode::BAD_GATEWAY));
        for s in [400, 401, 403, 404, 422] {
            assert!(!is_retryable(reqwest::StatusCode::from_u16(s).unwrap()));
        }
        assert_eq!(ProviderConfig::default().max_retries, 3);
        assert_eq!(ProviderConfig::default().retry_base_delay_ms, 2000);
    }

    #[tokio::test]
    async fn retries_429_and_5xx_then_succeeds_with_backoff() {
        let (base, server) = serve_script(vec![
            ("429 Too Many Requests", "", "slow down"),
            ("503 Service Unavailable", "", "busy"),
            ("200 OK", "", OK_BODY),
        ])
        .await;
        let mut c = cfg(&base);
        c.retry_base_delay_ms = 60;
        let p = OpenAiProvider::new(&c).unwrap();
        let start = std::time::Instant::now();
        let reply = p.chat(&[Message::user("x")], &[]).await.unwrap();
        assert_eq!(reply.content.as_deref(), Some("ok"));
        assert_eq!(server.await.unwrap(), 3);
        assert!(
            start.elapsed() >= Duration::from_millis(60 + 120),
            "waited only {:?}",
            start.elapsed()
        );
    }

    #[tokio::test]
    async fn gives_up_after_max_retries_and_reports_it() {
        let (base, server) = serve_script(vec![
            ("500 Internal Server Error", "", "e1"),
            ("500 Internal Server Error", "", "e2"),
            ("500 Internal Server Error", "", "e3"),
            ("502 Bad Gateway", "", "last"),
            ("200 OK", "", OK_BODY),
        ])
        .await;
        let p = OpenAiProvider::new(&cfg(&base)).unwrap();
        let err = p
            .chat(&[Message::user("x")], &[])
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("502") && err.contains("last") && err.contains("gave up after 4 attempt"),
            "{err}"
        );
        assert_eq!(server.await.unwrap(), 4, "1 try + 3 retries, no more");
    }

    #[tokio::test]
    async fn other_4xx_are_not_retried() {
        for status in ["400 Bad Request", "401 Unauthorized", "404 Not Found"] {
            let (base, server) =
                serve_script(vec![(status, "", "no"), ("200 OK", "", OK_BODY)]).await;
            let p = OpenAiProvider::new(&cfg(&base)).unwrap();
            let err = p
                .chat(&[Message::user("x")], &[])
                .await
                .unwrap_err()
                .to_string();
            assert!(
                err.contains(&status[..3]) && !err.contains("gave up"),
                "{err}"
            );
            assert_eq!(server.await.unwrap(), 1, "{status}");
        }
    }

    #[tokio::test]
    async fn retries_can_be_disabled_and_retry_after_is_honoured() {
        let (base, server) = serve_script(vec![
            ("503 Service Unavailable", "", "down"),
            ("200 OK", "", OK_BODY),
        ])
        .await;
        let mut c = cfg(&base);
        c.max_retries = 0;
        let err = OpenAiProvider::new(&c)
            .unwrap()
            .chat(&[Message::user("x")], &[])
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("503") && !err.contains("gave up"), "{err}");
        assert_eq!(server.await.unwrap(), 1);

        // `Retry-After: 0` replaces the (here huge) computed backoff.
        let (base, server) = serve_script(vec![
            ("429 Too Many Requests", "retry-after: 0\r\n", "wait"),
            ("200 OK", "", OK_BODY),
        ])
        .await;
        let mut c = cfg(&base);
        c.retry_base_delay_ms = 600_000;
        let reply = tokio::time::timeout(
            Duration::from_secs(5),
            OpenAiProvider::new(&c)
                .unwrap()
                .chat(&[Message::user("x")], &[]),
        )
        .await
        .expect("Retry-After was ignored")
        .unwrap();
        assert_eq!(reply.content.as_deref(), Some("ok"));
        assert_eq!(server.await.unwrap(), 2);

        // A Retry-After beyond the cap is a final failure, not a long sleep.
        let (base, server) = serve_script(vec![(
            "429 Too Many Requests",
            "retry-after: 3600\r\n",
            "later",
        )])
        .await;
        let err = OpenAiProvider::new(&cfg(&base))
            .unwrap()
            .chat(&[Message::user("x")], &[])
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("429") && err.contains("gave up after 1 attempt"),
            "{err}"
        );
        assert_eq!(server.await.unwrap(), 1);
    }

    #[tokio::test]
    async fn streaming_requests_are_retried_before_the_stream_starts() {
        let (base, server) = serve_script(vec![
            ("503 Service Unavailable", "", "busy"),
            ("200 OK", "", OK_BODY),
        ])
        .await;
        let p = OpenAiProvider::new(&cfg(&base)).unwrap();
        let reply = p
            .chat_stream(&[Message::user("x")], &[], &|_| {})
            .await
            .unwrap();
        assert_eq!(reply.content.as_deref(), Some("ok"));
        assert_eq!(server.await.unwrap(), 2);
    }

    #[tokio::test]
    async fn network_errors_are_not_retried() {
        // Nothing listens here: one failed connection, reported as is.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        drop(listener);
        let mut c = cfg(&base);
        c.retry_base_delay_ms = 600_000;
        let err = tokio::time::timeout(
            Duration::from_secs(5),
            OpenAiProvider::new(&c)
                .unwrap()
                .chat(&[Message::user("x")], &[]),
        )
        .await
        .expect("network error was retried with backoff")
        .unwrap_err()
        .to_string();
        assert!(err.contains("failed"), "{err}");
    }

    #[test]
    fn the_default_profile_sends_tools_and_usage_the_openai_way() {
        let p = OpenAiProvider::new(&cfg("http://h/v1")).unwrap();
        assert_eq!(p.profile_name(), "openai");
        let tools = vec![ToolSpec {
            kind: "function",
            function: ToolSpecFunction {
                name: "t".into(),
                description: "d".into(),
                parameters: json!({"type": "object"}),
            },
        }];
        let body = p.request_body(&[Message::user("hi")], &tools);
        assert_eq!(body["tool_choice"], "auto");
        assert!(
            body.get("stream_options").is_none(),
            "only sent when streaming"
        );
        assert!(body.get("max_tokens").is_none(), "no cap unless configured");
    }

    #[test]
    fn the_llamacpp_profile_keeps_tools_but_drops_tool_choice() {
        let mut c = cfg("http://h/v1");
        c.profile = Some("llamacpp".into());
        let p = OpenAiProvider::new(&c).unwrap();
        let tools = vec![ToolSpec {
            kind: "function",
            function: ToolSpecFunction {
                name: "t".into(),
                description: "d".into(),
                parameters: json!({"type": "object"}),
            },
        }];
        let body = p.request_body(&[Message::user("hi")], &tools);
        assert!(body.get("tools").is_some());
        assert!(body.get("tool_choice").is_none());
    }

    #[test]
    fn a_plugin_profile_can_replace_a_builtin_and_add_body_fields() {
        let mut c = cfg("http://h/v1");
        c.profile = Some("llamacpp".into());
        let plugin = ProviderProfile {
            name: "llamacpp".into(),
            tool_choice: true,
            stream_usage: false,
            max_tokens_field: Some("max_completion_tokens".into()),
            supports_tools: true,
            body: json!({"chat_template_kwargs": {"enable_thinking": false}}),
        };
        let p = OpenAiProvider::with_profiles(&c, &[plugin]).unwrap();
        let tools = vec![ToolSpec {
            kind: "function",
            function: ToolSpecFunction {
                name: "t".into(),
                description: "d".into(),
                parameters: json!({"type": "object"}),
            },
        }];
        let body = p.request_body(&[Message::user("hi")], &tools);
        assert_eq!(body["tool_choice"], "auto", "the plugin profile won");
        assert_eq!(
            body["chat_template_kwargs"]["enable_thinking"],
            json!(false),
            "profile body fields reach the request"
        );
    }

    #[test]
    fn a_profile_can_disable_tools_entirely() {
        let mut c = cfg("http://h/v1");
        c.profile = Some("notools".into());
        let plugin = ProviderProfile {
            name: "notools".into(),
            tool_choice: true,
            stream_usage: true,
            max_tokens_field: None,
            supports_tools: false,
            body: json!({}),
        };
        let p = OpenAiProvider::with_profiles(&c, &[plugin]).unwrap();
        let tools = vec![ToolSpec {
            kind: "function",
            function: ToolSpecFunction {
                name: "t".into(),
                description: "d".into(),
                parameters: json!({"type": "object"}),
            },
        }];
        let body = p.request_body(&[Message::user("hi")], &tools);
        assert!(body.get("tools").is_none());
        assert!(body.get("tool_choice").is_none());
    }

    #[test]
    fn a_reply_cap_is_sent_under_the_profiles_field_name() {
        let mut c = cfg("http://h/v1");
        c.max_tokens = Some(64);
        let p = OpenAiProvider::new(&c).unwrap();
        let body = p.request_body(&[Message::user("hi")], &[]);
        assert_eq!(body["max_tokens"], 64);

        let mut plugin = ProviderProfile::builtin("openai").unwrap();
        plugin.max_tokens_field = Some("max_completion_tokens".into());
        let p = OpenAiProvider::with_profiles(&c, &[plugin]).unwrap();
        let body = p.request_body(&[Message::user("hi")], &[]);
        assert_eq!(body["max_completion_tokens"], 64);
        assert!(body.get("max_tokens").is_none());
    }

    #[test]
    fn an_unknown_profile_is_a_config_error_that_lists_the_options() {
        let mut c = cfg("http://h/v1");
        c.profile = Some("nope".into());
        let err = OpenAiProvider::new(&c).unwrap_err().to_string();
        assert!(err.contains("unknown provider profile"), "{err}");
        assert!(err.contains("llamacpp"), "{err}");
    }

    #[tokio::test]
    async fn listing_models_reads_the_openai_shape_and_fails_small() {
        // A server that answers `/models` like a real one, and 404s anything else.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let serving = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut s, _) = listener.accept().unwrap();
                let mut buf = [0u8; 2048];
                use std::io::{Read, Write};
                let n = s.read(&mut buf).unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let (code, body) = if req.contains("/wrong") {
                    ("404 Not Found", r#"{"error":"nope"}"#)
                } else if req.contains("/models") {
                    (
                        "200 OK",
                        r#"{"data":[{"id":"m-one"},{"id":"m-two"},{"id":"m-two"}]}"#,
                    )
                } else {
                    ("404 Not Found", r#"{"error":"nope"}"#)
                };
                let _ = write!(
                    s,
                    "HTTP/1.1 {code}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });

        let models = list_models(&base, None, std::time::Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(models, vec!["m-one", "m-two"], "ids, deduplicated");

        // A base URL that points somewhere else (or a dead server) is an Err, not a panic:
        // the wizard only needs to know it cannot offer a list.
        let err = list_models(
            &format!("{base}/wrong"),
            None,
            std::time::Duration::from_secs(2),
        )
        .await
        .expect_err("404 is not a model list");
        assert!(err.to_string().contains("404"), "{err}");
        serving.join().unwrap();
    }
}
