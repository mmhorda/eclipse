//! `#1725`: the browser — five verbs against a browsing container somebody already runs.
//!
//! `[vision]`, `[search]` and the `[audio]` routes left one auxiliary missing: the thing that means
//! no clicking, no logging in, and no reading of a page that is not served as text. The shape was
//! decided in `docs/TODO.md` (decision 23) and it is the shape of every other auxiliary here — a
//! client for an endpoint the person configures, discovered by a probe, never a bundled engine:
//!
//! - `browser_navigate {url}` — go somewhere, wait for the load, say where it landed.
//! - `browser_click {selector}` — press the element a CSS selector names.
//! - `browser_type {selector, text, submit?}` — put text in a field the way a person does, so a
//!   framework's own `input` handlers see it; `submit` presses the form's submit.
//! - `browser_read {selector?, format?}` — the text the page renders (or its HTML), so a page that
//!   needs JavaScript is read as it looks rather than as its source.
//! - `browser_screenshot {full_page?}` — a PNG, kept in the attachments store and attached to the
//!   result with the same budget `view_image` enforces.
//!
//! **Two transports, chosen by what the endpoint answers** (`#1749`). CDP is Chrome's DevTools
//! protocol — `browserless`, a headless Chrome, an Electron app started with
//! `--remote-debugging-port`; the socket library was already in the workspace (`eclipse-web`'s
//! terminal), so that adds a feature flag rather than a technology. A Firefox build — and
//! `camoufox-browser`, the anti-detection container this install runs, is one — speaks Juggler, not
//! CDP, and publishes no DevTools port at all; it answers its own HTTP API instead, in
//! `camofox.rs`. Which one it is, is discovered: `/json/version` with a debugging socket is CDP,
//! `/health` answering `engine: camoufox` is the container. There is no `backend` key, because the
//! address already says which browser, and a second way to say it is a way to be wrong.
//!
//! **One connection per call, nothing held.** A browser is not this process's state: a run that
//! navigates and then reads is two calls and two handshakes, which on a LAN costs single-digit
//! milliseconds and buys the thing a long-lived socket would cost — no lock, no reconnect logic, no
//! session to leak between two runs that happen to touch the same container. What *is* held is the
//! page: the browser keeps the tab, and every call attaches to whichever page is open.
//!
//! **The configured address wins over the address the browser prints.** `/json/version` answers a
//! `webSocketDebuggerUrl` built from the `Host` header it was asked with, and a container that
//! prints `ws://127.0.0.1:9222/…` is right about itself and wrong about the LAN. So the *path* is
//! taken from the browser and the *host and scheme* from `[browser] url` — the address the person
//! proved works from here. Every verb therefore speaks over the address they configured, whatever
//! the container thinks its name is.

use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderName;
use tokio_tungstenite::tungstenite::Message;

use crate::config::{BrowserConfig, Config};
use crate::tools::{str_arg, Tool, ToolError, ToolOutput};

/// The second transport (`#1749`): a Firefox/Juggler container's own HTTP API.
mod camofox;

pub const NAVIGATE: &str = "browser_navigate";
pub const CLICK: &str = "browser_click";
pub const TYPE: &str = "browser_type";
pub const READ: &str = "browser_read";
pub const SCREENSHOT: &str = "browser_screenshot";

/// Every name this module registers, in the order `tools list` shows them.
pub const NAMES: [&str; 5] = [NAVIGATE, CLICK, TYPE, READ, SCREENSHOT];

/// How long one `Runtime.evaluate` that is waiting for a navigation is given, on top of the
/// endpoint's own timeout. A page that navigates away destroys the context that would have answered,
/// and the answer arrives as an error rather than as a slow reply — so this is the pause before the
/// client decides that is what happened.
const SETTLE: Duration = Duration::from_millis(120);

/// How many times a description is attempted after a navigation: a context recreated by a fresh
/// document refuses the first evaluate often enough that one retry is the difference between "it
/// works" and "it works most of the time".
const DESCRIBE_ATTEMPTS: usize = 3;

/// Whether `[browser] url` names an address this build can drive, and what it is — the static half
/// of [`probe`], for `doctor`, which reports without touching the network.
pub fn endpoint(cfg: &BrowserConfig) -> Result<String, String> {
    Endpoint::from_config(cfg).map(|endpoint| crate::http::shown(&endpoint.base))
}

/// One endpoint, resolved from the config once so every verb reads the same three facts.
#[derive(Debug, Clone)]
struct Endpoint {
    /// `http(s)://host:port`, no trailing slash — what the person proved reachable.
    base: String,
    /// A bearer token, when the container wants one. Never printed.
    token: Option<String>,
    timeout: Duration,
}

impl Endpoint {
    fn from_config(cfg: &BrowserConfig) -> Result<Self, String> {
        let base = cfg.url.trim().trim_end_matches('/').to_string();
        if base.is_empty() {
            return Err("`[browser] url` is empty, so no browser tool exists".to_string());
        }
        // `#2049`: both refusals are printed — by `probe`, by `doctor`, by a bug report pasted
        // from either — so the address they quote is the redacted one, the same rule every other
        // sentence in this module follows.
        let url = reqwest::Url::parse(&base).map_err(|e| {
            format!(
                "`[browser] url` is not a URL ({:?}): {e}",
                crate::http::shown(&base)
            )
        })?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(format!(
                "`[browser] url` is {:?}: a browser endpoint is reached over http(s) (its \
                 debugging socket is derived from it), not `{}`",
                crate::http::shown(&base),
                url.scheme()
            ));
        }
        Ok(Self {
            base,
            token: Some(cfg.token.trim().to_string()).filter(|t| !t.is_empty()),
            // A zero here would make every call fail as a timeout; the file ships a real number and
            // a hand-edited `0` reads as "the smallest answer this could be", not "no limit".
            timeout: Duration::from_secs(cfg.timeout_secs.max(1)),
        })
    }

    /// A URL at `path` under the configured address (`#2178`).
    ///
    /// `[browser] url` may carry its token in a query (`https://browser.example.com?token=secret`,
    /// which [`Self::socket`] exists for), and plain concatenation put the API path *inside* the
    /// token's value — `https://browser.example.com?token=secret/json/version` — so CDP and
    /// camoufox probing and every command failed for that config. The base is parsed here, so the
    /// path is a path and the query stays a query.
    fn http(&self, path: &str) -> String {
        let Ok(mut url) = reqwest::Url::parse(&self.base) else {
            // `from_config` refuses an address that does not parse, so this is a value built by
            // hand; plain concatenation is all a string can do with it.
            return format!("{}{path}", self.base);
        };
        let (path, asked) = match path.split_once('?') {
            Some((path, query)) => (path, Some(query)),
            None => (path, None),
        };
        let joined = format!("{}{path}", url.path().trim_end_matches('/'));
        url.set_path(&joined);
        let configured = url
            .query()
            .filter(|query| !query.is_empty())
            .map(str::to_string);
        let query = match (configured, asked) {
            (Some(configured), Some(asked)) if !asked.is_empty() => {
                Some(format!("{configured}&{asked}"))
            }
            (Some(configured), _) => Some(configured),
            (_, Some(asked)) if !asked.is_empty() => Some(asked.to_string()),
            _ => None,
        };
        match query {
            Some(query) => url.set_query(Some(&query)),
            None => url.set_query(None),
        }
        url.to_string()
    }

    /// The debugging socket for a URL the browser printed, re-hosted against the configured
    /// address: the path (and any query a container puts its token in) is the browser's, the host
    /// and scheme are the person's.
    fn socket(&self, printed: &str) -> String {
        let parsed = reqwest::Url::parse(printed).ok();
        let tail = match &parsed {
            Some(url) => path_and_query(url),
            // Not a URL: a container can print a relative reference (`/devtools/browser/abc`),
            // and handing that to the socket library fails the attach. It is a path, though, and
            // this endpoint knows the host it must be joined to (`#1757`).
            None => match reqwest::Url::parse(&self.base).and_then(|base| base.join(printed)) {
                Ok(url) => path_and_query(&url),
                // Not even a relative reference: the browser printed something this cannot
                // improve on, so it is handed back and the socket library says what is wrong.
                Err(_) => return printed.to_string(),
            },
        };
        // `#2178`: a query on `[browser] url` is part of the address — a token the container wants
        // on the handshake — and it cannot be carried through by string concatenation, which put
        // the socket path inside the token's value. The authority is built from the parsed base and
        // the base's query comes first, in front of whatever the browser printed.
        let Ok(base) = reqwest::Url::parse(&self.base) else {
            return printed.to_string();
        };
        let scheme = if base.scheme() == "https" {
            "wss"
        } else {
            "ws"
        };
        let mut authority = String::new();
        // `#2256`: `http://:secret@host:9222` is a URL the parser accepts and `http` carried,
        // while this branch required a username and dropped the password with it — the probe
        // authenticated and the handshake did not. An empty user with a password is still userinfo.
        if !base.username().is_empty() || base.password().is_some() {
            authority.push_str(base.username());
            if let Some(password) = base.password() {
                authority.push(':');
                authority.push_str(password);
            }
            authority.push('@');
        }
        authority.push_str(base.host_str().unwrap_or_default());
        if let Some(port) = base.port() {
            authority.push_str(&format!(":{port}"));
        }
        let (path, printed_query) = match tail.split_once('?') {
            Some((path, query)) => (path, Some(query)),
            None => (tail.as_str(), None),
        };
        let mut out = format!("{scheme}://{authority}{path}");
        match (base.query(), printed_query) {
            (Some(configured), Some(browser)) if !configured.is_empty() && !browser.is_empty() => {
                out.push_str(&format!("?{configured}&{browser}"));
            }
            (Some(configured), _) if !configured.is_empty() => {
                out.push_str(&format!("?{configured}"));
            }
            (_, Some(browser)) if !browser.is_empty() => out.push_str(&format!("?{browser}")),
            _ => {}
        }
        out
    }

    fn auth(&self) -> Vec<(&'static str, String)> {
        match &self.token {
            Some(token) => vec![("Authorization", format!("Bearer {token}"))],
            None => Vec::new(),
        }
    }

    /// The sentence a person reads when their container is down. `reqwest`'s own Display is
    /// "error sending request for url (…)" — which repeats the address and says nothing about what
    /// to check — so the address is named once and the cause is kept.
    fn unreachable(&self, e: crate::http::HttpError) -> String {
        if e.timed_out() {
            format!(
                "{}: no answer within {} s — is the container running and its port published?",
                crate::http::shown(&self.base),
                self.timeout.as_secs()
            )
        } else {
            // `#2049`: `HttpError`'s detail is `reqwest::Error`'s Display, which ends in
            // `for url (<the address it was handed>)` — the raw `[browser] url`, userinfo and
            // query token included. `shown` above is not enough while the cause repeats it.
            format!(
                "{}: could not be reached ({}) — is the container running and its port published?",
                crate::http::shown(&self.base),
                crate::http::quiet(&e.to_string())
            )
        }
    }

    /// One request, with the endpoint's token and timeout. `Reach::Anywhere` is the rule for an
    /// address the *person* wrote into their own config (`http.rs`): a container on the LAN is the
    /// normal case here, and refusing it would refuse the feature.
    async fn send(
        &self,
        method: reqwest::Method,
        path: &str,
        content_type: Option<&str>,
        body: Option<Vec<u8>>,
    ) -> Result<(String, reqwest::Response), String> {
        // What a failure sentence prints is the redacted address (`#1762`); the request itself
        // still goes to the raw one, because a userinfo there may be how the container
        // authenticates.
        let raw = self.http(path);
        let address = crate::http::shown(&raw);
        let url = reqwest::Url::parse(&raw).map_err(|e| format!("{address}: {e}"))?;
        let mut headers: Vec<(&str, String)> = self.auth();
        if let Some(kind) = content_type {
            headers.push(("Content-Type", kind.to_string()));
        }
        let borrowed: Vec<(&str, &str)> = headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect();
        let response = crate::http::request(
            method,
            &url,
            self.timeout,
            crate::http::Reach::Anywhere,
            &borrowed,
            body.as_deref(),
        )
        .await
        .map_err(|e| self.unreachable(e))?;
        Ok((address, response))
    }

    /// Read a response body in chunks up to `limit` bytes, returning `(text, exceeded)` so neither
    /// `get_json` nor `post_json` ever buffers an unbounded response on the heap (`#3133`).
    async fn read_text_capped(
        raw: &str,
        mut response: reqwest::Response,
        limit: usize,
    ) -> Result<(String, bool), String> {
        let mut bytes: Vec<u8> = Vec::new();
        let mut over = false;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| format!("{raw}: {}", crate::http::quiet(&e.to_string())))?
        {
            if bytes.len() + chunk.len() > limit {
                let take = limit.saturating_sub(bytes.len());
                bytes.extend_from_slice(&chunk[..take]);
                over = true;
                break;
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok((String::from_utf8_lossy(&bytes).into_owned(), over))
    }

    async fn get_json(&self, path: &str) -> Result<Value, String> {
        const MAX_JSON_BYTES: usize = 1024 * 1024;
        const MAX_ERR_BYTES: usize = 4096;
        let (raw, response) = self.send(reqwest::Method::GET, path, None, None).await?;
        let status = response.status();
        let limit = if status.is_success() {
            MAX_JSON_BYTES
        } else {
            MAX_ERR_BYTES
        };
        let (body, over) = Self::read_text_capped(&raw, response, limit).await?;
        if !status.is_success() {
            return Err(format!(
                "{raw} answered {status} — {}. A container that is up but not debugging answers \
                 like this; the endpoint has to be the port that speaks the browser's protocol.",
                clip(&body, 200)
            ));
        }
        if over {
            return Err(format!(
                "{raw}: the JSON answer is larger than the {MAX_JSON_BYTES} bytes this call reads"
            ));
        }
        serde_json::from_str(&body).map_err(|e| {
            format!("{raw} did not answer JSON (is this the browser's own port?): {e}")
        })
    }

    /// One `POST` with a JSON body — camoufox's shape for every verb but a screenshot.
    async fn post_json(&self, path: &str, body: &Value) -> Result<Value, String> {
        const MAX_JSON_BYTES: usize = 1024 * 1024;
        const MAX_ERR_BYTES: usize = 4096;
        let payload = serde_json::to_vec(body)
            .map_err(|e| format!("{}: {e}", crate::http::shown(&self.http(path))))?;
        let (raw, response) = self
            .send(
                reqwest::Method::POST,
                path,
                Some("application/json"),
                Some(payload),
            )
            .await?;
        let status = response.status();
        let limit = if status.is_success() {
            MAX_JSON_BYTES
        } else {
            MAX_ERR_BYTES
        };
        let (text, over) = Self::read_text_capped(&raw, response, limit).await?;
        if !status.is_success() {
            let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            // A container states its refusals as JSON with the sentence in `error` (camoufox
            // answers `422 {error, retryable, code, recovery}`); quoting that field is what keeps a
            // model from reading a body of JSON at all.
            let said = parsed
                .get("error")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| clip(&text, 200));
            return Err(format!("{raw} answered {status} — {said}"));
        }
        if over {
            return Err(format!(
                "{raw}: the JSON answer is larger than the {MAX_JSON_BYTES} bytes this call reads"
            ));
        }
        let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if parsed.is_null() {
            return Err(format!("{raw} did not answer JSON: {}", clip(&text, 200)));
        }
        Ok(parsed)
    }

    /// One `GET` whose body is bytes, with the content type it arrived as.
    ///
    /// `#2121`: the body is read in chunks against `cap` instead of being buffered whole and
    /// measured afterwards — a container answering a screenshot with a hundred megabytes had all
    /// of it on this process's heap before `camofox::screenshot` compared it with
    /// `MAX_PICTURE_BYTES`. A refusal is a sentence, so its body is read to a paragraph and no
    /// further.
    async fn get_bytes(&self, path: &str, cap: usize) -> Result<(String, Vec<u8>), String> {
        let (raw, mut response) = self.send(reqwest::Method::GET, path, None, None).await?;
        let status = response.status();
        let kind = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_string();
        let limit = if status.is_success() { cap } else { 200 };
        let mut bytes: Vec<u8> = Vec::new();
        let mut over = false;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| format!("{raw}: {}", crate::http::quiet(&e.to_string())))?
        {
            if bytes.len() + chunk.len() > limit {
                over = true;
                break;
            }
            bytes.extend_from_slice(&chunk);
        }
        if !status.is_success() {
            return Err(format!(
                "{raw} answered {status} — {}",
                clip(&String::from_utf8_lossy(&bytes), 200)
            ));
        }
        if over {
            return Err(format!(
                "{raw}: the answer is larger than the {cap} bytes this call reads — ask for a \
                 smaller viewport or read the page instead"
            ));
        }
        Ok((kind, bytes))
    }
}

/// Whether the endpoint answers, and with which browser, said in one sentence (`eclipse config
/// check`, and the wizard's own probe if it ever asks). `Ok` carries what answers there; `Err` is
/// the reason nothing this build can drive did, already addressed.
///
/// Two transports means two probes, in the order that costs least for the common case: one `GET
/// /json/version` names Chrome's socket, one `GET /health` names camoufox. The failure is a single
/// sentence naming both, because a raw `404 Cannot GET /json/version` from a Firefox container is
/// exactly what `#1749` was filed about.
pub async fn probe(cfg: &BrowserConfig) -> Result<String, String> {
    let endpoint = Endpoint::from_config(cfg)?;
    if cfg.url.trim().is_empty() {
        return Err("`[browser] url` is empty".to_string());
    }
    let cdp = endpoint.get_json("/json/version").await;
    if let Ok(version) = &cdp {
        let browser = version
            .get("Browser")
            .and_then(Value::as_str)
            .unwrap_or("a DevTools endpoint");
        // A DevTools answer with no socket is a port something else is listening on (a proxy that
        // rewrote the body, a page served from the same port).
        if version.get("webSocketDebuggerUrl").is_none() {
            return Err(format!(
                "{} answered as {browser} but named no debugging socket, so nothing here can be \
                 driven",
                crate::http::shown(&endpoint.base)
            ));
        }
        return Ok(format!(
            "{browser} at {} over CDP",
            crate::http::shown(&endpoint.base)
        ));
    }
    match camofox::health(&endpoint).await {
        Ok(health) if camofox::is_camoufox(&health) => {
            let running = health.get("browserRunning").and_then(Value::as_bool) == Some(true);
            Ok(format!(
                "camoufox at {} (browser {}; {})",
                crate::http::shown(&endpoint.base),
                if running { "running" } else { "stopped" },
                if running {
                    "its HTTP API drives the five browser tools"
                } else {
                    "the first browser call starts it"
                }
            ))
        }
        Ok(_) => Err(format!(
            "{} answered `/health` but not as camoufox: there is no `engine: camoufox` in the answer",
            crate::http::shown(&endpoint.base)
        )),
        Err(camoufox) => Err(not_a_browser(
            &crate::http::shown(&endpoint.base),
            cdp.err().unwrap_or_default(),
            &camoufox,
        )),
    }
}

/// One sentence for an endpoint that answered neither protocol: what each probe said, and what the
/// key has to name instead.
fn not_a_browser(base: &str, cdp: String, camoufox: &str) -> String {
    format!(
        "{base} answers neither protocol this build drives: a Chrome-family DevTools port answers \
         `/json/version` with a debugging socket ({}), and a camoufox container answers `/health` \
         with `engine: camoufox` ({}). Point `[browser] url` at one of those two.",
        first_clause(&cdp),
        first_clause(camoufox)
    )
}

/// The first clause of a probe's sentence — the status line and the address, without the advice
/// that sentence carries when it stands alone. The combined failure is about *what answered*, and
/// two full explanations of what a browser port looks like is the dump `#1749` was filed about.
fn first_clause(said: &str) -> String {
    said.split(" — ").next().unwrap_or(said).to_string()
}

/// One attached page on a CDP socket.
struct Session {
    ws: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    next: i64,
    /// The page this call is attached to, from `Target.attachToTarget` with `flatten`. Every page
    /// command carries it, so a browser with several tabs answers about the one target we picked.
    page: String,
    timeout: Duration,
}

impl Session {
    /// Attach to the open page, or open one when the browser has none, from a `/json/version`
    /// answer the caller has already dialled — the probe that decided this endpoint is CDP.
    ///
    /// Both branches are ordinary: a container started with no URL has a single `about:blank` tab,
    /// and one whose last tab was closed has no page target at all — which is a browser this can
    /// still drive, so it makes the tab rather than sending the model off to do it by hand.
    async fn attach(endpoint: &Endpoint, version: &Value) -> Result<Self, String> {
        let printed = version
            .get("webSocketDebuggerUrl")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                format!(
                    "{} answered but named no `webSocketDebuggerUrl`, so there is no socket to \
                     drive (is this the DevTools port?)",
                    crate::http::shown(&endpoint.base)
                )
            })?;
        let url = endpoint.socket(printed);
        // What a failure sentence prints is the redacted socket (`#1762`): the
        // `webSocketDebuggerUrl` a container prints can carry a `?token=` in its query.
        let address = crate::http::shown(&url);
        let mut request = url
            .as_str()
            .into_client_request()
            .map_err(|e| format!("{address}: {e}"))?;
        if let Some(token) = &endpoint.token {
            let value = format!("Bearer {token}");
            let parsed = value
                .parse()
                .map_err(|_| "`[browser] token` is not a header value".to_string())?;
            request
                .headers_mut()
                .insert(HeaderName::from_static("authorization"), parsed);
        }
        let (ws, _) =
            tokio::time::timeout(endpoint.timeout, tokio_tungstenite::connect_async(request))
                .await
                .map_err(|_| {
                    format!(
                        "{address}: no answer within {} s — is the endpoint reachable from here?",
                        endpoint.timeout.as_secs()
                    )
                })?
                .map_err(|e| format!("{address}: {e}"))?;
        let mut session = Self {
            ws,
            next: 0,
            page: String::new(),
            timeout: endpoint.timeout,
        };
        let targets = session.send_browser("Target.getTargets", json!({})).await?;
        let open = targets
            .get("targetInfos")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find(|info| info.get("type").and_then(Value::as_str) == Some("page"))
            .and_then(|info| info.get("targetId"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let target = match open {
            Some(id) => id,
            None => {
                let created = session
                    .send_browser("Target.createTarget", json!({"url": "about:blank"}))
                    .await?;
                created
                    .get("targetId")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "the browser would not open a page".to_string())?
                    .to_string()
            }
        };
        let attached = session
            .send_browser(
                "Target.attachToTarget",
                json!({"targetId": target, "flatten": true}),
            )
            .await?;
        session.page = attached
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("the browser would not attach to page {target}"))?
            .to_string();
        // `Page.enable` is what makes the load event arrive; a browser that refuses it is one this
        // cannot wait on, and the verbs still work without the wait.
        let _ = session.send_page("Page.enable", json!({})).await;
        Ok(session)
    }

    fn frame(&mut self, method: &str, params: Value, page: bool) -> (i64, String) {
        self.next += 1;
        let id = self.next;
        let mut frame = json!({"id": id, "method": method, "params": params});
        if page {
            frame["sessionId"] = json!(self.page);
        }
        (id, frame.to_string())
    }

    async fn send_browser(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.call(method, params, false).await
    }

    async fn send_page(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.call(method, params, true).await
    }

    /// Write one command and read until *its* answer arrives.
    ///
    /// Everything else on the socket is dropped on purpose: CDP interleaves events with replies, and
    /// a client that takes the next frame as its answer reads a `Network.requestWillBeSent` as a
    /// failure.
    async fn call(&mut self, method: &str, params: Value, page: bool) -> Result<Value, String> {
        let (id, frame) = self.frame(method, params, page);
        self.ws
            .send(Message::Text(frame))
            .await
            .map_err(|e| format!("{method}: the socket refused the command: {e}"))?;
        // One deadline for the whole exchange, not one per frame (`#1754`): a page that emits
        // CDP events or pings faster than `timeout` used to restart the clock on every `continue`
        // and hang the call for as long as the page kept talking.
        let deadline = tokio::time::Instant::now() + self.timeout;
        loop {
            let message = tokio::time::timeout_at(deadline, self.ws.next())
                .await
                .map_err(|_| format!("{method}: no answer within {} s", self.timeout.as_secs()))?
                .ok_or_else(|| format!("{method}: the browser closed the socket"))?
                .map_err(|e| format!("{method}: {e}"))?;
            match message {
                Message::Text(text) => {
                    let Ok(value) = serde_json::from_str::<Value>(text.as_ref()) else {
                        continue;
                    };
                    if value.get("id").and_then(Value::as_u64) != Some(id as u64) {
                        continue;
                    }
                    if let Some(error) = value.get("error") {
                        let said = error
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("the browser refused it");
                        return Err(format!("{method}: {said}"));
                    }
                    return Ok(value.get("result").cloned().unwrap_or(Value::Null));
                }
                Message::Ping(payload) => {
                    let _ = self.ws.send(Message::Pong(payload)).await;
                }
                Message::Close(_) => {
                    return Err(format!("{method}: the browser closed the socket"))
                }
                _ => {}
            }
        }
    }

    /// Read frames until `method` arrives as an event, or the budget runs out.
    ///
    /// `false` is not an error: a click that does not navigate never fires `Page.loadEventFired`,
    /// and saying "no navigation" is the answer the caller wants.
    async fn wait_event(&mut self, method: &str, budget: Duration) -> Result<bool, String> {
        let deadline = tokio::time::Instant::now() + budget;
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return Ok(false);
            }
            match tokio::time::timeout(left, self.ws.next()).await {
                Err(_) => return Ok(false),
                Ok(None) => return Err("the browser closed the socket".to_string()),
                Ok(Some(Err(e))) => return Err(e.to_string()),
                Ok(Some(Ok(Message::Text(text)))) => {
                    let Ok(value) = serde_json::from_str::<Value>(text.as_ref()) else {
                        continue;
                    };
                    if value.get("method").and_then(Value::as_str) == Some(method) {
                        return Ok(true);
                    }
                    if value.get("id").is_some() {
                        // An answer to a command already returned from. Nothing is waiting on it.
                        continue;
                    }
                }
                Ok(Some(Ok(Message::Ping(payload)))) => {
                    let _ = self.ws.send(Message::Pong(payload)).await;
                }
                Ok(Some(Ok(_))) => {}
            }
        }
    }

    /// Evaluate one expression in the page and return its value, by value.
    ///
    /// `Runtime.evaluate` *is* CDP's way to run script in a page — this is a browser client, not a
    /// string being handed to an interpreter, and the only strings that reach it are the ones
    /// built here plus the model's own selector and text, both JSON-escaped into their literals by
    /// [`finder`] and [`typing`] so neither can leave the expression it was quoted into.
    async fn eval(&mut self, expression: &str) -> Result<Value, String> {
        let result = self
            .send_page(
                "Runtime.evaluate",
                json!({
                    "expression": expression,
                    "returnByValue": true,
                    "awaitPromise": true,
                    "userGesture": true,
                }),
            )
            .await?;
        if let Some(details) = result.get("exceptionDetails") {
            let text = details
                .get("exception")
                .and_then(|e| e.get("description"))
                .or_else(|| details.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("the page raised an error");
            return Err(text.to_string());
        }
        Ok(result
            .get("result")
            .and_then(|r| r.get("value"))
            .cloned()
            .unwrap_or(Value::Null))
    }

    /// `{url, title}` for the page as it stands, with the retry a fresh document needs.
    async fn describe(&mut self) -> Result<String, String> {
        let mut last = String::new();
        for attempt in 0..DESCRIBE_ATTEMPTS {
            if attempt > 0 {
                tokio::time::sleep(SETTLE).await;
            }
            match self.eval(DESCRIBE).await {
                Ok(value) => match describe_text(&value) {
                    Some(said) => return Ok(said),
                    None => last = "the page said nothing about itself".to_string(),
                },
                Err(why) => last = why,
            }
        }
        Err(format!("the page would not describe itself: {last}"))
    }

    /// After a click or a submit: say whether the page moved, and where it is now.
    ///
    /// A navigation destroys the context that could have answered, so a *refused* evaluate is the
    /// signal, not a failure — which is why the error branch and the "still loading" branch are the
    /// same branch here.
    async fn after_action(&mut self) -> Result<String, String> {
        tokio::time::sleep(SETTLE).await;
        let settled = matches!(self.eval("document.readyState").await, Ok(Value::String(state)) if state == "complete");
        if !settled {
            let _ = self.wait_event("Page.loadEventFired", self.timeout).await;
        }
        Ok(self
            .describe()
            .await
            .unwrap_or_else(|why| format!("the page did not describe itself: {why}")))
    }

    /// `Page.navigate`, then the load event, then where it landed.
    async fn navigate(&mut self, url: &str) -> Result<String, String> {
        let result = self.send_page("Page.navigate", json!({"url": url})).await?;
        if let Some(error) = result.get("errorText").and_then(Value::as_str) {
            return Err(format!("{url} did not load: {error}"));
        }
        let loaded = self
            .wait_event("Page.loadEventFired", self.timeout)
            .await
            .unwrap_or(false);
        // A page that will not describe itself has still been navigated to. Losing the fact that the
        // navigation succeeded would be the wrong half of the answer to keep.
        let where_it_is = self
            .describe()
            .await
            .unwrap_or_else(|why| format!("{url} (the page did not describe itself: {why})"));
        Ok(if loaded {
            where_it_is
        } else {
            format!(
                "{where_it_is}\n  (still loading after {} s; `browser_read` will show what has \
                 arrived)",
                self.timeout.as_secs()
            )
        })
    }

    /// The object a click helper returns: `{ok, tag, label}` or `{ok: false, why}`.
    fn element(result: Result<Value, String>, selector: &str) -> Result<Value, String> {
        let value = result?;
        if value.get("ok").and_then(Value::as_bool) == Some(true) {
            return Ok(value);
        }
        let why = value
            .get("why")
            .and_then(Value::as_str)
            .unwrap_or("nothing on the page matches");
        Err(format!(
            "{selector:?}: {why} — the page is showing {}",
            value
                .get("showing")
                .and_then(Value::as_str)
                .unwrap_or("something this selector does not name")
        ))
    }
}

/// How a selector reaches the DOM, and what an answer looks like. One helper so click and type
/// cannot disagree about what "found it" means.
fn finder(selector: &str, body: &str) -> String {
    let quoted = serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".to_string());
    format!(
        "(() => {{
  const el = document.querySelector({quoted});
  if (!el) {{
    const seen = Array.from(document.querySelectorAll('body *')).slice(0, 6)
      .map(n => n.tagName.toLowerCase());
    return {{ok: false, why: 'nothing on the page matches that selector',
             showing: seen.join(' ') || 'an empty document'}};
  }}
  {body}
}})()"
    )
}

/// A CSS selector and text, both escaped into the script that uses them.
fn typing(selector: &str, text: &str, submit: bool) -> String {
    let literal = serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_string());
    let mut body = format!(
        "el.focus();
  const proto = el instanceof HTMLTextAreaElement ? HTMLTextAreaElement.prototype
              : el instanceof HTMLInputElement ? HTMLInputElement.prototype : null;
  const slot = proto ? Object.getOwnPropertyDescriptor(proto, 'value') : null;
  if (slot && slot.set) {{
    slot.set.call(el, {literal});
    el.dispatchEvent(new Event('input', {{bubbles: true}}));
    el.dispatchEvent(new Event('change', {{bubbles: true}}));
  }} else {{
    el.textContent = {literal};
    el.dispatchEvent(new InputEvent('input', {{bubbles: true, data: {literal}}}));
  }}"
    );
    if submit {
        body.push_str(
            "
  if (el.form && typeof el.form.requestSubmit === 'function') {
    el.form.requestSubmit();
    return {ok: true, tag: el.tagName.toLowerCase(), submitted: 'the form'};
  }
  el.dispatchEvent(new KeyboardEvent('keydown', {key: 'Enter', code: 'Enter', bubbles: true}));
  el.dispatchEvent(new KeyboardEvent('keyup', {key: 'Enter', code: 'Enter', bubbles: true}));
  return {ok: true, tag: el.tagName.toLowerCase(), submitted: 'Enter'};",
        );
    } else {
        body.push_str(
            "
  return {ok: true, tag: el.tagName.toLowerCase(),
          value: String(el.value ?? el.textContent ?? '').slice(0, 120)};",
        );
    }
    finder(selector, &body)
}

/// The page a call drives, whichever protocol the endpoint speaks.
///
/// Both arms answer the same five questions with the same facts, so the verbs below print one
/// sentence each whichever backend is behind them: the transport is `#1749`'s difference, not the
/// tool's.
enum Driver {
    /// A Chrome-family browser: one websocket, `Target.*` / `Page.*` / `Runtime.*`. Boxed because
    /// the socket and its buffers are a kilobyte and the camoufox arm is a hundred bytes; this enum
    /// lives for one call, and moving a kilobyte twice is not worth a second allocation.
    Cdp(Box<Session>),
    /// A Firefox/Juggler browser behind camoufox's own HTTP API (`camofox.rs`).
    Camofox(camofox::Camofox),
}

impl Driver {
    /// Which protocol this endpoint speaks, by asking: a debugging socket is CDP, `engine:
    /// camoufox` on `/health` is the container, and neither is one sentence naming both.
    async fn open(endpoint: &Endpoint) -> Result<Self, String> {
        let cdp = endpoint.get_json("/json/version").await;
        if let Ok(version) = &cdp {
            if version.get("webSocketDebuggerUrl").is_some() {
                return Ok(Driver::Cdp(Box::new(
                    Session::attach(endpoint, version).await?,
                )));
            }
        }
        match camofox::Camofox::open(endpoint).await {
            Ok(page) => Ok(Driver::Camofox(page)),
            Err(camoufox) => Err(not_a_browser(
                &crate::http::shown(&endpoint.base),
                match cdp {
                    Ok(_) => "answered, but named no `webSocketDebuggerUrl`".to_string(),
                    Err(why) => why,
                },
                &camoufox,
            )),
        }
    }

    async fn navigate(&mut self, url: &str) -> Result<String, String> {
        match self {
            Driver::Cdp(page) => page.navigate(url).await,
            Driver::Camofox(page) => page.navigate(url).await,
        }
    }

    /// `(tag, label, where the page is now)` for the element a selector names.
    async fn click(&mut self, selector: &str) -> Result<(String, String, String), String> {
        match self {
            Driver::Cdp(page) => {
                let script = finder(
                    selector,
                    "el.scrollIntoView({block: 'center'});
  if (typeof el.click === 'function') { el.click(); }
  else { el.dispatchEvent(new MouseEvent('click', {bubbles: true})); }
  const label = String(el.innerText ?? el.value ?? el.getAttribute('aria-label') ?? '').trim().slice(0, 80);
  return {ok: true, tag: el.tagName.toLowerCase(), label: label};",
                );
                let found = Session::element(page.eval(&script).await, selector)?;
                let tag = found
                    .get("tag")
                    .and_then(Value::as_str)
                    .unwrap_or("element")
                    .to_string();
                let label = found
                    .get("label")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let now = page.after_action().await?;
                Ok((tag, label, now))
            }
            Driver::Camofox(page) => page.click(selector).await,
        }
    }

    /// `(tag, how it was submitted when it was, where the page is now)`.
    async fn type_text(
        &mut self,
        selector: &str,
        text: &str,
        submit: bool,
    ) -> Result<(String, Option<String>, String), String> {
        match self {
            Driver::Cdp(page) => {
                let found =
                    Session::element(page.eval(&typing(selector, text, submit)).await, selector)?;
                let tag = found
                    .get("tag")
                    .and_then(Value::as_str)
                    .unwrap_or("element")
                    .to_string();
                if !submit {
                    return Ok((tag, None, String::new()));
                }
                let how = found
                    .get("submitted")
                    .and_then(Value::as_str)
                    .unwrap_or("Enter")
                    .to_string();
                let now = page.after_action().await?;
                Ok((tag, Some(how), now))
            }
            Driver::Camofox(page) => page.type_text(selector, text, submit).await,
        }
    }

    async fn read(
        &mut self,
        selector: Option<&str>,
        html: bool,
        max_bytes: usize,
    ) -> Result<String, String> {
        match self {
            Driver::Cdp(page) => page.read(selector, html, max_bytes).await,
            Driver::Camofox(page) => page.read(selector, html, max_bytes).await,
        }
    }

    async fn screenshot(&mut self, full: bool) -> Result<(Vec<u8>, String), String> {
        match self {
            Driver::Cdp(page) => page.screenshot(full).await,
            Driver::Camofox(page) => page.screenshot(full).await,
        }
    }
}

/// One of the five verbs over one endpoint.
pub struct Browser {
    endpoint: Endpoint,
    verb: Verb,
    max_bytes: usize,
    /// Where a screenshot is kept: the same store, under the same ceiling, that every other picture
    /// goes through. `None` outside a config that has one (there always is one in practice).
    store: Option<(PathBuf, u64)>,
    /// `[browser] allow_local`: whether a navigation may leave the public web (`#1753`).
    allow_local: bool,
    /// Lets tests point the browser at a loopback stand-in; never compiled into release builds.
    #[cfg(test)]
    allow_internal: bool,
}

impl Browser {
    fn new(
        endpoint: Endpoint,
        verb: Verb,
        max_bytes: usize,
        store: Option<(PathBuf, u64)>,
        allow_local: bool,
    ) -> Self {
        Self {
            endpoint,
            verb,
            max_bytes,
            store,
            allow_local,
            #[cfg(test)]
            allow_internal: false,
        }
    }

    /// Whether this build may point the browser at `url` (`#1753`).
    ///
    /// The browser is a second way out of this process, and it used to take any address at all:
    /// `file:` read the container's own files, `data:` took a document nothing vetted, and
    /// `http://169.254.169.254/…` reached a metadata endpoint `fetch` refuses. The policy is
    /// `fetch`'s — http(s) only, and a host that resolves to a public address and nothing else —
    /// with the same test-only escape hatch, because the stand-in endpoint the tests drive lives on
    /// loopback.
    ///
    /// Redirects and subresources are the browser's to follow, not this function's: they need a
    /// proxy or browser policy, which is why the refusal here says what it covers.
    async fn vet(&self, url: &str) -> Result<(), ToolError> {
        #[cfg(test)]
        if self.allow_internal {
            return Ok(());
        }
        let parsed = reqwest::Url::parse(url)
            .map_err(|e| ToolError::InvalidArgs(format!("{url:?} is not a URL: {e}")))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(ToolError::InvalidArgs(format!(
                "{url:?} is not an address the browser may open: only http and https — a `file:`, \
                 `data:` or `about:` address is not reachable from here"
            )));
        }
        // `[browser] allow_local`: the operator said this browser exists to reach their own
        // network, so the host is theirs to choose and only the scheme above is checked.
        if self.allow_local {
            return Ok(());
        }
        let host = crate::netguard::check_url_host(&parsed).map_err(ToolError::InvalidArgs)?;
        let port = parsed.port_or_known_default().unwrap_or(443);
        crate::netguard::resolve_public(&host, port, self.endpoint.timeout)
            .await
            .map_err(ToolError::InvalidArgs)?;
        Ok(())
    }

    /// The five tools for an install that configured an endpoint. An empty `[browser] url` is a
    /// build with no browser, which is the shape `[search] url` already has: not a tool that fails,
    /// a tool the model is never told about.
    pub fn register(
        registry: &mut crate::tools::ToolRegistry,
        cfg: &Config,
        store: Option<(PathBuf, u64)>,
        problems: &mut Vec<String>,
    ) {
        if cfg.browser.url.trim().is_empty() {
            return;
        }
        match Endpoint::from_config(&cfg.browser) {
            Ok(endpoint) => {
                for verb in Verb::ALL {
                    registry.register(
                        std::sync::Arc::new(Browser::new(
                            endpoint.clone(),
                            verb,
                            cfg.tools.max_output_bytes,
                            store.clone(),
                            cfg.browser.allow_local,
                        )),
                        cfg.tools.browser,
                    );
                }
            }
            Err(why) => problems.push(why),
        }
    }

    async fn answer(&self, args: &Value, session: &str) -> Result<ToolOutput, ToolError> {
        // `#1753`: an address is vetted before the driver is opened, so a refused one costs no
        // handshake — and the refusal happens before anything the browser holds is involved.
        let going_to = match self.verb {
            Verb::Navigate => {
                let url = str_arg(args, "url")?;
                self.vet(url).await?;
                Some(url.to_string())
            }
            _ => None,
        };
        let mut page = Driver::open(&self.endpoint)
            .await
            .map_err(ToolError::Failed)?;
        match self.verb {
            Verb::Navigate => {
                let url = going_to.as_deref().unwrap_or_default();
                let where_it_is = page.navigate(url).await.map_err(ToolError::Failed)?;
                Ok(format!("navigated to {where_it_is}").into())
            }
            Verb::Click => {
                let selector = str_arg(args, "selector")?;
                let (tag, label, now) = page.click(selector).await.map_err(ToolError::Failed)?;
                Ok(if label.is_empty() {
                    format!("clicked <{tag}> {selector:?}\n  now at {now}")
                } else {
                    format!("clicked <{tag}> {selector:?} ({label:?})\n  now at {now}")
                }
                .into())
            }
            Verb::Type => {
                let selector = str_arg(args, "selector")?;
                let text = str_arg(args, "text")?;
                let submit = args.get("submit").and_then(Value::as_bool).unwrap_or(false);
                let chars = text.chars().count();
                let (tag, how, now) = page
                    .type_text(selector, text, submit)
                    .await
                    .map_err(ToolError::Failed)?;
                Ok(match how {
                    Some(how) => format!(
                        "typed {chars} character(s) into <{tag}> {selector:?} and submitted with \
                         {how}\n  now at {now}"
                    ),
                    None => format!(
                        "typed {chars} character(s) into <{tag}> {selector:?}; nothing was \
                         submitted"
                    ),
                }
                .into())
            }
            Verb::Read => {
                let selector = args.get("selector").and_then(Value::as_str);
                let html = args.get("format").and_then(Value::as_str) == Some("html");
                let text = page
                    .read(selector, html, self.max_bytes)
                    .await
                    .map_err(ToolError::Failed)?;
                Ok(text.into())
            }
            Verb::Screenshot => {
                let full = args
                    .get("full_page")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let (bytes, at) = page.screenshot(full).await.map_err(ToolError::Failed)?;
                self.keep(session, &bytes, full, &at)
            }
        }
    }

    /// The picture, through the same store and the same ceiling every other picture goes through.
    fn keep(
        &self,
        session: &str,
        bytes: &[u8],
        full: bool,
        at: &str,
    ) -> Result<ToolOutput, ToolError> {
        // `(mime, extension)`, in that order: the extension is the store's business, not this one.
        let (mime, _) = crate::attachments::kind("", bytes).map_err(ToolError::Failed)?;
        let image = crate::message::ImagePart::from_bytes("screenshot.png", mime, bytes)
            .map_err(ToolError::Failed)?;
        let mut text = format!(
            "screenshot of {at} ({}, {})",
            if full { "full page" } else { "the viewport" },
            match crate::attachments::dimensions(bytes) {
                Some((w, h)) => format!("{w}×{h}"),
                None => "size unknown".to_string(),
            }
        );
        let kept = match (&self.store, session.is_empty()) {
            (Some((dir, ceiling)), false) => Some(
                crate::attachments::Store::new(dir.clone(), *ceiling)
                    .keep(session, "screenshot.png", mime, bytes)
                    .map_err(ToolError::Failed)?,
            ),
            _ => None,
        };
        match kept {
            Some(stored) => {
                for line in stored.note("screenshot.png").lines() {
                    text.push('\n');
                    text.push_str(line);
                }
            }
            // A run with no session (a text-only caller) still gets the picture; what it does not
            // get is a path, because there is no directory this run owns to put it in.
            None => text.push_str("\n  (not kept: this run has no session to keep it in)"),
        }
        Ok(ToolOutput {
            text,
            images: vec![image],
        })
    }
}

impl Session {
    /// The page's text or markup, through the script and the sentence both transports share.
    async fn read(
        &mut self,
        selector: Option<&str>,
        html: bool,
        max_bytes: usize,
    ) -> Result<String, String> {
        render_read(
            self.eval(&read_script(selector, html, max_bytes)).await,
            selector,
            max_bytes,
        )
    }

    /// One PNG, as bytes.
    async fn screenshot(&mut self, full: bool) -> Result<(Vec<u8>, String), String> {
        let result = self
            .send_page(
                "Page.captureScreenshot",
                json!({"format": "png", "captureBeyondViewport": full}),
            )
            .await?;
        let encoded = result.get("data").and_then(Value::as_str).ok_or_else(|| {
            "the browser took no screenshot and said nothing about why".to_string()
        })?;
        let bytes = crate::message::decode_base64(encoded)
            .ok_or_else(|| "the screenshot the browser sent is not base64".to_string())?;
        if bytes.len() > crate::message::MAX_PICTURE_BYTES {
            return Err(format!(
                "the screenshot is {} bytes and a picture may be {} — ask for a smaller viewport \
                 or read the page instead",
                bytes.len(),
                crate::message::MAX_PICTURE_BYTES
            ));
        }
        let at = self
            .describe()
            .await
            .unwrap_or_else(|_| "the page".to_string());
        Ok((bytes, at))
    }
}

/// The expression both transports run to say where the page is. One string, so a CDP page and a
/// camoufox page are described by the same script and printed by the same sentence.
const DESCRIBE: &str =
    "JSON.stringify({url: String(location.href), title: String(document.title)})";

/// `url`, and `title` when it has one, out of a describe answer — the two lines every verb prints
/// after it moved the page.
fn describe_text(value: &Value) -> Option<String> {
    let encoded = value.as_str()?;
    let value: Value = serde_json::from_str(encoded).ok()?;
    let url = value.get("url").and_then(Value::as_str).unwrap_or("?");
    let title = value.get("title").and_then(Value::as_str).unwrap_or("");
    Some(if title.is_empty() {
        url.to_string()
    } else {
        format!("{url}\n  {title}")
    })
}

/// The script `browser_read` evaluates. `selector` narrows the root, `html` picks markup over text,
/// and nothing else about the caller changes.
fn read_script(selector: Option<&str>, html: bool, cap: usize) -> String {
    let root = match selector {
        Some(selector) => {
            let quoted = serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".to_string());
            format!("document.querySelector({quoted})")
        }
        None => "document.body".to_string(),
    };
    let pick = if html {
        "root.outerHTML"
    } else {
        "root.innerText"
    };
    // The cap is applied in the page (`#1756`): a 40 MB `outerHTML` used to be serialised over
    // CDP, copied through a replace loop here, and cut afterwards. Slicing by code unit
    // under-counts a multi-byte character as one, so the answer is still cut by bytes below.
    format!(
        "(() => {{
  const root = {root};
  if (!root) return {{ok: false, why: 'nothing on the page matches that selector'}};
  const body = String({pick} ?? '');
  return {{ok: true, url: String(location.href), title: String(document.title),
          body: body.length > {cap} ? body.slice(0, {cap}) : body}};
}})()"
    )
}

/// A read answer as the tool prints it: address, title, then the text, clipped at `max_bytes` with
/// the count of what is left. Shared so the two transports cannot describe one page differently.
fn render_read(
    result: Result<Value, String>,
    selector: Option<&str>,
    max_bytes: usize,
) -> Result<String, String> {
    let value = match selector {
        Some(selector) => Session::element(result, selector)?,
        None => {
            let value = result?;
            if value.get("ok").and_then(Value::as_bool) != Some(true) {
                return Err("the page has no body to read".to_string());
            }
            value
        }
    };
    let url = value.get("url").and_then(Value::as_str).unwrap_or("?");
    let title = value.get("title").and_then(Value::as_str).unwrap_or("");
    // A rendered page carries runs of blank lines that mean nothing; three or more in a row and
    // the reader is looking at layout, not text. Collapsed by repetition rather than by one
    // split, because a four-newline run splits into two pieces that join back with three.
    let raw = value.get("body").and_then(Value::as_str).unwrap_or("");
    // One pass, not a `replace` loop (`#1756`): at most two newlines in a row survive.
    let mut collapsed = String::with_capacity(raw.len());
    let mut run = 0usize;
    for ch in raw.chars() {
        if ch == '\n' {
            run += 1;
            if run > 2 {
                continue;
            }
        } else {
            run = 0;
        }
        collapsed.push(ch);
    }
    let body = collapsed.trim();
    let mut out = format!(
        "{url}{}\n{}",
        if title.is_empty() {
            String::new()
        } else {
            format!("\n  {title}")
        },
        if body.is_empty() {
            match selector {
                Some(selector) => format!("{selector:?} has no text"),
                None => "(the page renders no text)".to_string(),
            }
        } else {
            body.to_string()
        }
    );
    if out.len() > max_bytes {
        // The notice is part of the answer, so it is measured before the cut is chosen
        // (`#1756`); reserving against the widest `left` a budget can print keeps the total at or
        // under `max_bytes`.
        let notice = |left: usize| {
            format!(
                "\n… {left} more byte(s); ask for a selector, or `format: \"html\"` on the \
                 part you need"
            )
        };
        let reserve = notice(out.len()).len();
        let cut = floor_char(&out, max_bytes.saturating_sub(reserve));
        let left = out.len() - cut;
        out.truncate(cut);
        out.push_str(&notice(left));
    }
    Ok(out)
}

#[async_trait]
impl Tool for Browser {
    fn name(&self) -> &str {
        self.verb.name()
    }

    fn description(&self) -> &str {
        self.verb.description()
    }

    fn parameters(&self) -> Value {
        self.verb.parameters()
    }

    fn describe_call(&self, args: &Value) -> String {
        match self.verb {
            Verb::Navigate => format!("go to {}", args["url"].as_str().unwrap_or("?")),
            Verb::Click => format!("click {}", args["selector"].as_str().unwrap_or("?")),
            Verb::Type => format!(
                "type {} into {} ({} character(s){})",
                // What is being typed is the whole point of the decision, and a card that says
                // only how long it is asks the person to approve it blind (`#1758`).
                match args["text"].as_str() {
                    Some(text) if !text.is_empty() => format!("{:?}", clip(text, 60)),
                    _ => "nothing".to_string(),
                },
                args["selector"].as_str().unwrap_or("?"),
                args["text"]
                    .as_str()
                    .map(|t| t.chars().count())
                    .unwrap_or(0),
                if args["submit"].as_bool() == Some(true) {
                    ", then submit"
                } else {
                    ""
                }
            ),
            Verb::Read => match args["selector"].as_str() {
                Some(selector) => format!("read {selector}"),
                None => "read the page".to_string(),
            },
            Verb::Screenshot => format!(
                "take a screenshot{}{}",
                if args["full_page"].as_bool() == Some(true) {
                    " of the whole page"
                } else {
                    ""
                },
                ", kept in the result"
            ),
        }
    }

    async fn call(&self, args: Value) -> Result<String, ToolError> {
        // A text-only caller gets the sentence and never a claim that it saw the picture: the same
        // rule `view_image` follows, said in the other direction.
        let out = self.answer(&args, "").await?;
        if self.verb == Verb::Screenshot {
            return Ok(out.text.replace(
                "the picture is attached to this result",
                "the picture is in the result",
            ));
        }
        Ok(out.text)
    }

    async fn call_output(
        &self,
        args: Value,
        scope: &crate::tools::CallScope<'_>,
    ) -> Result<ToolOutput, ToolError> {
        self.answer(&args, &scope.run.session).await
    }
}

/// The five verbs, as data: one struct serves all five, because what differs between them is a
/// name, a sentence and a script, not a lifetime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verb {
    Navigate,
    Click,
    Type,
    Read,
    Screenshot,
}

impl Verb {
    const ALL: [Verb; 5] = [
        Verb::Navigate,
        Verb::Click,
        Verb::Type,
        Verb::Read,
        Verb::Screenshot,
    ];

    fn name(self) -> &'static str {
        match self {
            Verb::Navigate => NAVIGATE,
            Verb::Click => CLICK,
            Verb::Type => TYPE,
            Verb::Read => READ,
            Verb::Screenshot => SCREENSHOT,
        }
    }

    fn description(self) -> &'static str {
        match self {
            Verb::Navigate => {
                "Go to an http(s) address in the browser this install is configured to drive, wait \
                 for the page to load, and report where it landed (the address and the title). A \
                 page that has not settled says so rather than waiting forever; `browser_read` then \
                 shows what has arrived. This is the way to reach a page that needs JavaScript, a \
                 login or a click — `fetch` reads HTML as text and sees none of that. Private, \
                 loopback and link-local hosts are blocked, and `file:`, `data:` and `about:` \
                 addresses are not accepted, exactly as `fetch` refuses them."
            }
            Verb::Click => {
                "Press the element a CSS selector names, scrolling it into view first, and report \
                 what was pressed (its tag and its own text) and where the page is afterwards. A \
                 selector that matches nothing is an error naming the selector and what the page \
                 is showing, not a silent no-op."
            }
            Verb::Type => {
                "Put text into the field a CSS selector names the way a person does — focus, set the \
                 value through the element's own setter, then fire `input` and `change` — so a \
                 framework's handlers run and the form is really filled in. `submit: true` presses \
                 the form's own submit button (`requestSubmit`), or sends Enter when there is no \
                 form."
            }
            Verb::Read => {
                "The text the page renders — what a person would read, not the source — with the \
                 address and title above it. `selector` narrows it to one element; `format: \
                 \"html\"` gives that element's markup instead of its text. Use this after \
                 `browser_navigate` when `fetch` came back empty because the page is built by \
                 JavaScript."
            }
            Verb::Screenshot => {
                "A PNG of the page as it looks, of the viewport or (with `full_page`) the whole \
                 scrollable page. The picture is attached to the result, under the same 2 MiB \
                 ceiling `view_image` enforces, and kept in the attachments store so a later turn \
                 can look at it again."
            }
        }
    }

    fn parameters(self) -> Value {
        match self {
            Verb::Navigate => json!({"type": "object", "properties": {
                "url": {"type": "string", "description": "The address to open: http or https"}
            }, "required": ["url"]}),
            Verb::Click => json!({"type": "object", "properties": {
                "selector": {"type": "string", "description": "A CSS selector for the element to press, e.g. `button[type=submit]` or `#sign-in`"}
            }, "required": ["selector"]}),
            Verb::Type => json!({"type": "object", "properties": {
                "selector": {"type": "string", "description": "A CSS selector for the field"},
                "text": {"type": "string", "description": "What to put in it; the field's value is replaced, not appended to"},
                "submit": {"type": "boolean", "description": "Press the form's submit (or Enter) afterwards; default false"}
            }, "required": ["selector", "text"]}),
            Verb::Read => json!({"type": "object", "properties": {
                "selector": {"type": "string", "description": "Read only this element's content; omit for the whole body"},
                "format": {"type": "string", "enum": ["text", "html"], "description": "`text` (default) is what the page renders; `html` is the element's markup"}
            }}),
            Verb::Screenshot => json!({"type": "object", "properties": {
                "full_page": {"type": "boolean", "description": "Capture the whole scrollable page instead of the viewport; default false"}
            }}),
        }
    }
}

/// A table's worth of text, cut to `max` bytes at a character boundary.
fn floor_char(text: &str, max: usize) -> usize {
    if text.len() <= max {
        return text.len();
    }
    let mut cut = max;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    cut
}

/// `text` on one line, cut to `max` characters — for a reason quoted inside a sentence.
fn clip(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    let mut out: String = flat.chars().take(max).collect();
    out.push('…');
    out
}

/// The path and query of a parsed URL, as a socket is re-hosted onto.
fn path_and_query(url: &reqwest::Url) -> String {
    let mut tail = url.path().to_string();
    if let Some(query) = url.query() {
        tail.push('?');
        tail.push_str(query);
    }
    tail
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    /// A stand-in DevTools endpoint: HTTP for `/json/version`, a websocket for the commands, and a
    /// scripted answer per method — consumed in the order the client asks for them. Everything this
    /// module puts on the wire is exercised against it, which is the only way to prove five verbs
    /// without a browser on the gate box.
    struct Fake {
        base: String,
        seen: Arc<Mutex<Vec<String>>>,
    }

    impl Fake {
        async fn start(pages: bool, script: Vec<(&'static str, Value)>) -> Fake {
            use tokio::io::AsyncWriteExt;
            let script: Arc<Vec<(&'static str, Value)>> = Arc::new(script);
            let seen: Arc<Mutex<Vec<String>>> = Default::default();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let base = format!("http://{addr}");
            let port = addr.port();
            let seen_task = seen.clone();
            tokio::spawn(async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        return;
                    };
                    let script = script.clone();
                    let seen = seen_task.clone();
                    tokio::spawn(async move {
                        // Peeked, not read: `accept_async` wants the handshake request still in the
                        // socket, and consuming it here is exactly how a fake that looks right
                        // times out every test.
                        let mut head = String::new();
                        for _ in 0..500 {
                            let mut peeked = [0u8; 2048];
                            match stream.peek(&mut peeked).await {
                                Ok(0) | Err(_) => return,
                                Ok(n) => {
                                    if peeked[..n].windows(4).any(|w| w == b"\r\n\r\n".as_slice()) {
                                        head = String::from_utf8_lossy(&peeked[..n]).to_string();
                                        break;
                                    }
                                }
                            }
                            tokio::time::sleep(Duration::from_millis(2)).await;
                        }
                        if !head.to_ascii_lowercase().contains("upgrade: websocket") {
                            let body = json!({
                                "Browser": "Fake/1.0",
                                "webSocketDebuggerUrl": format!(
                                    "ws://127.0.0.1:{port}/devtools/browser/abc"
                                )
                            })
                            .to_string();
                            let response = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = stream.write_all(response.as_bytes()).await;
                            let _ = stream.flush().await;
                            return;
                        }
                        let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                            return;
                        };
                        // How many times each method has been asked: a queue per method is what lets
                        // one fake answer a click, then the page it moved to.
                        let mut asked: HashMap<String, usize> = HashMap::new();
                        while let Some(Ok(message)) = ws.next().await {
                            let Message::Text(text) = message else {
                                continue;
                            };
                            let Ok(value) = serde_json::from_str::<Value>(text.as_ref()) else {
                                continue;
                            };
                            let method = value["method"].as_str().unwrap_or("").to_string();
                            seen.lock().unwrap().push(method.clone());
                            let index = {
                                let slot = asked.entry(method.clone()).or_default();
                                let index = *slot;
                                *slot += 1;
                                index
                            };
                            let result = match method.as_str() {
                                "Target.getTargets" => json!({"targetInfos": if pages {
                                    json!([{"targetId": "P1", "type": "page"}])
                                } else {
                                    json!([])
                                }}),
                                "Target.createTarget" => json!({"targetId": "P2"}),
                                "Target.attachToTarget" => json!({"sessionId": "S1"}),
                                _ => script
                                    .iter()
                                    .filter(|(name, _)| *name == method)
                                    .nth(index)
                                    .map(|(_, answer)| answer.clone())
                                    .unwrap_or(Value::Null),
                            };
                            let reply = json!({"id": value["id"], "result": result});
                            if ws.send(Message::Text(reply.to_string())).await.is_err() {
                                return;
                            }
                            // A navigation is followed by the load event the client waits on.
                            if method == "Page.navigate" {
                                let event = json!({"method": "Page.loadEventFired",
                                                   "sessionId": "S1", "params": {}});
                                let _ = ws.send(Message::Text(event.to_string())).await;
                            }
                        }
                    });
                }
            });
            Fake { base, seen }
        }
    }

    fn endpoint(base: &str) -> Endpoint {
        Endpoint::from_config(&BrowserConfig {
            url: base.to_string(),
            token: String::new(),
            timeout_secs: 5,
            allow_local: false,
        })
        .unwrap()
    }

    async fn tool(base: &str, verb: Verb) -> Browser {
        Browser::new(endpoint(base), verb, 4096, None, false)
    }

    /// The same tool with the test-only hatch open, for the tests that drive a loopback stand-in.
    async fn internal_tool(base: &str, verb: Verb) -> Browser {
        let mut browser = tool(base, verb).await;
        browser.allow_internal = true;
        browser
    }

    /// A `Runtime.evaluate` answer, wrapped the way CDP returns one.
    fn evaluated(value: Value) -> Value {
        json!({"result": {"type": "object", "value": value}})
    }

    /// What `describe` expects to read back: the page's own `{url, title}`, as a JSON string.
    fn described(url: &str, title: &str) -> Value {
        evaluated(json!(json!({"url": url, "title": title}).to_string()))
    }

    fn png() -> Vec<u8> {
        crate::message::decode_base64(
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==",
        )
        .expect("the fixture is base64")
    }

    /// The whole point of the step: a page that needs JavaScript is reachable, and the verbs that
    /// move through it say what actually happened.
    #[tokio::test]
    async fn a_navigation_says_where_the_page_landed_and_what_it_is_called() {
        let fake = Fake::start(
            true,
            vec![
                ("Page.enable", Value::Null),
                ("Page.navigate", json!({"frameId": "F1"})),
                (
                    "Runtime.evaluate",
                    described("https://example.com/after", "After"),
                ),
            ],
        )
        .await;
        let out = internal_tool(&fake.base, Verb::Navigate)
            .await
            .call(json!({"url": "https://example.com"}))
            .await
            .unwrap();
        assert!(out.contains("https://example.com/after"), "{out}");
        assert!(out.contains("After"), "{out}");
        let seen = fake.seen.lock().unwrap().clone();
        assert!(seen.contains(&"Page.navigate".to_string()), "{seen:?}");
        assert!(
            seen.contains(&"Target.attachToTarget".to_string()),
            "a page command is sent on the attached session: {seen:?}"
        );
    }

    /// `#1753`: the browser was a second, ungated way out of this process — `file:` read the
    /// container's own files and a loopback or link-local address reached what `fetch` refuses. The
    /// refusal has to come before the handshake, which is why the endpoint here is a port nothing
    /// listens on: a refused address never gets that far.
    #[tokio::test]
    async fn a_navigation_off_the_public_web_is_refused_before_the_browser_is_opened() {
        let browser = tool("http://127.0.0.1:9", Verb::Navigate).await;
        for (url, needle) in [
            ("file:///etc/passwd", "only http and https"),
            ("data:text/html,<h1>hi</h1>", "only http and https"),
            ("about:blank", "only http and https"),
            (
                "http://169.254.169.254/latest/meta-data/",
                "is not allowed; use a public host name",
            ),
            (
                "http://127.0.0.1:2375/containers/json",
                "is not allowed; use a public host name",
            ),
            ("http://localhost:8080/", "localhost name"),
        ] {
            let err = browser
                .call(json!({ "url": url }))
                .await
                .expect_err("an address the browser may not open");
            let said = err.to_string();
            assert!(said.contains(needle), "{url}: {said}");
        }
    }

    /// `[browser] allow_local`: the operator's opt-in is what lets the browser reach their own
    /// network, and it lifts the host policy only — a `file:` address is still refused.
    #[tokio::test]
    async fn allow_local_lifts_the_host_policy_and_nothing_else() {
        let mut browser = tool("http://127.0.0.1:9", Verb::Navigate).await;
        assert!(
            browser.vet("http://127.0.0.1:8080/").await.is_err(),
            "public hosts only by default"
        );
        browser.allow_local = true;
        assert!(
            browser.vet("http://127.0.0.1:8080/").await.is_ok(),
            "loopback is the operator's own network"
        );
        assert!(
            browser.vet("http://192.168.1.125:8088/").await.is_ok(),
            "a LAN dashboard is what the key is for"
        );
        assert!(
            browser.vet("file:///etc/passwd").await.is_err(),
            "the scheme is checked either way"
        );
    }

    #[tokio::test]
    async fn a_click_reports_the_element_it_pressed_and_the_page_after_it_moved() {
        let fake = Fake::start(
            true,
            vec![
                ("Page.enable", Value::Null),
                (
                    "Runtime.evaluate",
                    evaluated(json!({"ok": true, "tag": "button", "label": "Sign in"})),
                ),
                ("Runtime.evaluate", evaluated(json!("complete"))),
                (
                    "Runtime.evaluate",
                    described("https://example.com/feed", "Feed"),
                ),
            ],
        )
        .await;
        let out = tool(&fake.base, Verb::Click)
            .await
            .call(json!({"selector": "#go"}))
            .await
            .unwrap();
        assert!(out.contains("clicked <button> \"#go\""), "{out}");
        assert!(out.contains("Sign in"), "what it pressed is named: {out}");
        assert!(out.contains("https://example.com/feed"), "{out}");
    }

    #[tokio::test]
    async fn typing_fills_a_field_and_says_nothing_was_submitted() {
        let fake = Fake::start(
            true,
            vec![
                ("Page.enable", Value::Null),
                (
                    "Runtime.evaluate",
                    evaluated(json!({"ok": true, "tag": "input", "value": "me@example.com"})),
                ),
            ],
        )
        .await;
        let out = tool(&fake.base, Verb::Type)
            .await
            .call(json!({"selector": "#email", "text": "me@example.com"}))
            .await
            .unwrap();
        assert!(out.contains("typed 14 character(s)"), "{out}");
        assert!(out.contains("#email"), "{out}");
        assert!(out.contains("nothing was submitted"), "{out}");
    }

    #[tokio::test]
    async fn a_selector_that_matches_nothing_is_an_error_naming_the_selector() {
        let fake = Fake::start(
            true,
            vec![
                ("Page.enable", Value::Null),
                (
                    "Runtime.evaluate",
                    evaluated(json!({
                        "ok": false,
                        "why": "nothing on the page matches that selector",
                        "showing": "html body div noscript"
                    })),
                ),
            ],
        )
        .await;
        let err = tool(&fake.base, Verb::Click)
            .await
            .call(json!({"selector": ".nope"}))
            .await
            .expect_err("a click on nothing is not a success");
        let said = err.to_string();
        assert!(said.contains(".nope"), "{said}");
        assert!(said.contains("nothing on the page matches"), "{said}");
        assert!(
            said.contains("html body"),
            "what the page shows is named: {said}"
        );
    }

    #[tokio::test]
    async fn read_returns_the_text_the_page_renders_with_its_address() {
        let fake = Fake::start(
            true,
            vec![
                ("Page.enable", Value::Null),
                (
                    "Runtime.evaluate",
                    evaluated(json!({
                        "ok": true,
                        "url": "https://example.com/app",
                        "title": "App",
                        "body": "Hello\n\n\n\nworld"
                    })),
                ),
            ],
        )
        .await;
        let out = tool(&fake.base, Verb::Read)
            .await
            .call(json!({}))
            .await
            .unwrap();
        assert!(out.contains("https://example.com/app"), "{out}");
        assert!(out.contains("App"), "{out}");
        assert!(
            out.contains("Hello\n\nworld"),
            "the blank runs are gone: {out:?}"
        );
    }

    #[tokio::test]
    async fn a_page_whose_text_is_longer_than_one_result_is_cut_and_says_how_much() {
        let body = "a".repeat(9000);
        let fake = Fake::start(
            true,
            vec![
                ("Page.enable", Value::Null),
                (
                    "Runtime.evaluate",
                    evaluated(json!({"ok": true, "url": "u", "title": "t", "body": body})),
                ),
            ],
        )
        .await;
        let out = tool(&fake.base, Verb::Read)
            .await
            .call(json!({}))
            .await
            .unwrap();
        assert!(out.len() <= 4096, "{} bytes is past the cap", out.len());
        assert!(out.contains("more byte(s)"), "{out}");
    }

    #[tokio::test]
    async fn a_screenshot_is_a_picture_on_the_result_and_reaches_the_store() {
        let encoded = crate::message::encode_base64(&png());
        let fake = Fake::start(
            true,
            vec![
                ("Page.enable", Value::Null),
                ("Page.captureScreenshot", json!({"data": encoded})),
                (
                    "Runtime.evaluate",
                    described("https://example.com/", "Home"),
                ),
            ],
        )
        .await;
        let store = tempfile::tempdir().unwrap();
        let shot = Browser::new(
            endpoint(&fake.base),
            Verb::Screenshot,
            4096,
            Some((store.path().to_path_buf(), u64::MAX)),
            false,
        );
        let registry = crate::tools::ToolRegistry::new(4096);
        let run = crate::tools::RunScope {
            session: "s1".to_string(),
            ..Default::default()
        };
        let out = shot
            .call_output(
                json!({}),
                &crate::tools::CallScope {
                    approver: &crate::tools::AllowAll,
                    run: &run,
                    registry: &registry,
                    call_id: None,
                    authority: Default::default(),
                },
            )
            .await
            .unwrap();
        assert_eq!(out.images.len(), 1, "a screenshot is a picture");
        assert_eq!(out.images[0].mime, "image/png");
        assert!(out.text.contains("Home"), "{}", out.text);
        // The same store every other picture goes through: one file, under the session.
        let kept = std::fs::read_dir(store.path().join("s1")).unwrap().count();
        assert_eq!(kept, 1, "the picture reached the attachments store");
        assert!(
            out.text.contains("stored at") || out.text.contains("original is at"),
            "the answer says where the file is: {}",
            out.text
        );
    }

    #[tokio::test]
    async fn a_browser_with_no_page_open_is_given_one() {
        let fake = Fake::start(
            false,
            vec![
                ("Page.enable", Value::Null),
                ("Page.navigate", json!({"frameId": "F1"})),
                ("Runtime.evaluate", described("about:blank", "")),
            ],
        )
        .await;
        internal_tool(&fake.base, Verb::Navigate)
            .await
            .call(json!({"url": "about:blank"}))
            .await
            .unwrap();
        let seen = fake.seen.lock().unwrap().clone();
        assert!(
            seen.contains(&"Target.createTarget".to_string()),
            "a browser with no tab gets one: {seen:?}"
        );
    }

    /// The endpoint a person proved reachable is the one every call speaks to, whatever host the
    /// browser thinks it has.
    #[test]
    fn the_socket_takes_its_host_from_the_config_and_its_path_from_the_browser() {
        let lan = endpoint("http://192.168.1.120:9222");
        assert_eq!(
            lan.socket("ws://127.0.0.1:9222/devtools/browser/abc"),
            "ws://192.168.1.120:9222/devtools/browser/abc"
        );
        let fronted = endpoint("https://browser.example.com");
        assert_eq!(
            fronted.socket("ws://127.0.0.1:9222/devtools/browser/abc?token=t"),
            "wss://browser.example.com/devtools/browser/abc?token=t"
        );
    }

    #[tokio::test]
    async fn a_probe_that_cannot_connect_names_the_address_it_tried() {
        // Nothing is listening: the port was bound and closed.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let why = probe(&BrowserConfig {
            url: base.clone(),
            token: String::new(),
            timeout_secs: 2,
            allow_local: false,
        })
        .await
        .expect_err("nothing answers there");
        assert!(why.contains(&base), "{why}");
    }

    /// `#2049`: `[browser] url` may carry a userinfo or a query token, and `reqwest`'s own Display
    /// repeats the address it was handed. A probe failure is read in a terminal and pasted into a
    /// bug report, so neither copy may survive with the credential in it.
    #[tokio::test]
    async fn a_probe_failure_never_prints_the_credential_in_the_configured_url() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let why = probe(&BrowserConfig {
            url: format!("http://user:hunter2@127.0.0.1:{port}/?token=sekrit"),
            token: String::new(),
            timeout_secs: 2,
            allow_local: false,
        })
        .await
        .expect_err("nothing answers there");
        assert!(!why.contains("hunter2"), "the password was printed: {why}");
        assert!(
            !why.contains("sekrit"),
            "the query token was printed: {why}"
        );
        assert!(
            why.contains(&format!("127.0.0.1:{port}")),
            "the address is still named so it can be acted on: {why}"
        );
    }

    #[test]
    fn an_empty_url_is_a_build_with_no_browser_tool() {
        let cfg = Config::default();
        let mut registry = crate::tools::ToolRegistry::new(4096);
        let mut problems = Vec::new();
        Browser::register(&mut registry, &cfg, None, &mut problems);
        assert!(
            registry.names().is_empty(),
            "no endpoint, no tool: {:?}",
            registry.names()
        );
        assert!(problems.is_empty(), "{problems:?}");
    }

    #[test]
    fn a_configured_endpoint_offers_exactly_the_five_verbs() {
        let mut cfg = Config::default();
        cfg.browser.url = "http://127.0.0.1:9222".to_string();
        let mut registry = crate::tools::ToolRegistry::new(4096);
        let mut problems = Vec::new();
        Browser::register(&mut registry, &cfg, None, &mut problems);
        assert!(problems.is_empty(), "{problems:?}");
        let names = registry.names();
        assert_eq!(names.len(), 5, "{names:?}");
        for name in NAMES {
            assert!(
                names.contains(&name.to_string()),
                "{name} missing: {names:?}"
            );
        }
    }

    #[test]
    fn a_url_that_is_not_http_is_a_problem_sentence_rather_than_a_silent_no_op() {
        let mut cfg = Config::default();
        cfg.browser.url = "file:///tmp/chrome".to_string();
        let mut registry = crate::tools::ToolRegistry::new(4096);
        let mut problems = Vec::new();
        Browser::register(&mut registry, &cfg, None, &mut problems);
        assert!(registry.names().is_empty(), "{:?}", registry.names());
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("http(s)"), "{problems:?}");
    }

    /// `#2178`: `[browser] url` may carry its token in a query (which is what `socket` exists to
    /// re-host), and concatenation put the API path *inside* the token's value, so CDP and
    /// camoufox probing and every command failed for that config.
    #[test]
    fn a_query_on_the_configured_url_survives_the_paths_built_from_it() {
        let tokenised = endpoint("https://browser.example.com?token=secret");
        assert_eq!(
            tokenised.http("/json/version"),
            "https://browser.example.com/json/version?token=secret"
        );
        assert_eq!(
            tokenised.socket("/devtools/browser/abc"),
            "wss://browser.example.com/devtools/browser/abc?token=secret"
        );
        // The browser's own query follows the configured one instead of replacing it.
        assert_eq!(
            tokenised.socket("ws://127.0.0.1:9222/devtools/browser/abc?ws=1"),
            "wss://browser.example.com/devtools/browser/abc?token=secret&ws=1"
        );
        // A base with a trailing slash and a path still joins to one URL.
        let slashed = endpoint("http://192.168.1.120:9222/?token=t");
        assert_eq!(
            slashed.http("/json/version"),
            "http://192.168.1.120:9222/json/version?token=t"
        );
    }

    /// A socket printed as a relative reference is joined onto the configured address (`#1757`)
    /// instead of being handed to the socket library as a schemeless string.
    #[test]
    fn a_relative_debugging_socket_is_re_hosted_on_the_configured_address() {
        let endpoint = endpoint("http://browser.internal:9222");
        assert_eq!(
            endpoint.socket("/devtools/browser/abc"),
            "ws://browser.internal:9222/devtools/browser/abc"
        );
        assert_eq!(
            endpoint.socket("ws://127.0.0.1:9222/devtools/browser/abc?token=t"),
            "ws://browser.internal:9222/devtools/browser/abc?token=t"
        );
    }

    /// `#2256`: a URL with an empty username and a password is one the parser accepts, and the HTTP
    /// probes carried it while the WebSocket address did not — so a CDP attach was unauthenticated
    /// on a config that had proved reachable.
    #[test]
    fn a_password_only_userinfo_survives_the_socket_address() {
        let secret = endpoint("http://:secret@browser.internal:9222");
        assert_eq!(
            secret.socket("ws://127.0.0.1:9222/devtools/browser/abc"),
            "ws://:secret@browser.internal:9222/devtools/browser/abc"
        );
        // Both addresses carry it, so a probe that succeeded and the handshake that follows
        // authenticate with the same credentials.
        assert_eq!(
            secret.http("/json/version"),
            "http://:secret@browser.internal:9222/json/version"
        );
    }

    /// The approval card says what would be typed (`#1758`): a length alone asks the person to
    /// approve a submission blind.
    #[test]
    fn the_type_card_shows_the_text_that_would_be_entered() {
        let card = Browser::new(
            endpoint("http://browser.internal:9222"),
            Verb::Type,
            4096,
            None,
            false,
        )
        .describe_call(&json!({"selector": "#q", "text": "hunter2", "submit": true}));
        assert!(card.contains("hunter2"), "{card}");
        assert!(card.contains("then submit"), "{card}");
        let shot = Browser::new(
            endpoint("http://browser.internal:9222"),
            Verb::Screenshot,
            4096,
            None,
            false,
        )
        .describe_call(&json!({"full_page": true}));
        assert!(shot.contains("whole page"), "{shot}");
    }

    /// A cut read includes its notice inside the budget, never past it (`#1756`).
    #[test]
    fn a_cut_read_stays_inside_its_byte_budget() {
        let ok = json!({"ok": true, "url": "u", "title": "", "body": "x".repeat(5000)});
        let out = render_read(Ok(ok), None, 200).expect("a body renders");
        assert!(
            out.len() <= 200,
            "{} bytes is past the budget: {out:?}",
            out.len()
        );
        assert!(out.contains("more byte(s)"), "{out}");
    }

    /// Events do not restart the clock: one deadline covers the whole exchange (`#1754`), so a
    /// page that only talks back times out instead of hanging the turn.
    #[tokio::test]
    async fn a_page_that_only_emits_events_times_out_instead_of_hanging() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                return;
            };
            while let Some(Ok(_)) = ws.next().await {
                // Never answer the command; keep the page "busy" instead.
                for _ in 0..200 {
                    let event = json!({"method": "Network.requestWillBeSent", "params": {}});
                    if ws.send(Message::Text(event.to_string())).await.is_err() {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        let (ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
            .await
            .expect("the fixture is a websocket");
        let mut session = Session {
            ws,
            next: 0,
            page: "S1".to_string(),
            timeout: Duration::from_millis(300),
        };
        let started = std::time::Instant::now();
        let err = session
            .call("Runtime.evaluate", json!({}), true)
            .await
            .expect_err("a page that never answers is a timeout");
        assert!(err.contains("no answer within"), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "one deadline, not one per frame: took {:?}",
            started.elapsed()
        );
    }

    /// `#1950`: the socket `attach` dials is re-hosted from the `webSocketDebuggerUrl` the browser
    /// printed, and a container may put its token in that URL's query. Every failure sentence in
    /// `Session::attach` prints the redacted address, as `Endpoint::send` already did.
    #[tokio::test]
    async fn a_socket_failure_prints_the_redacted_address_not_the_token() {
        // Port 1 refuses immediately, so the attach fails without a fixture at all.
        let endpoint = Endpoint {
            base: "http://127.0.0.1:1".to_string(),
            token: None,
            timeout: Duration::from_millis(500),
        };
        let version = json!({
            "webSocketDebuggerUrl": "ws://127.0.0.1:1/devtools/browser/abc?token=sekrit"
        });
        let why = match Session::attach(&endpoint, &version).await {
            Ok(_) => panic!("nothing listens on port 1"),
            Err(why) => why,
        };
        assert!(!why.contains("sekrit"), "the token was printed: {why}");
        assert!(
            why.contains("127.0.0.1:1/devtools/browser/abc"),
            "the address is still named so it can be acted on: {why}"
        );
    }

    /// `#2323`: `,` `;` `(` and `)` are legal in a URL's userinfo and query, so an address wrapped
    /// in them was cut inside itself — the half that came back no longer parsed, so it went out
    /// unredacted with the rest of the credential beside it. A multi-byte space before `://` was
    /// stepped over by one byte, which panics.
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

    /// `#2012`: the schema must not advertise the schemes `vet` refuses — a model reads the
    /// description, not the refusal, when it decides what to call.
    #[test]
    fn the_navigate_schema_names_only_the_schemes_vet_accepts() {
        let description = Verb::Navigate.parameters()["properties"]["url"]["description"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        assert_eq!(description, "The address to open: http or https");
    }

    #[tokio::test]
    async fn get_json_and_post_json_reject_oversized_responses() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf);
                let payload = format!("{{\"pad\":\"{}\"}}", "a".repeat(1024 * 1024 + 512));
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(payload.as_bytes());
            }
        });
        let ep = Endpoint {
            base: format!("http://{addr}"),
            token: None,
            timeout: Duration::from_secs(5),
        };
        let err_get = ep.get_json("/json/version").await.unwrap_err();
        assert!(err_get.contains("larger than"), "{err_get}");
        let err_post = ep.post_json("/tabs", &json!({})).await.unwrap_err();
        assert!(err_post.contains("larger than"), "{err_post}");
        let _ = handle.join();
    }
}
