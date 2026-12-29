//! `web_search`: one `GET` to a SearXNG the user already runs (`#644`).
//!
//! `fetch` needs a URL you already have, so before this the only way to find one was to guess it
//! or ask the model to remember it. SearXNG answers JSON at one path and needs no key, so the whole
//! tool is a request shape, a rows formatter and a settings table — the same size as `fetch`, which
//! is the precedent this follows: a hand-rolled `GET` in `http`, a policy in `[tools]`, a timeout,
//! an output cap and the redaction hook on the way out.
//!
//! Three choices worth stating:
//!
//! * **The tool is named `web_search`**, as Hermes names it, so a skill written for Hermes is a
//!   procedure that works here without edits.
//! * **The instance is named in the description.** A model that does not know where it is
//!   searching writes queries for the wrong corpus — a news instance answers nothing about a
//!   library, and an instance with no engines configured answers nothing at all.
//! * **An unreachable instance is an error that names `[search] url` and the URL**, never a silent
//!   empty list. An empty list is a fact about the query; a timeout is a fact about the instance,
//!   and the two must not look the same.

use crate::config::SearchConfig;
use crate::tools::{Tool, ToolError};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Duration;

/// The most results a model may ask for in one call. The instance's own page is bigger; a model
/// reading a hundred snippets has spent more context than the answer is worth, and `fetch` is one
/// call away for the result that matters.
pub const MAX_RESULTS: usize = 20;

/// One answer from SearXNG. Only the fields a row needs; the instance sends plenty more.
#[derive(Debug, Deserialize)]
struct Answer {
    #[serde(default)]
    results: Vec<Hit>,
    /// The engines this instance could not get an answer from. SearXNG answers 200 with an empty
    /// `results` and this list when its upstreams time out, are rate-limited or want a captcha —
    /// which is not the same thing as "nothing matches", and the two used to look identical (#866).
    #[serde(default)]
    unresponsive_engines: Vec<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct Hit {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    url: Option<String>,
    /// SearXNG calls the snippet `content`.
    #[serde(default)]
    content: Option<String>,
    #[serde(default, rename = "publishedDate")]
    published: Option<String>,
}

/// The `web_search` tool, holding the instance it was configured with.
pub struct WebSearch {
    base: String,
    results: usize,
    categories: Vec<String>,
    safesearch: u8,
    time_range: String,
    timeout: Duration,
    description: String,
}

impl WebSearch {
    /// Build the tool from `[search]`, or say why the section cannot be used.
    ///
    /// `Err` is a problem for `doctor` and the dashboard's problems pane, not a refusal to start:
    /// an install with a typo in a URL still runs, it just has no search, and the sentence says
    /// which key to fix.
    pub fn new(cfg: &SearchConfig) -> Result<Self, String> {
        let base = cfg.url.trim().trim_end_matches('/');
        if base.is_empty() {
            return Err("`[search] url` is empty, so `web_search` is not registered".into());
        }
        endpoint(base, "eclipse", &[], 0, "")?;
        // #779: a bad `[search] time_range` used to be caught on every call, so the model's own
        // query failed with a complaint about a key it never passed. It is a config mistake, and a
        // config mistake is said once — here, where `doctor` and the problems pane read it.
        let time_range = cfg.time_range.trim().to_string();
        if !matches!(time_range.as_str(), "" | "day" | "week" | "month" | "year") {
            return Err(format!(
                "`[search] time_range` = {time_range:?} is not `day`, `week`, `month` or `year`, \
                 so `web_search` is not registered"
            ));
        }
        let results = cfg.results.clamp(1, MAX_RESULTS);
        // `#2177`: this description is sent with every request, so the address in it is the
        // redacted one — `[search] url` can carry a basic-auth userinfo or a token in its query,
        // and the tool description is the one place a credential would be repeated unattended.
        let printed = crate::http::shown(base);
        let description = format!(
            "Search the web through SearXNG at {printed}. Returns up to {results} result(s) by default \
             as rows of title, URL and snippet; read one with `fetch`. The instance is {printed} — \
             write queries for what it indexes, and say so if it returns nothing."
        );
        Ok(Self {
            base: base.to_string(),
            results,
            categories: cfg.categories.clone(),
            safesearch: cfg.safesearch.min(2),
            time_range,
            timeout: Duration::from_secs(cfg.timeout_secs.max(1)),
            description,
        })
    }

    /// The URL one search asks, with the configured defaults already in it.
    fn url(
        &self,
        query: &str,
        categories: &[String],
        time_range: &str,
    ) -> Result<reqwest::Url, ToolError> {
        endpoint(&self.base, query, categories, self.safesearch, time_range)
            .map_err(ToolError::Failed)
    }

    async fn ask(&self, url: &reqwest::Url) -> Result<Vec<Hit>, ToolError> {
        fetch_hits(url, self.timeout, &crate::http::shown(&self.base)).await
    }
}

/// `<base>/search`, with the parameters one query needs. Shared with [`probe`] so setup and the
/// tool cannot ask two different questions.
fn endpoint(
    base: &str,
    query: &str,
    categories: &[String],
    safesearch: u8,
    time_range: &str,
) -> Result<reqwest::Url, String> {
    let mut url = reqwest::Url::parse(base).map_err(|e| {
        format!(
            "`[search] url` = {} is not a URL: {e}",
            crate::http::shown(base)
        )
    })?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!(
            "`[search] url` = {} must be http:// or https://",
            crate::http::shown(base)
        ));
    }
    let path = format!("{}/search", url.path().trim_end_matches('/'));
    url.set_path(&path);
    // `#2775`: a query on `[search] url` is part of the address — a token a gated SearXNG instance
    // wants on every request — and this cleared it outright, so the configured credential was
    // dropped from every search and every `probe` (`#2178` fixed the same bug on `[browser] url`).
    // The pairs the query needs are appended *after* the configured ones, and the two names the
    // query owns are replaced rather than duplicated.
    let configured: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, _)| {
            !matches!(
                k.as_ref(),
                "q" | "format" | "pageno" | "safesearch" | "categories" | "time_range"
            )
        })
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    url.set_query(None);
    url.set_fragment(None);
    {
        let mut query_pairs = url.query_pairs_mut();
        for (key, value) in &configured {
            query_pairs.append_pair(key, value);
        }
        query_pairs
            .append_pair("q", query)
            .append_pair("format", "json")
            .append_pair("pageno", "1")
            .append_pair("safesearch", &safesearch.to_string());
        if !categories.is_empty() {
            query_pairs.append_pair("categories", &categories.join(","));
        }
        if !time_range.is_empty() {
            query_pairs.append_pair("time_range", time_range);
        }
    }
    Ok(url)
}

/// One `GET`, the instance's JSON, and the hits inside it. Errors carry `[search] url` and the
/// address it names, because a sentence a person can act on starts with where to look.
///
/// `#2177`: `printed` is that address as a sentence may show it — the callers pass `crate::http::shown(base)`,
/// never the raw `[search] url`, whose userinfo or query token must not reach the model in an error
/// it will read and quote back.
async fn fetch_hits(
    url: &reqwest::Url,
    timeout: Duration,
    printed: &str,
) -> Result<Vec<Hit>, ToolError> {
    const READ_CAP: usize = 1024 * 1024;
    let mut resp = crate::http::get(
        url,
        timeout,
        crate::http::Reach::Anywhere,
        &[("accept", "application/json")],
    )
    .await
    .map_err(|e| {
        // #779: a refused connection, an unknown host or a bad certificate used to be reported as
        // "did not answer within N s" — the one message that sends a person to the timeout setting
        // instead of to the URL. `HttpError` keeps what `reqwest` knew.
        //
        // `#2177`: what it keeps ends in `for url (…)` with the address the client was handed, and
        // that address is the configured one — so the detail is scrubbed, not printed as it came.
        let why = crate::http::quiet(&e.to_string());
        ToolError::Failed(if e.timed_out() {
            format!(
                "`[search] url` = {printed} did not answer within {} s: {why}",
                timeout.as_secs()
            )
        } else {
            format!("`[search] url` = {printed} could not be reached: {why}")
        })
    })?;
    let status = resp.status();
    if !status.is_success() {
        return Err(ToolError::Failed(
            if status == reqwest::StatusCode::FORBIDDEN {
                format!(
                "`[search] url` = {printed} answered 403 to `format=json`: enable it on the instance \
                 (`search.formats` in its settings.yml must include `json`)"
            )
            } else {
                format!("`[search] url` = {printed} answered {status}")
            },
        ));
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| {
        ToolError::Failed(format!(
            "`[search] url` = {printed} cut the answer: {}",
            crate::http::quiet(&e.to_string())
        ))
    })? {
        // `#2776`: check before extending. Extending first copied an oversized chunk onto the heap
        // and only then refused it — the same ceiling, paid for on every over-cap answer.
        if chunk.len() > READ_CAP.saturating_sub(body.len()) {
            return Err(ToolError::Failed(format!(
                "`[search] url` = {printed} sent more than {READ_CAP} bytes for one search"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    let answer: Answer = serde_json::from_slice(&body).map_err(|e| {
        ToolError::Failed(format!(
            "`[search] url` = {printed} answered, but not the JSON `format=json` returns: {e}"
        ))
    })?;
    // An empty list with engines named as unresponsive is not "nothing matched": the instance
    // answered, its upstreams did not, and the model must not conclude the query has no answer
    // (#866). A partial answer keeps its results and says nothing.
    if answer.results.is_empty() && !answer.unresponsive_engines.is_empty() {
        return Err(ToolError::Failed(format!(
            "`[search] url` = {printed} answered, but its engines did not: {}. This is not \
             \"nothing matched\" — the query was never fully asked. Retry, or tell the instance's \
             operator",
            engines(&answer.unresponsive_engines)
        )));
    }
    Ok(answer.results)
}

/// The unresponsive engines as `name (reason)`. Current releases send `[name, reason]` pairs, older
/// ones a bare list of names, so both shapes are read rather than assumed.
fn engines(engines: &[serde_json::Value]) -> String {
    engines
        .iter()
        .map(|engine| match engine {
            serde_json::Value::Array(parts) => {
                let name = parts
                    .first()
                    .and_then(|v| v.as_str())
                    .unwrap_or("(unnamed)");
                match parts.get(1).and_then(|v| v.as_str()) {
                    Some(why) => format!("{name} ({why})"),
                    None => name.to_string(),
                }
            }
            serde_json::Value::String(name) => name.clone(),
            other => other.to_string(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Register `web_search` when `[search] url` names an instance, and say why when it does not.
///
/// The gating rule lives here rather than in `runtime` so it can be tested without a whole agent:
/// an empty URL is a build with no search (`#644`), not a tool whose every call fails, and a URL
/// that does not parse costs this run the tool and tells `doctor` why.
pub fn register(
    registry: &mut crate::tools::ToolRegistry,
    cfg: &crate::config::Config,
    problems: &mut Vec<String>,
) {
    if cfg.search.url.trim().is_empty() {
        return;
    }
    match WebSearch::new(&cfg.search) {
        Ok(tool) => registry.register(std::sync::Arc::new(tool), cfg.tools.search),
        Err(why) => problems.push(why),
    }
}

/// `GET <base>/search?q=eclipse&format=json` and answer how many results came back.
///
/// `setup` offers the section only when this answers, and `doctor` re-probes so an instance that
/// moved is found at start-up rather than mid-task.
pub async fn probe(base: &str, timeout: Duration) -> Result<usize, String> {
    let base = base.trim().trim_end_matches('/');
    if base.is_empty() {
        return Err("`[search] url` is empty".into());
    }
    let url = endpoint(base, "eclipse", &[], 0, "")?;
    match fetch_hits(&url, timeout, &crate::http::shown(base)).await {
        Ok(hits) => Ok(hits.len()),
        Err(ToolError::Failed(why)) => Err(why),
        Err(other) => Err(other.to_string()),
    }
}

#[async_trait]
impl Tool for WebSearch {
    fn name(&self) -> &str {
        "web_search"
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{
            "query":{"type":"string","description":"What to search for. Keywords, not a sentence."},
            "count":{"type":"integer","description":format!("How many results; default {}, at most {MAX_RESULTS}", self.results)},
            "categories":{"type":["array","string"],"items":{"type":"string"},"description":"SearXNG categories, e.g. [\"general\"] or [\"news\"]; default is the instance's own"},
            "time_range":{"type":"string","enum":["day","week","month","year"],"description":"Only results from this window"}
        },"required":["query"]})
    }

    fn describe_call(&self, args: &Value) -> String {
        let query = args["query"].as_str().unwrap_or("?");
        let first = query.lines().next().unwrap_or(query);
        format!("web_search {first}")
    }

    async fn call(&self, args: Value) -> Result<String, ToolError> {
        let query = args
            .get("query")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .ok_or_else(|| {
                ToolError::InvalidArgs("`query` is required and cannot be empty".into())
            })?;
        let count = match args.get("count").and_then(Value::as_u64) {
            Some(n) => (n as usize).clamp(1, MAX_RESULTS),
            None => self.results,
        };
        let categories = match categories_arg(&args)? {
            Some(list) => list,
            None => self.categories.clone(),
        };
        let time_range = match args.get("time_range").and_then(Value::as_str) {
            Some(word) => word.trim().to_string(),
            None => self.time_range.clone(),
        };
        if !matches!(time_range.as_str(), "" | "day" | "week" | "month" | "year") {
            return Err(ToolError::InvalidArgs(format!(
                "`time_range` must be `day`, `week`, `month` or `year` (or left out), not {time_range:?}"
            )));
        }
        let url = self.url(query, &categories, &time_range)?;
        let hits = self.ask(&url).await?;
        let hits: Vec<&Hit> = hits
            .iter()
            .filter(|h| h.url.as_deref().is_some_and(|u| !u.trim().is_empty()))
            .take(count)
            .collect();
        if hits.is_empty() {
            // An empty list is a fact about the query, so it quotes the query it sent. The instance
            // answered — that is what makes this different from the timeout above.
            return Ok(format!(
                "no results for {query:?} from {}",
                crate::http::shown(&self.base)
            ));
        }
        let mut out = String::new();
        for (i, hit) in hits.iter().enumerate() {
            if i > 0 {
                out.push('\n');
            }
            out.push_str(&format!(
                "{}. {}\n   {}\n",
                i + 1,
                one_line(hit.title.as_deref().unwrap_or("(untitled)")),
                hit.url.as_deref().unwrap_or_default().trim()
            ));
            let snippet = one_line(hit.content.as_deref().unwrap_or(""));
            if !snippet.is_empty() {
                out.push_str(&format!("   {snippet}\n"));
            }
            if let Some(published) = hit
                .published
                .as_deref()
                .map(str::trim)
                .filter(|p| !p.is_empty())
            {
                out.push_str(&format!("   published {published}\n"));
            }
        }
        Ok(out.trim_end().to_string())
    }
}
/// `categories` may arrive as an array (what the schema asks for) or as one word, because a model
/// that has seen `categories=news` elsewhere writes a string. Neither is refused for its shape.
fn categories_arg(args: &Value) -> Result<Option<Vec<String>>, ToolError> {
    match args.get("categories") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::trim)
                    .map(str::to_string)
                    .ok_or_else(|| {
                        ToolError::InvalidArgs("`categories` must be an array of strings".into())
                    })
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        Some(Value::String(word)) if word.trim().is_empty() => Ok(None),
        Some(Value::String(word)) => Ok(Some(vec![word.trim().to_string()])),
        Some(_) => Err(ToolError::InvalidArgs(
            "`categories` must be an array of strings, e.g. [\"general\"]".into(),
        )),
    }
}

/// Whitespace collapsed: a snippet is a sentence, and the instance's newlines inside it would make
/// one row look like three.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{DenyAll, ToolOutcome, ToolRegistry};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const ANSWER: &str = r#"{"query":"eclipse rust","results":[
        {"title":"Eclipse Rust","url":"https://example.invalid/one","content":"The first\nsnippet.","publishedDate":"2026-11-30T00:00:00+00:00"},
        {"title":"Second","url":"https://example.invalid/two","content":"Another.","publishedDate":null},
        {"title":"No URL","content":"noise"}
    ]}"#;

    /// The mock that reports the request line, which is what the request-shape tests read.
    async fn mock(
        status: &'static str,
        body: &'static str,
    ) -> (String, tokio::sync::oneshot::Receiver<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = s.read(&mut buf).await.unwrap_or(0);
            let request = String::from_utf8_lossy(&buf[..n]).into_owned();
            let resp = format!(
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            s.write_all(resp.as_bytes()).await.unwrap();
            let _ = tx.send(request);
        });
        (base, rx)
    }

    fn tool(base: &str) -> WebSearch {
        WebSearch::new(&SearchConfig {
            url: base.to_string(),
            results: 2,
            categories: vec!["general".into()],
            safesearch: 1,
            time_range: "month".into(),
            timeout_secs: 5,
        })
        .unwrap()
    }

    async fn dispatch(tool: WebSearch, args: Value) -> ToolOutcome {
        let mut r = ToolRegistry::new(64 * 1024);
        r.register(Arc::new(tool), crate::config::Policy::Allow);
        r.dispatch("web_search", &args.to_string(), &DenyAll).await
    }

    #[tokio::test]
    async fn the_request_asks_searxng_for_json_with_the_configured_parameters() {
        let (base, request) = mock("200 OK", ANSWER).await;
        let out = dispatch(tool(&base), json!({"query": "eclipse rust"})).await;
        let request = request.await.unwrap();
        assert!(!out.is_error, "{}", out.output);
        let line = request.lines().next().unwrap_or_default();
        assert!(line.starts_with("GET /search?"), "{request}");
        for want in [
            "q=eclipse+rust",
            "format=json",
            "pageno=1",
            "categories=general",
            "safesearch=1",
            "time_range=month",
        ] {
            assert!(line.contains(want), "missing {want}: {line}");
        }
    }

    /// `#2775`: `endpoint` cleared the query on `[search] url`, so a token a gated instance wants on
    /// every request — `https://host?token=…` — was dropped from every search and every `probe`.
    /// `#2178` had fixed exactly this shape on `[browser] url`.
    #[tokio::test]
    async fn a_token_in_the_search_url_query_survives_into_the_request() {
        let (base, request) = mock("200 OK", ANSWER).await;
        let with_token = format!("{base}?token=s3cr3t-instance-token&lang=en");
        let out = dispatch(tool(&with_token), json!({"query": "eclipse rust"})).await;
        let request = request.await.unwrap();
        assert!(!out.is_error, "{}", out.output);
        let line = request.lines().next().unwrap_or_default();
        assert!(
            line.contains("token=s3cr3t-instance-token"),
            "the configured query pair reached the instance: {line}"
        );
        assert!(
            line.contains("lang=en"),
            "and every other configured pair with it: {line}"
        );
        // The query's own parameters are still set, and exactly once.
        assert!(line.contains("q=eclipse+rust"), "{line}");
        assert!(line.contains("format=json"), "{line}");
        assert_eq!(
            line.matches("format=").count(),
            1,
            "a configured `format` must not be duplicated beside the query's own: {line}"
        );

        // A configured `q` is the query's, not the stale value from the config.
        let (base, request) = mock("200 OK", ANSWER).await;
        let with_q = format!("{base}?q=stale&token=keep-me");
        let out = dispatch(tool(&with_q), json!({"query": "fresh"})).await;
        let request = request.await.unwrap();
        assert!(!out.is_error, "{}", out.output);
        let line = request.lines().next().unwrap_or_default();
        assert!(line.contains("q=fresh"), "{line}");
        assert!(!line.contains("q=stale"), "{line}");
        assert!(line.contains("token=keep-me"), "{line}");
    }

    #[tokio::test]
    async fn a_result_is_a_row_with_title_url_snippet_and_the_date_when_there_is_one() {
        let (base, _request) = mock("200 OK", ANSWER).await;
        let out = dispatch(tool(&base), json!({"query": "eclipse rust"})).await;
        assert!(!out.is_error, "{}", out.output);
        // `results = 2`, so the third hit is not asked for; the url-less one is never drawn.
        assert_eq!(
            out.output,
            "1. Eclipse Rust\n   https://example.invalid/one\n   The first snippet.\n   published 2026-11-30T00:00:00+00:00\n\n2. Second\n   https://example.invalid/two\n   Another."
        );
    }

    #[tokio::test]
    async fn a_count_overrides_the_default_and_is_capped() {
        let (base, _request) = mock("200 OK", ANSWER).await;
        let out = dispatch(tool(&base), json!({"query": "x", "count": 99})).await;
        assert!(!out.is_error, "{}", out.output);
        assert!(
            out.output.contains("1. ") && out.output.contains("2. "),
            "{}",
            out.output
        );
        assert!(!out.output.contains("3. "), "{}", out.output);
    }

    #[tokio::test]
    async fn zero_results_says_so_and_quotes_the_query() {
        let (base, _request) = mock("200 OK", r#"{"query":"nothing","results":[]}"#).await;
        let out = dispatch(tool(&base), json!({"query": "nothing at all"})).await;
        assert!(!out.is_error, "{}", out.output);
        assert_eq!(
            out.output,
            format!("no results for \"nothing at all\" from {base}")
        );
    }

    /// `#866`: SearXNG answers 200 with an empty `results` and `unresponsive_engines` when its
    /// upstreams time out or are rate-limited. Reported as "no results", it read as a fact about the
    /// query and the model concluded there was nothing to find.
    #[tokio::test]
    async fn an_instance_whose_engines_did_not_answer_is_an_error_naming_them() {
        let (base, _request) = mock(
            "200 OK",
            r#"{"query":"x","results":[],"unresponsive_engines":[["google","timeout"],["brave","captcha"]]}"#,
        )
        .await;
        let out = dispatch(tool(&base), json!({"query": "x"})).await;
        assert!(out.is_error, "{}", out.output);
        assert!(
            out.output.contains("google (timeout)") && out.output.contains("brave (captcha)"),
            "{}",
            out.output
        );
        assert!(
            !out.output.contains("no results for"),
            "not a fact about the query: {}",
            out.output
        );
    }

    /// The older shape — a bare list of engine names — is read too, and an empty list with no
    /// unresponsive engines is still a fact about the query.
    #[tokio::test]
    async fn an_engine_list_in_the_older_shape_is_still_named() {
        let (base, _request) = mock(
            "200 OK",
            r#"{"query":"x","results":[],"unresponsive_engines":["google"]}"#,
        )
        .await;
        let out = dispatch(tool(&base), json!({"query": "x"})).await;
        assert!(out.is_error, "{}", out.output);
        assert!(out.output.contains("google"), "{}", out.output);
    }

    #[tokio::test]
    async fn a_403_names_the_instance_and_the_format_to_enable() {
        let (base, _request) = mock("403 Forbidden", "").await;
        let out = dispatch(tool(&base), json!({"query": "x"})).await;
        assert!(out.is_error, "{}", out.output);
        assert!(
            out.output.contains(&base)
                && out.output.contains("403")
                && out.output.contains("format=json"),
            "{}",
            out.output
        );
    }

    #[tokio::test]
    async fn an_unreachable_instance_names_the_key_and_the_url() {
        // Port 9 is discard: nothing listens, so the connection is refused at once.
        let out = dispatch(tool("http://127.0.0.1:9"), json!({"query": "x"})).await;
        assert!(out.is_error, "{}", out.output);
        assert!(
            out.output.contains("`[search] url`") && out.output.contains("http://127.0.0.1:9"),
            "{}",
            out.output
        );
    }

    /// `#2177`: `[search] url` can carry a basic-auth userinfo or a token in its query. The
    /// description is sent to the model on every turn and the `no results` answer is a sentence it
    /// reads and quotes back, so both print the redacted address while the request still carries
    /// the configured one.
    #[tokio::test]
    async fn a_credential_in_the_search_url_is_never_printed() {
        let (base, _request) = mock("200 OK", r#"{"query":"nothing","results":[]}"#).await;
        let secret = base.replacen("http://", "http://scout:s3cr3t@", 1);
        let found = tool(&secret);
        assert!(
            !found.description().contains("s3cr3t"),
            "the description goes out on every request: {}",
            found.description()
        );
        assert!(
            found.description().contains("<redacted>"),
            "the address is still named, without the credential: {}",
            found.description()
        );
        let out = dispatch(found, json!({"query": "nothing at all"})).await;
        assert!(!out.is_error, "{}", out.output);
        assert!(
            !out.output.contains("s3cr3t"),
            "an answer the model reads must not repeat the credential: {}",
            out.output
        );
        assert!(out.output.contains("<redacted>"), "{}", out.output);
        assert!(
            out.output.contains("127.0.0.1"),
            "redacting the userinfo keeps the host the sentence is about: {}",
            out.output
        );
    }

    /// The other half of `#2177`: a failure's detail is `reqwest`'s own `Display`, which ends in the
    /// address the client was handed — so the cause is scrubbed too, not just the sentence around
    /// it.
    #[tokio::test]
    async fn an_unreachable_instance_does_not_repeat_the_credential_in_the_cause() {
        let out = dispatch(
            tool("http://scout:s3cr3t@127.0.0.1:9"),
            json!({"query": "x"}),
        )
        .await;
        assert!(out.is_error, "{}", out.output);
        assert!(
            out.output.contains("`[search] url`") && out.output.contains("<redacted>"),
            "{}",
            out.output
        );
        assert!(
            !out.output.contains("s3cr3t"),
            "the cause repeats the configured address verbatim if it is not scrubbed: {}",
            out.output
        );
    }

    #[tokio::test]
    async fn a_body_that_is_not_the_json_says_what_arrived() {
        let (base, _request) = mock("200 OK", "<html>nope</html>").await;
        let out = dispatch(tool(&base), json!({"query": "x"})).await;
        assert!(out.is_error, "{}", out.output);
        assert!(out.output.contains("format=json"), "{}", out.output);
    }

    #[tokio::test]
    async fn an_answer_over_the_cap_is_refused_by_the_cap_not_by_the_json() {
        // `#2776`: the ceiling was checked *after* `body.extend_from_slice(&chunk)`, so one
        // oversized chunk was copied onto the heap and only then refused.
        //
        // This pins the refusal and its wording, which is what a caller sees. It does **not**
        // prove the chunk is not copied — both orders return the same sentence, so no black-box
        // test can tell them apart. The evidence for that half is the code: the length is now
        // compared before the bytes are kept.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf).await;
            // A body one byte over the ceiling, sent as a single chunk.
            let body = vec![b'x'; 1024 * 1024 + 1];
            let head = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            let _ = s.write_all(head.as_bytes()).await;
            let _ = s.write_all(&body).await;
        });
        let out = dispatch(tool(&base), json!({"query": "x"})).await;
        assert!(out.is_error, "{}", out.output);
        assert!(
            out.output.contains("more than"),
            "the ceiling is named, not the JSON parser: {}",
            out.output
        );
    }

    #[tokio::test]
    async fn a_time_range_that_is_not_one_of_the_five_is_refused_by_name() {
        let tool = tool("http://127.0.0.1:9");
        let err = tool
            .call(json!({"query": "x", "time_range": "fortnight"}))
            .await
            .expect_err("the validation happens before the request");
        assert!(err.to_string().contains("fortnight"), "{err}");
    }

    #[test]
    fn an_empty_url_means_there_is_no_tool() {
        assert!(WebSearch::new(&SearchConfig::default()).is_err());
        assert!(WebSearch::new(&SearchConfig {
            url: "not a url".into(),
            ..SearchConfig::default()
        })
        .is_err());
    }

    /// The registry rule, not just the constructor: with no URL the tool does not exist, so it is
    /// not in a request's `tools` array and a call naming it is refused as unknown.
    #[test]
    fn the_registry_offers_web_search_only_when_an_instance_is_configured() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::default();
        let mut registry = ToolRegistry::from_config(&cfg.tools, dir.path().to_path_buf());
        let mut problems = Vec::new();

        register(&mut registry, &cfg, &mut problems);
        assert!(
            !registry.names().iter().any(|name| name == "web_search"),
            "no URL, no tool: {:?}",
            registry.names()
        );

        cfg.search.url = "http://127.0.0.1:9".into();
        register(&mut registry, &cfg, &mut problems);
        assert!(
            registry.names().iter().any(|name| name == "web_search"),
            "a URL registers it: {:?}",
            registry.names()
        );
        assert!(problems.is_empty(), "{problems:?}");

        // A bad URL is a problem the doctor can print, and still no tool.
        cfg.search.url = "not a url".into();
        let mut fresh = ToolRegistry::from_config(&cfg.tools, dir.path().to_path_buf());
        register(&mut fresh, &cfg, &mut problems);
        assert!(!fresh.names().iter().any(|name| name == "web_search"));
        assert_eq!(problems.len(), 1, "{problems:?}");
    }

    /// `#2323`: `,` `;` `(` and `)` are legal in a URL's userinfo and query, so an address wrapped
    /// in them was cut inside itself — the half that came back no longer parsed, so it went out
    /// unredacted with the rest of the credential beside it. A multi-byte space before `://` was
    /// stepped over by one byte, which panics. The same rule as `tools_browser`.
    #[test]
    fn a_url_wrapped_in_punctuation_is_redacted_whole_and_widespace_does_not_panic() {
        let text =
            "error sending request for url (http://user:p,a;ss(wd)@search.internal:8080/x?t=1)";
        let out = crate::http::quiet(text);
        assert!(
            !out.contains("p,a;ss(wd)"),
            "the credential was printed: {out}"
        );
        assert!(
            out.contains("http://<redacted>@search.internal:8080/x?t=1"),
            "the whole address is redacted, not its first half: {out}"
        );
        assert!(
            out.ends_with(')'),
            "the sentence's own bracket stays in the prose: {out:?}"
        );
        // U+00A0 is whitespace in two bytes: stepping over it by one used to split the character.
        let wide = "failed\u{a0}http://user:pw@host/x";
        assert!(
            crate::http::quiet(wide).contains("http://<redacted>@host/x"),
            "the address after a wide space is still redacted: {:?}",
            crate::http::quiet(wide)
        );
    }

    /// The probe is what setup and doctor use; it must speak the same request the tool does.
    #[tokio::test]
    async fn the_probe_counts_what_the_instance_answered() {
        let (base, request) = mock("200 OK", ANSWER).await;
        assert_eq!(probe(&base, Duration::from_secs(5)).await.unwrap(), 3);
        let request = request.await.unwrap();
        assert!(request.contains("q=eclipse") && request.contains("format=json"));
    }

    /// Live, and ignored by default because it leaves the machine:
    /// `ECLIPSE_SEARCH_URL=https://search.example.com cargo test -p eclipse-core --lib live_search -- --ignored --nocapture`
    ///
    /// The stub tests prove the request shape; this proves the shape is what a real SearXNG
    /// answers. It is the one test that can tell a change in the instance's JSON from a bug here.
    #[tokio::test]
    #[ignore = "network: set ECLIPSE_SEARCH_URL to a SearXNG"]
    async fn live_search_answers_with_real_urls() {
        let base = std::env::var("ECLIPSE_SEARCH_URL").expect("ECLIPSE_SEARCH_URL");
        let tool = WebSearch::new(&SearchConfig {
            url: base,
            ..SearchConfig::default()
        })
        .unwrap();
        let out = dispatch(tool, json!({"query": "eclipse rust agent", "count": 3})).await;
        println!("{}", out.output);
        assert!(!out.is_error, "{}", out.output);
        assert!(
            out.output.contains("https://") || out.output.contains("http://"),
            "a row without a URL is not a result: {}",
            out.output
        );
    }
}
