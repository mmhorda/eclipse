//! The one place an unauthenticated HTTP `GET` leaves this process.
//!
//! Model calls have their own client in `provider`; everything else that reads a URL goes
//! through [`get`]: the `fetch` tool, and the update notice (`update`). Having one function
//! means one SSRF policy, one rule about redirects, and one thing to read when asking "what
//! does this tool send to the network?".

use crate::netguard;
use std::time::Duration;

/// Which hosts a request may reach.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reach {
    /// Public hosts only: no IP literals, no `localhost`, every resolved address public.
    /// For anything a *model* can choose, which is what makes an internal address a hazard.
    Public,
    /// Any host. For a URL the *user* wrote into their own config: pointing the update
    /// notice at a mirror on the LAN is their call, not a model's.
    Anywhere,
}

/// Why a `GET` never produced a response (`#779`).
///
/// The distinction a reader needs is *timeout* versus everything else: a refused connection, an
/// unknown host and a bad certificate all mean "the address is wrong or nothing is there", and
/// calling them "did not answer within 20 s" sends a person to the timeout setting instead.
/// `reqwest` knows which it was; this keeps that fact instead of flattening it into a string.
#[derive(Debug, Clone)]
pub struct HttpError {
    detail: String,
    timeout: bool,
}

impl HttpError {
    /// Whether the request ran out of time rather than failing outright.
    pub fn timed_out(&self) -> bool {
        self.timeout
    }
}

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}

impl From<String> for HttpError {
    fn from(detail: String) -> Self {
        Self {
            detail,
            timeout: false,
        }
    }
}

impl From<reqwest::Error> for HttpError {
    fn from(e: reqwest::Error) -> Self {
        Self {
            detail: e.to_string(),
            timeout: e.is_timeout(),
        }
    }
}

/// Send one `GET` and return the response head and body reader. Redirects are not followed:
/// whoever approved or configured this URL did not approve its redirect target.
///
/// Errors are plain sentences naming the host or the cause.
pub async fn get(
    url: &reqwest::Url,
    timeout: Duration,
    reach: Reach,
    headers: &[(&str, &str)],
) -> Result<reqwest::Response, HttpError> {
    request(reqwest::Method::GET, url, timeout, reach, headers, None).await
}

/// Send one request — `GET`, or any method with a body — under the same policy [`get`] states:
/// no redirects followed, and [`Reach::Public`] names pinned to the addresses that were vetted.
///
/// The extra method exists for one caller: a browsing container that answers over HTTP rather than
/// a websocket socket speaks `POST` for every verb (`tools_browser::camofox`). It is here, not
/// beside that caller, so that "where does this process send bytes" stays one function.
pub async fn request(
    method: reqwest::Method,
    url: &reqwest::Url,
    timeout: Duration,
    reach: Reach,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
) -> Result<reqwest::Response, HttpError> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(HttpError::from("only http(s) URLs are allowed".to_string()));
    }
    let mut builder = reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none());
    if reach == Reach::Public {
        // The vetted addresses are pinned so a second, different DNS answer cannot swap an
        // internal address in after the check.
        let host = netguard::check_url_host(url)?;
        let port = url.port_or_known_default().unwrap_or(80);
        let addrs = netguard::resolve_public(&host, port, timeout).await?;
        builder = builder.resolve_to_addrs(&host, &addrs);
        // A resolver override is keyed by the host reqwest is about to look up, which is the
        // string in the URL — and `check_url_host` trims a trailing dot, so `example.com.` was
        // vetted under one name and pinned under another. Pin both (`#422`).
        if let Some(named) = url.host_str() {
            if named != host {
                builder = builder.resolve_to_addrs(named, &addrs);
            }
        }
        // A proxy decides where the bytes go; vetting a name locally says nothing about it.
        builder = builder.no_proxy();
    }
    let client = builder.build()?;
    let mut request = client.request(method, url.clone());
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    if let Some(body) = body {
        request = request.body(body.to_vec());
    }
    Ok(request.send().await?)
}

/// The most hops a release download may take. GitHub answers a release asset URL with a `302` to
/// a signed CDN address by design, so one hop is normal; five is the limit this followed before.
const MAX_HOPS: usize = 5;

/// Why a `download` hop must not be made, or `Ok(())` when it may (`#1424`).
///
/// The URL the caller passed is the one the release document published — or the mirror its owner
/// configured — and which host that is, is the caller's business, the same way [`Reach::Anywhere`]
/// is. Every URL *after* it is chosen by that server, so each hop is vetted like an address a
/// model picked: `http(s)` only, no `https`→`http` downgrade, and no loopback, LAN or link-local
/// host. Without this a release document (or a `302 Location` on a mirror) can aim the request at
/// `http://169.254.169.254/…`, and the SHA256 only refuses the *content* — after the request has
/// been made, which is too late for an endpoint with a side effect on `GET`.
fn check_hop(start: &reqwest::Url, next: &reqwest::Url) -> Result<(), String> {
    if !matches!(next.scheme(), "http" | "https") {
        return Err(format!(
            "refused a redirect to {next}: only http(s) is followed"
        ));
    }
    if start.scheme() == "https" && next.scheme() == "http" {
        return Err(format!(
            "refused a redirect from https to {next}: a downgrade to plain http"
        ));
    }
    netguard::check_url_host(next).map(|_| ())
}

/// The hop a redirect names, vetted against the hop it leaves (`#1424`, `#1548`).
///
/// The reference is the URL *this* answer came from, and taking it as an argument rather than
/// closing over the caller's URL is the fix: `check_hop(&start, &next)` compared every hop in a
/// chain with the first one, so `http → https → http` looked like an `http → http` hop and the
/// downgrade was allowed through.
fn next_hop(current: &reqwest::Url, location: &str) -> Result<reqwest::Url, String> {
    let next = current
        .join(location)
        .map_err(|e| format!("{current} redirected to {location:?}, which is not a URL: {e}"))?;
    check_hop(current, &next)?;
    Ok(next)
}

/// A client for one vetted hop: the name is resolved and the addresses are pinned here, so a
/// second DNS answer cannot swap an internal address in after the check — the rule [`get`] uses.
async fn hop_client(url: &reqwest::Url, timeout: Duration) -> Result<reqwest::Client, String> {
    let host = netguard::check_url_host(url)?;
    let port = url.port_or_known_default().unwrap_or(80);
    let addrs = netguard::resolve_public(&host, port, timeout).await?;
    let mut builder = reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .resolve_to_addrs(&host, &addrs)
        .no_proxy();
    // A resolver override is keyed by the string in the URL, and `check_url_host` trims a
    // trailing dot, so both spellings are pinned (`#422`).
    if let Some(named) = url.host_str() {
        if named != host {
            builder = builder.resolve_to_addrs(named, &addrs);
        }
    }
    builder.build().map_err(|e| e.to_string())
}

/// Stream one `GET` into a file, refusing anything over `cap` bytes.
///
/// This is the only request here that follows redirects, and the reason is narrow: a release
/// asset URL on GitHub answers `302` to a signed CDN address by design, so refusing the hop
/// would refuse every download. What vouches for the *bytes* is not the host that served them —
/// it is the SHA256 the release published, checked after this returns — but the hop itself still
/// has to be an address somebody would have approved, so every one is vetted and pinned.
pub async fn download(
    raw: &str,
    timeout: Duration,
    cap: u64,
    path: &std::path::Path,
) -> Result<u64, String> {
    use tokio::io::AsyncWriteExt;
    let start = reqwest::Url::parse(raw).map_err(|e| format!("{raw:?}: {e}"))?;
    if !matches!(start.scheme(), "http" | "https") {
        return Err("only http(s) URLs are allowed".into());
    }
    let user_agent = format!("eclipse/{}", env!("CARGO_PKG_VERSION"));
    // Followed by hand rather than by reqwest's policy, because a hop has to be vetted *before* it
    // is requested and a redirect policy cannot resolve a name to see where it points (`#1424`).
    let mut url = start.clone();
    let mut answer = None;
    for hop in 0..=MAX_HOPS {
        let client = if hop == 0 {
            reqwest::Client::builder()
                .timeout(timeout)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|e| e.to_string())?
        } else {
            hop_client(&url, timeout).await?
        };
        let resp = client
            .get(url.clone())
            .header("User-Agent", &user_agent)
            .send()
            .await
            .map_err(|e| format!("{}: {}", shown(url.as_str()), quiet(&e.to_string())))?;
        if !resp.status().is_redirection() {
            answer = Some(resp);
            break;
        }
        if hop == MAX_HOPS {
            return Err(format!(
                "{} answered {} and the {MAX_HOPS}-hop limit is reached",
                shown(url.as_str()),
                resp.status()
            ));
        }
        let location = resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| {
                format!(
                    "{} answered {} with no Location",
                    shown(url.as_str()),
                    resp.status()
                )
            })?;
        let next = next_hop(&url, location)?;
        url = next;
    }
    let mut resp = answer.ok_or_else(|| format!("{raw} gave no answer"))?;
    if !resp.status().is_success() {
        return Err(format!(
            "{} answered {}",
            shown(url.as_str()),
            resp.status()
        ));
    }
    let mut file = tokio::fs::File::create(path)
        .await
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let mut written = 0u64;
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("{}: {}", shown(url.as_str()), quiet(&e.to_string())))?
    {
        written += chunk.len() as u64;
        if written > cap {
            return Err(format!(
                "{} sent more than the {cap} bytes a release can weigh",
                shown(url.as_str())
            ));
        }
        file.write_all(&chunk)
            .await
            .map_err(|e| format!("{}: {e}", path.display()))?;
    }
    file.flush()
        .await
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(written)
}

/// A URL as a sentence may show it — `#2777`: `download()` reported the address it was handed,
/// userinfo and signed query token included, which is the leak `tools_browser` (`#2049`) and
/// `tools_web_search` (`#2177`) each already scrubbed for their own calls.
pub(crate) fn shown(url: &str) -> String {
    crate::config::redact_url(url).unwrap_or_else(|| url.to_string())
}

/// A `reqwest` detail with every URL inside it redacted (`#2177`).
///
/// `reqwest::Error`'s `Display` ends in `for url (…)` with the address the client was handed, so a
/// sentence that quoted one repeated the raw URL — its userinfo and query token included — beside
/// a redacted copy of the same address. The detail is scanned rather than trusted, because
/// `reqwest` writes the URL's own spelling and this module cannot assume it is byte-for-byte the
/// string it passed in. The same rule as `tools_browser` (`#2049`).
///
/// `#2777`: this was a copy in each of `tools_browser` and `tools_web_search`; it lives here now
/// so `download()` can scrub its own errors without a third copy of the scanner.
pub(crate) fn quiet(text: &str) -> String {
    /// Where a URL ends in prose: whitespace, and the quotes or brackets a sentence wraps it in.
    ///
    /// `#2323`: `)` `(` `,` and `;` are *not* terminators — `Url` leaves them literal in a
    /// password or a query and `reqwest` prints the address that way, so cutting there handed back
    /// half an address, which no longer parsed and so went out unredacted, with the rest of the
    /// credential appended verbatim.
    fn ends(c: char) -> bool {
        c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>')
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        // The scheme is the run of URL characters before `://`; everything from there to the first
        // character that cannot be part of a URL is one address. `#2323`: the step over the
        // terminator is a whole character — a multi-byte space before the scheme used to be stepped
        // over by one byte, and the slice that followed began inside it.
        let start = match rest[..at].char_indices().rev().find(|(_, c)| ends(*c)) {
            Some((i, c)) => i + c.len_utf8(),
            None => 0,
        };
        out.push_str(&rest[..start]);
        let tail = &rest[start..];
        let end = tail.find(ends).unwrap_or(tail.len());
        // The sentence's own punctuation — `reqwest`'s `for url (…)`, a trailing comma — belongs to
        // the prose, so it is trimmed off the address and handed back to the remainder (`#2323`).
        let url = tail[..end].trim_end_matches(['(', ')', ',', ';', '.']);
        out.push_str(&shown(url));
        rest = &tail[url.len()..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> reqwest::Url {
        reqwest::Url::parse(s).unwrap()
    }

    /// `#1424`: the release document (or a mirror's `302`) names where the next request goes, and
    /// nothing vetted it — so a document could aim the download at a LAN, loopback or link-local
    /// address, and the SHA256 only refuses the *content* after the request has already been made.
    #[test]
    fn a_hop_is_vetted_before_it_is_requested() {
        let https = url("https://github.com/o/r/releases/download/v1/t.tgz");
        let plain = url("http://github.com/o/r/releases/download/v1/t.tgz");

        // The ordinary case, and the reason redirects are followed at all: a signed CDN address.
        check_hop(
            &https,
            &url("https://objects.githubusercontent.com/blob?sig=1"),
        )
        .unwrap();

        // A downgrade to plain http.
        let err = check_hop(&https, &url("http://mirror.example.com/x")).unwrap_err();
        assert!(err.contains("downgrade"), "{err}");
        // The same target is fine when nothing is being downgraded.
        check_hop(&plain, &url("http://mirror.example.com/x")).unwrap();

        // A scheme that is not http(s) at all.
        for scheme in ["file:///etc/passwd", "ftp://mirror.example.com/x"] {
            let err = check_hop(&plain, &url(scheme)).unwrap_err();
            assert!(err.contains("only http(s) is followed"), "{err}");
        }

        // Loopback, link-local, and a private address written as a literal.
        for blocked in [
            "http://127.0.0.1:8787/api/x",
            "http://169.254.169.254/latest/meta-data/",
            "http://192.168.1.10/t.tgz",
            "http://localhost/t.tgz",
        ] {
            let err = check_hop(&plain, &url(blocked)).unwrap_err();
            assert!(err.contains("blocked"), "{blocked}: {err}");
        }
    }

    /// `#1548`: a hop is vetted against the hop it leaves, not against the URL the caller passed.
    /// `check_hop(&start, &next)` compared every `Location` with the first URL, so `http → https →
    /// http` read as an `http → http` hop and the downgrade went through.
    ///
    /// The chain runs through the function the loop uses. A real three-hop `download` cannot be
    /// served here: `check_hop` refuses the loopback address a local server would have to be on,
    /// at the first hop, before the downgrade is ever reached.
    #[test]
    fn a_hop_is_vetted_against_the_hop_it_leaves() {
        let first = url("http://mirror.example.com/t.tgz");
        let second = next_hop(&first, "https://cdn.example.com/t.tgz").unwrap();
        assert_eq!(second.scheme(), "https");
        let err = next_hop(&second, "http://cdn.example.com/t.tgz")
            .expect_err("a downgrade on the second hop is still a downgrade");
        assert!(err.contains("downgrade"), "{err}");
        // A relative `Location` is resolved against the hop that sent it, not against the start.
        let relative = next_hop(&second, "/t.tgz?v=2").unwrap();
        assert_eq!(relative.host_str(), Some("cdn.example.com"));
        assert_eq!(relative.path(), "/t.tgz");
    }

    /// A one-shot HTTP server on a loopback port: it reads the request, writes this response, and
    /// closes. Enough to make `download` see a redirect without a network.
    fn serve(status: &str, headers: &[(&str, &str)]) -> std::net::SocketAddr {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let mut head = format!("HTTP/1.1 {status}\r\n");
        for (name, value) in headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str("Content-Length: 0\r\n\r\n");
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.flush();
            }
        });
        addr
    }

    /// `#2777`: `download()` reported the address it was handed, so a failure on a URL carrying a
    /// userinfo or a signed query token printed the credential — the leak `tools_browser` and
    /// `tools_web_search` already scrubbed for their own calls.
    #[tokio::test]
    async fn a_download_error_does_not_print_the_credential() {
        let addr = serve("403 Forbidden", &[]);
        let work = tempfile::tempdir().unwrap();
        let path = work.path().join("t.tgz");
        let err = download(
            &format!("http://user:hunter2@{addr}/t.tgz?token=s3cr3t"),
            Duration::from_secs(5),
            1024,
            &path,
        )
        .await
        .expect_err("a 403 is a refusal");
        assert!(err.contains("403"), "{err}");
        assert!(!err.contains("hunter2"), "the password leaked: {err}");
        assert!(!err.contains("s3cr3t"), "the query token leaked: {err}");
    }

    #[tokio::test]
    async fn a_download_refuses_a_hop_to_a_link_local_address() {
        let addr = serve(
            "302 Found",
            &[("Location", "http://169.254.169.254/latest/meta-data/")],
        );
        let work = tempfile::tempdir().unwrap();
        let path = work.path().join("t.tgz");
        let err = download(
            &format!("http://{addr}/t.tgz"),
            Duration::from_secs(5),
            1024,
            &path,
        )
        .await
        .expect_err("a hop to a link-local address must be refused");
        assert!(err.contains("blocked"), "{err}");
        assert!(err.contains("169.254.169.254"), "{err}");
        assert!(
            !path.exists(),
            "nothing is written for a hop that was refused"
        );
    }

    #[tokio::test]
    async fn a_download_refuses_a_hop_to_a_lan_address() {
        let addr = serve("301 Moved", &[("Location", "http://10.0.0.7/t.tgz")]);
        let work = tempfile::tempdir().unwrap();
        let path = work.path().join("t.tgz");
        let err = download(
            &format!("http://{addr}/t.tgz"),
            Duration::from_secs(5),
            1024,
            &path,
        )
        .await
        .expect_err("a hop into the LAN must be refused");
        assert!(err.contains("blocked"), "{err}");
        assert!(err.contains("10.0.0.7"), "{err}");
    }

    #[tokio::test]
    async fn download_scrubs_credentials_from_mid_stream_chunk_errors() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            // Promise 10_000 bytes, send 10, then drop the socket so `resp.chunk()` fails mid-body.
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 10000\r\nConnection: close\r\n\r\n0123456789",
            );
            let _ = stream.flush();
        });

        let work = tempfile::tempdir().unwrap();
        let path = work.path().join("t.tgz");
        let err = download(
            &format!("http://alice:supersecret@{addr}/t.tgz?token=signedtok"),
            Duration::from_secs(5),
            100_000,
            &path,
        )
        .await
        .expect_err("truncated body must fail");
        let _ = handle.join();
        assert!(!err.contains("supersecret"), "password leaked: {err}");
        assert!(!err.contains("signedtok"), "query token leaked: {err}");
        assert!(err.contains("<redacted>"), "URL should be redacted: {err}");
    }
}
