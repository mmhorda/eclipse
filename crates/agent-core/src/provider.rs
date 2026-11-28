//! OpenAI-compatible chat-completions client. The endpoint and key come only from config.

use crate::config::ProviderConfig;
use crate::error::{Error, Result};
use crate::message::{Message, Role};
use crate::stream::{DeltaFn, SseParser, StreamAccumulator};
use crate::tools::ToolSpec;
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
}

pub struct OpenAiProvider {
    client: reqwest::Client,
    url: String,
    api_key: Option<String>,
    model: String,
    temperature: Option<f64>,
    stream: bool,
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
        let base = cfg.base_url.trim().trim_end_matches('/');
        if base.is_empty() {
            return Err(Error::Config("provider.base_url is not set".into()));
        }
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(cfg.timeout_secs))
            .build()
            .map_err(|e| Error::Provider(e.to_string()))?;
        Ok(Self {
            client,
            url: format!("{base}/chat/completions"),
            api_key: cfg.api_key.clone().filter(|k| !k.is_empty()),
            model: cfg.model.clone(),
            temperature: cfg.temperature,
            stream: cfg.stream,
        })
    }

    pub fn request_body(&self, messages: &[Message], tools: &[ToolSpec]) -> Value {
        let mut body = json!({"model": self.model, "messages": messages});
        if !tools.is_empty() {
            body["tools"] = json!(tools);
            body["tool_choice"] = json!("auto");
        }
        if let Some(t) = self.temperature {
            body["temperature"] = json!(t);
        }
        body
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
    /// POST the request; non-2xx statuses become errors carrying a snippet of the body.
    async fn send(&self, body: &Value) -> Result<reqwest::Response> {
        let mut req = self.client.post(&self.url).json(body);
        if let Some(k) = &self.api_key {
            req = req.bearer_auth(k);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| Error::Provider(format!("request to {} failed: {e}", self.url)))?;
        let status = resp.status();
        if status.is_success() {
            return Ok(resp);
        }
        let text = resp.text().await.unwrap_or_default();
        let snippet: String = text.chars().take(300).collect();
        Err(Error::Provider(format!("HTTP {status}: {snippet}")))
    }

    async fn read_json_reply(resp: reqwest::Response) -> Result<Message> {
        let text = resp
            .text()
            .await
            .map_err(|e| Error::Provider(format!("reading response failed: {e}")))?;
        let body: Value = serde_json::from_str(&text)
            .map_err(|e| Error::Provider(format!("response is not JSON: {e}")))?;
        parse_response(&body)
    }
}

#[async_trait]
impl ChatProvider for OpenAiProvider {
    async fn chat(&self, messages: &[Message], tools: &[ToolSpec]) -> Result<Message> {
        let resp = self.send(&self.request_body(messages, tools)).await?;
        Self::read_json_reply(resp).await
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
        let mut body = self.request_body(messages, tools);
        body["stream"] = json!(true);
        let mut resp = self.send(&body).await?;
        let is_sse = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.to_ascii_lowercase().contains("text/event-stream"));
        if !is_sse {
            // The server ignored `stream: true` and sent an ordinary reply.
            return Self::read_json_reply(resp).await;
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
        acc.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::Notify;

    fn cfg(base: &str) -> ProviderConfig {
        ProviderConfig {
            base_url: base.into(),
            model: "m".into(),
            api_key: Some("k".into()),
            ..ProviderConfig::default()
        }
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
        let p = OpenAiProvider::new(&cfg(&base)).unwrap();
        let err = p
            .chat_stream(&[Message::user("x")], &[], &|_| {})
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("500") && err.contains("boom"), "{err}");
    }
}
