//! The second transport: **camoufox**, a Firefox/Juggler browser behind its own HTTP API (`#1749`).
//!
//! `#1725` shipped the five verbs speaking CDP, which is Chrome's wire protocol and therefore what
//! `browserless`, a headless Chrome or an Electron app with `--remote-debugging-port` answers. The
//! browser this install actually runs is `camoufox-browser` — a Firefox build, driven with
//! `-juggler-pipe`, with no DevTools port to point at — so pointing `[browser] url` at it produced a
//! raw 404 HTML dump and no tools. Firefox's remote debugger is **not** CDP and never will be, so the
//! client learns the second protocol rather than the operator learning a proxy.
//!
//! Camoufox's protocol is HTTP + JSON, one endpoint per verb:
//!
//! | verb | request |
//! | --- | --- |
//! | `browser_navigate` | `POST /tabs/{tab}/navigate {userId, url}` |
//! | `browser_click` | `POST /tabs/{tab}/click {userId, selector}` |
//! | `browser_type` | `POST /tabs/{tab}/type {userId, selector, text, clear, submit}` |
//! | `browser_read` | `POST /tabs/{tab}/evaluate {userId, expression}` |
//! | `browser_screenshot` | `GET /tabs/{tab}/screenshot?userId=…&fullPage=…` |
//!
//! **Reads stay DOM reads.** camoufox also offers an accessibility snapshot with stable element
//! refs, which is richer than a CSS selector — but a model that learned `selector` on one backend
//! and `ref` on the other would be learning two dialects of one tool. So `read` and `describe` go
//! through `/evaluate` with the *same* scripts the CDP transport runs, and the difference that
//! remains is the transport, not the arguments. `click` and `type` use camoufox's own endpoints
//! because those are real Playwright input events, which is the whole point of the container.
//!
//! **Nothing is held between calls**, the rule the CDP transport already follows: each call finds
//! the open tab by asking `/tabs`, opens one when the container has none, and forgets it. What
//! persists is the page, because the browser keeps it.

use std::time::Duration;

use serde_json::{json, Value};

use super::{describe_text, finder, read_script, render_read, Endpoint, Session, DESCRIBE, SETTLE};

/// Whose tabs these are, and the tab group they sit in. Fixed rather than configured: the address
/// already says which browser, and a `userId` in the config would be a second way to point one
/// install at one container. It is what makes a `navigate` followed by a `read` see the same page.
const USER: &str = "eclipse";
const SESSION: &str = "eclipse";

/// How long the first call waits for a container whose browser is stopped to finish starting.
const START_BUDGET: Duration = Duration::from_secs(20);
const START_STEP: Duration = Duration::from_millis(250);

/// One camoufox container, and the tab this call is talking to.
pub struct Camofox {
    endpoint: Endpoint,
    tab: String,
}

/// `GET /health`, or a sentence saying the endpoint is not a camoufox container.
pub async fn health(endpoint: &Endpoint) -> Result<Value, String> {
    endpoint.get_json("/health").await
}

/// Whether an answer to `/health` is camoufox's.
pub fn is_camoufox(health: &Value) -> bool {
    health.get("engine").and_then(Value::as_str) == Some("camoufox")
}

impl Camofox {
    /// A container that has a browser running and a tab open.
    ///
    /// A stopped browser is started here rather than reported: `/start` is the container's own
    /// answer to "I want to use this", the call is already an explicit request to drive a browser,
    /// and a tool whose first answer is "run `curl -X POST /start`" sends a model looking for a
    /// shell it does not have. `probe` (the static check `config check` dials) never starts
    /// anything.
    pub async fn open(endpoint: &Endpoint) -> Result<Self, String> {
        let answer = health(endpoint).await?;
        if !is_camoufox(&answer) {
            return Err(format!(
                "`/health` at {} answered without `engine: camoufox`",
                crate::http::shown(&endpoint.base)
            ));
        }
        if answer.get("browserRunning").and_then(Value::as_bool) != Some(true) {
            endpoint.post_json("/start", &json!({})).await?;
            let deadline = tokio::time::Instant::now() + START_BUDGET;
            loop {
                let running = health(endpoint)
                    .await
                    .ok()
                    .and_then(|h| h.get("browserRunning").and_then(Value::as_bool))
                    .unwrap_or(false);
                if running {
                    break;
                }
                if tokio::time::Instant::now() >= deadline {
                    return Err(format!(
                        "camoufox at {} accepted `/start` but its browser was still not running \
                         after {} s",
                        crate::http::shown(&endpoint.base),
                        START_BUDGET.as_secs()
                    ));
                }
                tokio::time::sleep(START_STEP).await;
            }
        }
        let tab = Self::find_or_open(endpoint).await?;
        Ok(Self {
            endpoint: endpoint.clone(),
            tab,
        })
    }

    /// The tab this install drives, opening one when the container has none.
    async fn find_or_open(endpoint: &Endpoint) -> Result<String, String> {
        // A failed list is *said*, not read as "no tabs" (`#1760`): swallowing it made every
        // transient error look like an empty container and open a duplicate tab on top of the
        // context the caller was already holding.
        let list = endpoint.get_json(&format!("/tabs?userId={USER}")).await?;
        let tabs = list
            .get("tabs")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        // Only a tab this install owns (`#1761`): falling back to `tabs.first()` attached to
        // whatever another user or session left open and drove their page.
        let mine = tabs
            .iter()
            .find(|tab| tab.get("listItemId").and_then(Value::as_str) == Some(SESSION));
        if let Some(tab) = mine {
            if let Some(id) = tab.get("tabId").and_then(Value::as_str) {
                return Ok(id.to_string());
            }
        }
        // No `url`: a tab opened without one is `about:blank`, and naming `about:blank` itself is
        // refused (`Blocked URL scheme: about: (only http/https allowed)`) — a container that
        // guards against `javascript:` and `file:` reads the default as a scheme too.
        let created = endpoint
            .post_json("/tabs", &json!({"userId": USER, "sessionKey": SESSION}))
            .await?;
        created
            .get("tabId")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| "the camoufox container would not open a tab".to_string())
    }

    async fn at(&self, verb: &str) -> String {
        format!("/tabs/{}/{verb}", self.tab)
    }

    /// One `POST` that must answer `ok`, with the container's own error kept when it does not.
    async fn post(&self, verb: &str, body: Value) -> Result<Value, String> {
        let answer = self.endpoint.post_json(&self.at(verb).await, &body).await?;
        // `#1759`: camoufox states a refusal as an HTTP **200** with `{"ok": false, "error": …}`, so
        // the status line is not the answer — this field is. Handing it back unchecked made a
        // refused `click` read as a press and a refused `type` as a filled field.
        if answer.get("ok").and_then(Value::as_bool) == Some(false) {
            let said = answer
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("the container refused it");
            return Err(format!("the container refused `{verb}`: {said}"));
        }
        Ok(answer)
    }

    /// One expression, by value, through `/evaluate` — which is a DOM evaluate in a real Firefox,
    /// so the same scripts the CDP transport runs answer the same way.
    async fn evaluate(&self, expression: &str) -> Result<Value, String> {
        let answer = self
            .post(
                "evaluate",
                json!({"userId": USER, "expression": expression}),
            )
            .await?;
        if answer.get("ok").and_then(Value::as_bool) == Some(false) {
            let why = answer
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("the page raised an error");
            return Err(why.to_string());
        }
        Ok(answer.get("result").cloned().unwrap_or(Value::Null))
    }

    async fn describe(&self) -> Result<String, String> {
        let mut last = String::new();
        for attempt in 0..super::DESCRIBE_ATTEMPTS {
            if attempt > 0 {
                tokio::time::sleep(SETTLE).await;
            }
            match self.evaluate(DESCRIBE).await {
                Ok(value) => match describe_text(&value) {
                    Some(said) => return Ok(said),
                    None => last = "the page said nothing about itself".to_string(),
                },
                Err(why) => last = why,
            }
        }
        Err(format!("the page would not describe itself: {last}"))
    }

    /// The `{ok, tag, label}` an element probe answers, in the shared shape [`Session::element`]
    /// turns into a sentence — so a selector that matches nothing reads the same on both backends.
    fn element(result: Result<Value, String>, selector: &str) -> Result<Value, String> {
        Session::element(result, selector)
    }

    pub async fn navigate(&self, url: &str) -> Result<String, String> {
        let answer = self
            .post("navigate", json!({"userId": USER, "url": url}))
            .await?;
        // `#1759`: `post` now answers a refused verb itself, so the only failure left here is a
        // navigation the container made and the page then refused to load.
        if answer.get("navigationOk").and_then(Value::as_bool) == Some(false) {
            return Err(format!(
                "{url} did not load: HTTP {}",
                answer
                    .get("httpStatus")
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| "error".to_string())
            ));
        }
        Ok(self
            .describe()
            .await
            .unwrap_or_else(|why| format!("{url} (the page did not describe itself: {why})")))
    }

    pub async fn click(&self, selector: &str) -> Result<(String, String, String), String> {
        // The same probe the CDP transport runs as a script: what is about to be pressed, named the
        // way the answer prints it. `finder` escapes the selector into the literal.
        let probe =
            "el.scrollIntoView({block: 'center'});\n  const label = String(el.innerText ?? \
                     el.value ?? el.getAttribute('aria-label') ?? '').trim().slice(0, 80);\n  \
                     return {ok: true, tag: el.tagName.toLowerCase(), label: label};";
        let found = Self::element(self.evaluate(&finder(selector, probe)).await, selector)?;
        self.post("click", json!({"userId": USER, "selector": selector}))
            .await?;
        tokio::time::sleep(SETTLE).await;
        let now = self
            .describe()
            .await
            .unwrap_or_else(|why| format!("the page did not describe itself: {why}"));
        Ok((
            found
                .get("tag")
                .and_then(Value::as_str)
                .unwrap_or("element")
                .to_string(),
            found
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            now,
        ))
    }

    pub async fn type_text(
        &self,
        selector: &str,
        text: &str,
        submit: bool,
    ) -> Result<(String, Option<String>, String), String> {
        let found = Self::element(
            self.evaluate(&finder(
                selector,
                "return {ok: true, tag: el.tagName.toLowerCase()};",
            ))
            .await,
            selector,
        )?;
        self.post(
            "type",
            json!({"userId": USER, "selector": selector, "text": text, "clear": true, "submit": submit}),
        )
        .await?;
        let tag = found
            .get("tag")
            .and_then(Value::as_str)
            .unwrap_or("element")
            .to_string();
        if !submit {
            return Ok((tag, None, String::new()));
        }
        tokio::time::sleep(SETTLE).await;
        let now = self
            .describe()
            .await
            .unwrap_or_else(|why| format!("the page did not describe itself: {why}"));
        Ok((tag, Some("Enter".to_string()), now))
    }

    pub async fn read(
        &self,
        selector: Option<&str>,
        html: bool,
        max_bytes: usize,
    ) -> Result<String, String> {
        let value = self.evaluate(&read_script(selector, html, max_bytes)).await;
        render_read(value, selector, max_bytes)
    }

    pub async fn screenshot(&self, full: bool) -> Result<(Vec<u8>, String), String> {
        let path = self.at("screenshot").await;
        let (kind, body) = self
            .endpoint
            .get_bytes(
                &format!("{path}?userId={USER}&fullPage={full}"),
                // `#2121`: the body is refused past this much, so the cap has to hold the larger of
                // the two shapes — a JSON answer carries the same picture base64-encoded, which is
                // a third longer, plus the envelope.
                crate::message::MAX_PICTURE_BYTES / 3 * 4 + 4096,
            )
            .await?;
        // A PNG comes back as the body itself (`image/png`); a container configured to answer JSON
        // wraps the same bytes in `{screenshot: {data, mimeType}}`. Both are one picture.
        let bytes = if kind.contains("json") {
            let value: Value = serde_json::from_slice(&body)
                .map_err(|e| format!("the screenshot answer is not JSON: {e}"))?;
            let encoded = value
                .get("screenshot")
                .and_then(|shot| shot.get("data"))
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    "the browser took no screenshot and said nothing about why".to_string()
                })?;
            crate::message::decode_base64(encoded)
                .ok_or_else(|| "the screenshot the browser sent is not base64".to_string())?
        } else {
            body
        };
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

#[cfg(test)]
mod tests {
    use super::super::{Browser, Verb};
    use super::*;
    use crate::tools::Tool;
    use std::sync::{Arc, Mutex};

    /// What a scripted route answers.
    struct Reply {
        status: u16,
        kind: &'static str,
        body: Vec<u8>,
    }

    fn json(status: u16, value: Value) -> Reply {
        Reply {
            status,
            kind: "application/json; charset=utf-8",
            body: value.to_string().into_bytes(),
        }
    }

    fn text(status: u16, body: &str) -> Reply {
        Reply {
            status,
            kind: "text/plain; charset=utf-8",
            body: body.as_bytes().to_vec(),
        }
    }

    type Route = Arc<dyn Fn(&str, &str) -> Reply + Send + Sync>;

    /// A stand-in camoufox container: one request per connection, answered by the route table, with
    /// every request recorded — the same shape as the CDP `Fake` in the parent module, because the
    /// only honest way to prove five verbs without a Firefox on the gate box is to answer like one.
    struct Server {
        base: String,
        seen: Arc<Mutex<Vec<String>>>,
    }

    impl Server {
        async fn start(route: Route) -> Server {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let seen: Arc<Mutex<Vec<String>>> = Default::default();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let recorded = seen.clone();
            tokio::spawn(async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        return;
                    };
                    let route = route.clone();
                    let seen = recorded.clone();
                    tokio::spawn(async move {
                        let mut buffer = Vec::new();
                        let mut chunk = [0u8; 4096];
                        let (head_len, _body_len) = loop {
                            match stream.read(&mut chunk).await {
                                Ok(0) | Err(_) => return,
                                Ok(n) => buffer.extend_from_slice(&chunk[..n]),
                            }
                            if let Some(at) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                                let head = String::from_utf8_lossy(&buffer[..at]).to_string();
                                let len = head
                                    .lines()
                                    .find_map(|line| {
                                        line.to_ascii_lowercase()
                                            .strip_prefix("content-length:")
                                            .map(|value| value.trim().parse::<usize>().unwrap_or(0))
                                    })
                                    .unwrap_or(0);
                                if buffer.len() >= at + 4 + len {
                                    break (at, len);
                                }
                            }
                        };
                        let head = String::from_utf8_lossy(&buffer[..head_len]).to_string();
                        let mut first = head.lines().next().unwrap_or("").split(' ');
                        let method = first.next().unwrap_or("").to_string();
                        let path = first.next().unwrap_or("").to_string();
                        seen.lock().unwrap().push(format!("{method} {path}"));
                        let answer = route(&method, &path);
                        let head = format!(
                            "HTTP/1.1 {} X\r\nContent-Type: {}\r\nContent-Length: {}\r\n\
                             Connection: close\r\n\r\n",
                            answer.status,
                            answer.kind,
                            answer.body.len()
                        );
                        let _ = stream.write_all(head.as_bytes()).await;
                        let _ = stream.write_all(&answer.body).await;
                        let _ = stream.flush().await;
                    });
                }
            });
            Server { base, seen }
        }

        fn asked(&self) -> Vec<String> {
            self.seen.lock().unwrap().clone()
        }
    }

    fn tool(base: &str, verb: Verb) -> Browser {
        Browser::new(
            super::super::Endpoint::from_config(&crate::config::BrowserConfig {
                url: base.to_string(),
                token: String::new(),
                timeout_secs: 5,
                allow_local: false,
            })
            .unwrap(),
            verb,
            4096,
            None,
            false,
        )
    }

    /// The routes every test needs: no DevTools port (so the driver picks the second transport), a
    /// healthy container, and one tab that is ours.
    fn container(inner: Route) -> Route {
        Arc::new(move |method: &str, path: &str| match (method, path) {
            ("GET", "/json/version") => text(404, "Cannot GET /json/version"),
            ("GET", p) if p.starts_with("/health") => json(
                200,
                json!({"ok": true, "engine": "camoufox", "browserConnected": true, "browserRunning": true}),
            ),
            ("GET", p) if p.starts_with("/tabs?") => json(
                200,
                json!({"running": true, "tabs": [
                    {"tabId": "T1", "url": "about:blank", "listItemId": "eclipse"}
                ]}),
            ),
            _ => inner(method, path),
        })
    }

    fn described(url: &str, title: &str) -> Reply {
        json(
            200,
            json!({"ok": true, "result": json!({"url": url, "title": title}).to_string()}),
        )
    }

    #[tokio::test]
    async fn a_camoufox_container_drives_a_navigation_over_its_own_http_api() {
        let server = Server::start(container(Arc::new(|method, path| match (method, path) {
            ("POST", "/tabs/T1/navigate") => json(
                200,
                json!({"ok": true, "tabId": "T1", "url": "https://example.com/",
                       "httpStatus": 200, "navigationOk": true}),
            ),
            ("POST", "/tabs/T1/evaluate") => described("https://example.com/", "Example Domain"),
            _ => json(404, json!({"error": "no such route"})),
        })))
        .await;
        let out = tool(&server.base, Verb::Navigate)
            .call(json!({"url": "https://example.com"}))
            .await
            .unwrap();
        assert!(out.contains("https://example.com/"), "{out}");
        assert!(out.contains("Example Domain"), "the title is named: {out}");
        let asked = server.asked();
        assert!(
            asked.contains(&"POST /tabs/T1/navigate".to_string()),
            "{asked:?}"
        );
    }

    #[tokio::test]
    async fn a_click_reports_the_element_it_pressed_and_the_page_after_it_moved() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let asked = Arc::new(AtomicUsize::new(0));
        let counter = asked.clone();
        let server = Server::start(container(Arc::new(move |method, path| match (method, path) {
            // The first evaluate is the element probe (what is about to be pressed); the second is
            // the description of where the page is afterwards — the same order the CDP transport
            // runs, so one test covers both backends' answer shape.
            ("POST", "/tabs/T1/evaluate") => {
                let seen = counter.fetch_add(1, Ordering::SeqCst);
                if seen == 0 {
                    json(
                        200,
                        json!({"ok": true, "result": json!({"ok": true, "tag": "button", "label": "Sign in"})}),
                    )
                } else {
                    described("https://example.com/feed", "Feed")
                }
            }
            ("POST", "/tabs/T1/click") => json(200, json!({"ok": true, "refsAvailable": true})),
            _ => json(404, json!({"error": "no such route"})),
        })))
        .await;
        let out = tool(&server.base, Verb::Click)
            .call(json!({"selector": "#go"}))
            .await
            .unwrap();
        assert!(out.contains("clicked <button> \"#go\""), "{out}");
        assert!(out.contains("Sign in"), "what it pressed is named: {out}");
        assert!(out.contains("https://example.com/feed"), "{out}");
        assert!(
            server.asked().contains(&"POST /tabs/T1/click".to_string()),
            "{:?}",
            server.asked()
        );
    }

    #[tokio::test]
    async fn a_typed_field_is_filled_by_the_container_and_says_nothing_was_submitted() {
        let server = Server::start(container(Arc::new(|method, path| match (method, path) {
            ("POST", "/tabs/T1/evaluate") => json(
                200,
                json!({"ok": true, "result": json!({"ok": true, "tag": "input"})}),
            ),
            ("POST", "/tabs/T1/type") => json(200, json!({"ok": true})),
            _ => json(404, json!({"error": "no such route"})),
        })))
        .await;
        let out = tool(&server.base, Verb::Type)
            .call(json!({"selector": "#q", "text": "hello"}))
            .await
            .unwrap();
        assert!(
            out.contains("typed 5 character(s) into <input> \"#q\""),
            "{out}"
        );
        assert!(out.contains("nothing was submitted"), "{out}");
        assert!(
            server.asked().contains(&"POST /tabs/T1/type".to_string()),
            "{:?}",
            server.asked()
        );
    }

    #[tokio::test]
    async fn a_container_with_no_tab_open_is_given_one() {
        let server = Server::start(Arc::new(|method: &str, path: &str| match (method, path) {
            ("GET", "/json/version") => text(404, "Cannot GET /json/version"),
            ("GET", p) if p.starts_with("/health") => json(
                200,
                json!({"ok": true, "engine": "camoufox", "browserRunning": true}),
            ),
            ("GET", p) if p.starts_with("/tabs?") => json(200, json!({"running": true, "tabs": []})),
            ("POST", "/tabs") => json(200, json!({"tabId": "T9", "url": "about:blank"})),
            ("POST", "/tabs/T9/navigate") => json(
                200,
                json!({"ok": true, "tabId": "T9", "url": "https://example.com/", "navigationOk": true}),
            ),
            ("POST", "/tabs/T9/evaluate") => described("https://example.com/", "Example Domain"),
            _ => json(404, json!({"error": "no such route"})),
        }))
        .await;
        let out = tool(&server.base, Verb::Navigate)
            .call(json!({"url": "https://example.com"}))
            .await
            .unwrap();
        assert!(out.contains("Example Domain"), "{out}");
        assert!(
            server.asked().contains(&"POST /tabs".to_string()),
            "{:?}",
            server.asked()
        );
    }

    #[tokio::test]
    async fn a_stopped_browser_is_started_before_the_first_verb() {
        let started = Arc::new(Mutex::new(false));
        let flag = started.clone();
        let server = Server::start(Arc::new(move |method: &str, path: &str| {
            match (method, path) {
                ("GET", "/json/version") => text(404, "Cannot GET /json/version"),
                ("GET", p) if p.starts_with("/health") => {
                    let running = *flag.lock().unwrap();
                    json(
                        200,
                        json!({"ok": true, "engine": "camoufox", "browserRunning": running}),
                    )
                }
                ("POST", "/start") => {
                    *flag.lock().unwrap() = true;
                    json(200, json!({"ok": true, "profile": "camoufox"}))
                }
                ("GET", p) if p.starts_with("/tabs?") => json(
                    200,
                    json!({"running": true, "tabs": [{"tabId": "T1", "listItemId": "eclipse"}]}),
                ),
                ("GET", p) if p.starts_with("/tabs/T1/screenshot") => Reply {
                    status: 200,
                    kind: "image/png",
                    body: png(),
                },
                _ => json(404, json!({"error": "no such route"})),
            }
        }))
        .await;
        let registry = crate::tools::ToolRegistry::new(4096);
        let run = crate::tools::RunScope {
            session: "s1".to_string(),
            ..Default::default()
        };
        let out = tool(&server.base, Verb::Screenshot)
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
        assert!(out.text.starts_with("screenshot of"), "{}", out.text);
        assert_eq!(out.images.len(), 1, "a screenshot is a picture");
        assert_eq!(out.images[0].mime, "image/png");
        let asked = server.asked();
        assert!(asked.contains(&"POST /start".to_string()), "{asked:?}");
        assert!(
            asked
                .iter()
                .any(|line| line.starts_with("GET /tabs/T1/screenshot")),
            "{asked:?}"
        );
    }

    /// `#2121`: a screenshot body is read against a cap instead of being buffered whole, so an
    /// answer one byte over the picture limit is refused by name — and nothing past the cap is
    /// kept on the heap while it is refused.
    #[tokio::test]
    async fn a_screenshot_over_the_picture_cap_is_refused_by_name() {
        let cap = crate::message::MAX_PICTURE_BYTES / 3 * 4 + 4096;
        let over = cap + 1;
        let server = Server::start(container(Arc::new(move |method, path| {
            match (method, path) {
                ("GET", p) if p.starts_with("/tabs/T1/screenshot") => Reply {
                    status: 200,
                    kind: "image/png",
                    body: vec![0x89; over],
                },
                _ => json(404, json!({"error": "no such route"})),
            }
        })))
        .await;
        let why = tool(&server.base, Verb::Screenshot)
            .call(json!({}))
            .await
            .expect_err("the body is past the picture cap");
        let why = why.to_string();
        assert!(
            why.contains("larger than") && why.contains(&cap.to_string()),
            "the cap is named rather than a byte count of what arrived: {why}"
        );
    }

    #[tokio::test]
    async fn a_read_is_the_page_text_and_its_address_not_a_json_body() {
        let server = Server::start(container(Arc::new(|method, path| match (method, path) {
            // The answer is the object itself, not a string of it: `/evaluate` serialises the
            // expression's value, and a script that returns an object comes back as one.
            ("POST", "/tabs/T1/evaluate") => json(
                200,
                json!({"ok": true, "result": {
                    "ok": true, "url": "https://example.com/", "title": "Example Domain",
                    "body": "Example Domain\n\nThis domain is for use in documentation."
                }}),
            ),
            _ => json(404, json!({"error": "no such route"})),
        })))
        .await;
        let out = tool(&server.base, Verb::Read)
            .call(json!({}))
            .await
            .unwrap();
        assert!(out.contains("https://example.com/"), "{out}");
        assert!(
            out.contains("This domain is for use in documentation."),
            "{out}"
        );
        assert!(
            !out.contains("\"body\""),
            "the answer was parsed, not printed: {out}"
        );
    }

    #[tokio::test]
    async fn an_endpoint_that_answers_neither_protocol_is_one_sentence_naming_both() {
        let server = Server::start(Arc::new(|_: &str, _: &str| text(404, "Cannot GET"))).await;
        let said = super::super::probe(&crate::config::BrowserConfig {
            url: server.base.clone(),
            token: String::new(),
            timeout_secs: 5,
            allow_local: false,
        })
        .await
        .unwrap_err();
        assert!(said.contains("/json/version"), "{said}");
        assert!(said.contains("/health"), "{said}");
        assert!(said.contains("camoufox"), "{said}");
        assert!(said.len() < 400, "one sentence, not a dump: {said}");
    }

    #[tokio::test]
    async fn the_probe_names_the_camoufox_container_it_found() {
        let server = Server::start(container(Arc::new(|_, _| text(404, "nope")))).await;
        let said = super::super::probe(&crate::config::BrowserConfig {
            url: server.base.clone(),
            token: String::new(),
            timeout_secs: 5,
            allow_local: false,
        })
        .await
        .unwrap();
        assert!(said.contains("camoufox"), "{said}");
        assert!(said.contains(&server.base), "{said}");
    }

    /// `#1759`: camoufox states a refusal as HTTP **200** with `{"ok": false, "error": …}`, so the
    /// status line says nothing and `post` — the sentence in its own doc comment says the container's
    /// error is kept — handed the refusal back as if it were done. `navigate` and `evaluate` check
    /// `ok` themselves, which is why only the two verbs that do not reported a press nobody made.
    #[tokio::test]
    async fn a_refused_click_is_not_reported_as_a_click() {
        let server = Server::start(container(Arc::new(|method, path| {
            let refused = || json(200, json!({"ok": false, "error": "element not clickable"}));
            match (method, path) {
                // The probe that runs before the press is a page script, not the verb: it answers.
                ("POST", "/tabs/T1/evaluate") => json(
                    200,
                    json!({"ok": true, "result": json!({"ok": true, "tag": "button", "label": "Sign in"})}),
                ),
                ("POST", "/tabs/T1/click") => refused(),
                ("POST", "/tabs/T1/type") => refused(),
                _ => json(404, json!({"error": "no such route"})),
            }
        })))
        .await;

        let refused = tool(&server.base, Verb::Click)
            .call(json!({"selector": "#go"}))
            .await
            .expect_err("a click the container refused is not a click");
        let said = format!("{refused:?}");
        assert!(
            said.contains("element not clickable"),
            "the container's own sentence is what a caller needs: {said}"
        );
        assert!(
            !said.contains("clicked"),
            "a refusal was reported as a press: {said}"
        );

        let refused = tool(&server.base, Verb::Type)
            .call(json!({"selector": "#q", "text": "hello"}))
            .await
            .expect_err("a typing the container refused is not typing");
        let said = format!("{refused:?}");
        assert!(said.contains("element not clickable"), "{said}");
        assert!(
            !said.contains("typed"),
            "a refusal was reported as typing: {said}"
        );
    }

    /// The one test here that is not a fake: a real container, named by `ECLIPSE_LIVE_BROWSER`.
    ///
    /// Ignored because the gate box runs no Firefox, and the fakes above exist so it never has to.
    /// Run it by hand after touching the transport, against a container that is actually up:
    /// `ECLIPSE_LIVE_BROWSER=http://127.0.0.1:9377 cargo test -p eclipse-core --lib live_
    /// -- --ignored --nocapture`
    #[tokio::test]
    #[ignore = "live: set ECLIPSE_LIVE_BROWSER to a camoufox container's HTTP API"]
    async fn live_a_camoufox_container_answers_four_of_the_five_verbs() {
        let Ok(url) = std::env::var("ECLIPSE_LIVE_BROWSER") else {
            return;
        };
        let cfg = crate::config::BrowserConfig {
            url,
            token: String::new(),
            timeout_secs: 60,
            allow_local: false,
        };
        let said = super::super::probe(&cfg)
            .await
            .expect("the container answers");
        assert!(said.contains("camoufox"), "{said}");

        let base = cfg.url.clone();
        let out = tool(&base, Verb::Navigate)
            .call(json!({"url": "https://example.com"}))
            .await
            .expect("a navigation is driven");
        assert!(out.contains("example.com"), "{out}");

        let out = tool(&base, Verb::Read)
            .call(json!({}))
            .await
            .expect("a read is answered");
        assert!(out.contains("Example Domain"), "{out}");

        let shot = tool(&base, Verb::Screenshot)
            .call(json!({}))
            .await
            .expect("a screenshot is taken");
        assert!(shot.contains("screenshot of"), "{shot}");

        // A selector that matches nothing is the shared sentence, not a container dump: the probe
        // runs on the page itself, so this verb never reaches `/click`.
        let refused = tool(&base, Verb::Click)
            .call(json!({"selector": "#nothing-here"}))
            .await
            .expect_err("a selector that matches nothing is an error");
        let said = format!("{refused:?}");
        assert!(said.contains("#nothing-here"), "{said}");
        assert!(said.contains("nothing on the page matches"), "{said}");
    }

    fn png() -> Vec<u8> {
        crate::message::decode_base64(
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==",
        )
        .expect("the fixture is base64")
    }
}
