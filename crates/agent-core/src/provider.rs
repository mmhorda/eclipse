//! OpenAI-compatible chat-completions client. The endpoint and key come only from config.

use crate::config::ProviderConfig;
use crate::error::{Error, Result};
use crate::message::{Message, Role};
use crate::tools::ToolSpec;
use async_trait::async_trait;
use serde_json::{json, Value};
use std::fmt;
use std::time::Duration;

#[async_trait]
pub trait ChatProvider: Send + Sync {
    /// Send the conversation and return the assistant's reply (text and/or tool calls).
    async fn chat(&self, messages: &[Message], tools: &[ToolSpec]) -> Result<Message>;
}

pub struct OpenAiProvider {
    client: reqwest::Client,
    url: String,
    api_key: Option<String>,
    model: String,
    temperature: Option<f64>,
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

#[async_trait]
impl ChatProvider for OpenAiProvider {
    async fn chat(&self, messages: &[Message], tools: &[ToolSpec]) -> Result<Message> {
        let mut req = self
            .client
            .post(&self.url)
            .json(&self.request_body(messages, tools));
        if let Some(k) = &self.api_key {
            req = req.bearer_auth(k);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| Error::Provider(format!("request to {} failed: {e}", self.url)))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| Error::Provider(format!("reading response failed: {e}")))?;
        if !status.is_success() {
            let snippet: String = text.chars().take(300).collect();
            return Err(Error::Provider(format!("HTTP {status}: {snippet}")));
        }
        let body: Value = serde_json::from_str(&text)
            .map_err(|e| Error::Provider(format!("response is not JSON: {e}")))?;
        parse_response(&body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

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

    /// One-shot HTTP server: returns the raw request it received.
    async fn serve_once(status: &str, body: &str) -> (String, tokio::task::JoinHandle<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let response = format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        let h = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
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
            s.write_all(response.as_bytes()).await.unwrap();
            String::from_utf8_lossy(&buf).to_string()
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
}
