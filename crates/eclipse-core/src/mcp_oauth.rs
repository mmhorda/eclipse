//! OAuth for `[[mcp]]` HTTP entries (`#803`): discovery, dynamic registration, the PKCE
//! loopback flow `eclipse mcp auth <name>` runs, the 0600 token file it writes, and the refresh
//! the request path performs on a 401.
//!
//! The flow is deliberately a verb and never a load-time or agent-reachable step: an agent that
//! can silently obtain a grant for a mailbox is a permission nobody granted. Everything here is
//! synchronous from the caller's view — [`authorize`] builds the runtime it needs, the way the
//! HTTP transport in [`crate::mcp`] does — because the verb that calls it is one a person types.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// What `eclipse mcp auth <name>` writes and what the request path refreshes in place.
///
/// The file lives beside the state directory's other credentials, at mode 0600, and the only
/// writers are the auth verb and a refresh that rewrites the same path with the rotated pair. A
/// refresh token is strictly worse to leak than a bearer token because it renews itself, so no
/// surface prints anything but the path (`#539`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenFile {
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    /// Unix seconds, when the server stated an expiry. Doctor reports it; nothing acts on it ahead
    /// of a 401 — the server is the one that knows when it stops accepting a token.
    #[serde(default)]
    pub expires_at: Option<i64>,
    pub token_endpoint: String,
    pub client_id: String,
    #[serde(default)]
    pub client_secret: Option<String>,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub issuer: Option<String>,
    #[serde(default)]
    pub authorized_at: Option<i64>,
    /// The entry `url` this credential was minted for (RFC 8707), normalized by
    /// [`normalize_resource`]. Empty in a file written before this key existed, which reads as
    /// *unbound* and says so rather than silently passing as if it belonged here (`#938`): a token
    /// is minted for one server, and repointing an entry at another must not send it there.
    #[serde(default)]
    pub resource: String,
}

/// A resource URL reduced to what makes two of them the same server: scheme, lowercased host, port
/// and path, with the trailing slash gone. `https://Mail.Example.com/mcp/` and
/// `https://mail.example.com/mcp` are one resource, which is what "the same endpoint" means to a
/// person editing `config.toml`.
pub fn normalize_resource(url: &str) -> String {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return url.trim_end_matches('/').to_string();
    };
    let mut out = format!("{}://", parsed.scheme());
    if let Some(host) = parsed.host_str() {
        out.push_str(&host.to_ascii_lowercase());
    }
    if let Some(port) = parsed.port() {
        out.push_str(&format!(":{port}"));
    }
    out.push_str(parsed.path().trim_end_matches('/'));
    out
}

/// Whether a stored `resource` names the same server as the entry's `url` today.
pub fn same_resource(stored: &str, url: &str) -> bool {
    !stored.is_empty() && normalize_resource(stored) == normalize_resource(url)
}

/// Now, in unix seconds — the clock the file's `expires_at` is read against.
pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Where an entry's token file lives: `<state dir>/mcp-tokens/<name>.json`.
///
/// The name is a label, not a path: it arrives from `config.toml` *and* from a plugin manifest, and
/// a name like `../x` would put a credential outside the token directory (`#936`). The gate is
/// here, where the path is built, so both sources pass through it.
pub fn token_path(state_dir: &Path, name: &str) -> Result<PathBuf, String> {
    valid_token_name(name)?;
    Ok(state_dir.join("mcp-tokens").join(format!("{name}.json")))
}

/// Whether a name can key a credential file: letters, digits, `.`, `_`, `-`, and not a leading dot
/// (which would make it a hidden file beside the credentials rather than one of them).
pub fn valid_token_name(name: &str) -> Result<(), String> {
    let valid = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        && !name.starts_with('.');
    if valid {
        Ok(())
    } else {
        Err(format!(
            "`{name}` is not a name a credential file can be keyed by: letters, digits, `.`, `_` and `-` only, and not starting with a dot"
        ))
    }
}

/// What an entry's credential file is, answered once for every surface that asks.
///
/// `mcp list`, `Server::start` and `doctor` were each deciding this on their own, and they
/// disagreed: an unparseable file listed as *no credential* and started as an error, and a file
/// with an empty `access_token` listed as *ready* and started as a refusal (`#950`).
#[derive(Debug, Clone)]
pub enum TokenState {
    /// No file at that path.
    Missing,
    /// A file that will not parse, or cannot be read, with the reason.
    Unreadable(String),
    /// A file this build can read whose `access_token` is empty.
    Empty,
    /// A credential ready to send.
    Ready(TokenFile),
}

impl TokenState {
    /// The credential, or the sentence a caller that needs one should carry.
    pub fn ready(self) -> Result<TokenFile, String> {
        match self {
            Self::Ready(file) => Ok(file),
            Self::Missing => Err("there is no credential file".to_string()),
            Self::Empty => Err("the file carries no access token".to_string()),
            Self::Unreadable(why) => Err(why),
        }
    }
}

/// The state of the token file at `path`, read from disk and never from the network.
pub fn token_state_at(path: &Path) -> TokenState {
    match std::fs::read_to_string(path) {
        Ok(text) => match serde_json::from_str::<TokenFile>(&text) {
            Ok(file) if file.access_token.trim().is_empty() => TokenState::Empty,
            Ok(file) => TokenState::Ready(file),
            Err(e) => TokenState::Unreadable(format!(
                "{} is not a token file this build can read ({e}); run `eclipse mcp auth` to mint a new one",
                path.display()
            )),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => TokenState::Missing,
        Err(e) => TokenState::Unreadable(format!("cannot read {}: {e}", path.display())),
    }
}

/// The file, or `Ok(None)` when it does not exist. A file that will not parse is an error naming
/// the path — the alternative is an entry that reads as unconfigured and mints a second credential.
pub fn read_token_file(path: &Path) -> Result<Option<TokenFile>, String> {
    match token_state_at(path) {
        TokenState::Missing => Ok(None),
        TokenState::Unreadable(why) => Err(why),
        other => other.ready().map(Some),
    }
}

/// Write the file atomically at mode 0600: a temp file beside it, permissions set before the
/// content lands, then a rename — a reader never sees a half-written credential, and the mode is
/// never looser than 0600, not even for an instant.
pub fn write_token_file(path: &Path, file: &TokenFile) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let dir = path
        .parent()
        .ok_or_else(|| "a token file needs a directory".to_string())?;
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let name = path
        .file_name()
        .ok_or_else(|| "a token file needs a name".to_string())?;
    let tmp = unique_beside(dir, name)?;
    let text = serde_json::to_string_pretty(file)
        .map_err(|e| format!("the token file will not serialise: {e}"))?;
    {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true).mode(0o600);
        let mut handle = options
            .open(&tmp)
            .map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
        handle
            .write_all(text.as_bytes())
            .and_then(|_| handle.flush())
            .map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    }
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("cannot move the token file into place: {e}")
    })?;
    Ok(())
}

/// A temp path beside `path` no other writer can pick.
///
/// `pid` alone is one *process*, and two threads of one process share it — so two concurrent
/// refreshes truncated and wrote the same temp file, and the second rename failed with `ENOENT`
/// (`#939`).
fn unique_beside(dir: &Path, name: &std::ffi::OsStr) -> Result<PathBuf, String> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    for _ in 0..100 {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or_default();
        let candidate = dir.join(format!(
            ".{}.{}.{n}.{nanos:09}.tmp",
            name.to_string_lossy(),
            std::process::id()
        ));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&candidate)
        {
            // The name is ours and the file is gone again: the writer below creates it at 0600.
            Ok(_) => {
                let _ = std::fs::remove_file(&candidate);
                return Ok(candidate);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "cannot create a temp file in {}: {e}",
                    dir.display()
                ))
            }
        }
    }
    Err(format!("cannot find a free temp name in {}", dir.display()))
}

/// base64url without padding — the alphabet PKCE and the state parameter are written in.
pub fn base64url(data: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[(n >> 18) as usize & 0x3f] as char);
        out.push(ALPHABET[(n >> 12) as usize & 0x3f] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[(n >> 6) as usize & 0x3f] as char);
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[n as usize & 0x3f] as char);
        }
    }
    out
}

/// `len` characters of base64url from the system's randomness — the verifier and the state
/// parameter, both of which must be unguessable. `/dev/urandom` needs no dependency, and it is
/// what every other secret on this box is drawn from.
pub fn random_token(len: usize) -> Result<String, String> {
    let mut bytes = vec![0u8; len];
    let mut file = std::fs::File::open("/dev/urandom")
        .map_err(|e| format!("cannot draw randomness from /dev/urandom: {e}"))?;
    file.read_exact(&mut bytes)
        .map_err(|e| format!("cannot draw randomness from /dev/urandom: {e}"))?;
    let mut token = base64url(&bytes);
    token.truncate(len);
    Ok(token)
}

/// The PKCE challenge for a verifier: `BASE64URL(SHA256(verifier))`, no padding (RFC 7636).
pub fn challenge_for(verifier: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, verifier.as_bytes());
    base64url(digest.as_ref())
}

/// `application/x-www-form-urlencoded` — percent-encoded, the only encoding a token endpoint takes.
pub fn form_encode(pairs: &[(&str, &str)]) -> String {
    let mut out = String::new();
    for (i, (k, v)) in pairs.iter().enumerate() {
        if i > 0 {
            out.push('&');
        }
        out.push_str(&percent_encode(k));
        out.push('=');
        out.push_str(&percent_encode(v));
    }
    out
}

fn percent_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("00");
            out.push(u8::from_str_radix(hex, 16).unwrap_or(b'?'));
            i += 3;
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parse a `?a=1&b=2` query, percent-decoded (`+` is a space, as the wire form specifies). Public
/// because the fixture server's assertions read it.
pub fn parse_query(query: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        out.insert(percent_decode(k), percent_decode(v));
    }
    out
}

fn clip(text: &str, max: usize) -> String {
    if text.len() <= max {
        text.to_string()
    } else {
        let head: String = text.chars().take(max).collect();
        format!("{head}...")
    }
}

/// `#2811`: the ceiling on what one OAuth answer may put in memory. `mcp.rs` caps a reply at its own
/// `MAX_LINE` (8 MiB); this module had no ceiling at all — `register`, `get_json` and
/// `post_token_form` each called `response.text().await`, which buffers the whole body before the
/// timeout can fire.
const MAX_OAUTH_BODY: usize = 1024 * 1024;

/// An HTTP answer's body, read in bounded chunks and refused past [`MAX_OAUTH_BODY`].
///
/// Chunked rather than `text()` because the whole point is not to hold what the endpoint sends: a
/// body that arrives in pieces is counted as it comes and abandoned the moment it crosses the
/// ceiling, so a hostile or misbehaving discovery, registration or token endpoint cannot grow this
/// process's memory. The bytes are decoded as UTF-8 lossily, exactly as `text()` would.
async fn bounded_text(response: reqwest::Response, what: &str) -> Result<String, String> {
    let mut body = Vec::new();
    let mut response = response;
    while let Some(chunk) = response.chunk().await.map_err(|e| format!("{what}: {e}"))? {
        if body.len() + chunk.len() > MAX_OAUTH_BODY {
            return Err(format!(
                "{what} sent more than the {}-byte limit on an OAuth answer",
                MAX_OAUTH_BODY
            ));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&body).into_owned())
}

/// What the server's metadata says about where to send a person and where to redeem a code.
struct ServerMetadata {
    authorization_endpoint: String,
    token_endpoint: String,
    registration_endpoint: Option<String>,
    issuer: Option<String>,
    /// The entry `url` this flow mints for, normalized — what the authorization request and the
    /// exchange both name as `resource` (RFC 8707), and what the file records (`#938`).
    resource: String,
}

/// `https`, or `http` to a loopback address.
///
/// RFC 8414 §2 refuses plaintext outside loopback, and the reason is not stylistic: a token
/// endpoint over `http` puts the code, the PKCE verifier, the client secret and the refresh token on
/// the wire where anything on the path can read them (`#937`).
fn require_https(what: &str, url: &str) -> Result<(), String> {
    let parsed =
        reqwest::Url::parse(url).map_err(|e| format!("{what} = {url:?} will not parse: {e}"))?;
    let loopback = match parsed.host() {
        Some(url::Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    if parsed.scheme() == "https" || (parsed.scheme() == "http" && loopback) {
        return Ok(());
    }
    Err(format!(
        "{what} = {url} is not https: a code, a verifier and a refresh token over plaintext are \
         readable by anything on the path (RFC 8414 §2 allows http only for a loopback address)"
    ))
}

/// RFC 9728 then RFC 8414: the protected resource may name its authorization server, and the
/// server documents its endpoints. A server that answers neither is told so, in words, rather
/// than guessed at.
async fn discover(client: &reqwest::Client, url: &str) -> Result<ServerMetadata, String> {
    let parsed =
        reqwest::Url::parse(url).map_err(|e| format!("`url` = {url:?} will not parse: {e}"))?;
    let origin = parsed.origin().ascii_serialization().to_string();
    // RFC 9728: the resource names its authorization server. A failure here is not fatal — plenty
    // of servers host both roles on one origin, and the next step asks that origin anyway.
    let issuer = get_json(
        client,
        &format!(
            "{origin}/.well-known/oauth-protected-resource?resource={}",
            percent_encode(url)
        ),
    )
    .await
    .ok()
    .and_then(|v| {
        v.get("authorization_servers")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    })
    .unwrap_or_else(|| origin.clone());
    // The issuer is where a browser is sent and where a token is redeemed: a plaintext one is
    // refused before anything is fetched from it.
    require_https("the authorization server", &issuer)?;
    let meta = get_json(
        client,
        &format!(
            "{}/.well-known/oauth-authorization-server",
            issuer.trim_end_matches('/')
        ),
    )
    .await
    .map_err(|e| {
        format!(
            "cannot read the authorization server's metadata (RFC 8414) from {issuer}: {e} — is \
             `{url}` really an OAuth-protected HTTP endpoint?"
        )
    })?;
    let pick = |key: &str| {
        meta.get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let server = ServerMetadata {
        authorization_endpoint: pick("authorization_endpoint")
            .ok_or("`authorization_endpoint` is missing from the server metadata")?,
        token_endpoint: pick("token_endpoint")
            .ok_or("`token_endpoint` is missing from the server metadata")?,
        registration_endpoint: pick("registration_endpoint"),
        issuer: pick("issuer"),
        resource: normalize_resource(url),
    };
    require_https("`authorization_endpoint`", &server.authorization_endpoint)?;
    require_https("`token_endpoint`", &server.token_endpoint)?;
    if let Some(endpoint) = &server.registration_endpoint {
        require_https("`registration_endpoint`", endpoint)?;
    }
    // RFC 8414 §3.3: the document has to name the issuer it was fetched for. A document that names
    // a different one is the mix-up attack — the server a person is shown is not the server whose
    // token is kept — and so is one that names none (`#976`): `pick` drops an empty string, so an
    // absent `issuer` and `"issuer": ""` arrive here as the same silence, and silence cannot be
    // told from the attack. The rule is enforced, not merely described.
    let Some(claimed) = &server.issuer else {
        return Err(format!(
            "the metadata served from {issuer} omits `issuer`: RFC 8414 §3.3 requires the document \
             to name the issuer it was fetched for, and a document that names none is the mix-up \
             the check exists to refuse"
        ));
    };
    if !same_resource(claimed, &issuer) {
        return Err(format!(
            "the metadata served from {issuer} names itself `{claimed}`: RFC 8414 §3.3 \
             requires the document to name the issuer it was fetched for, and this mismatch is \
             the mix-up the check exists to refuse"
        ));
    }
    Ok(server)
}

/// RFC 7591: ask the server to register this client. The redirect URI is the loopback listener
/// already bound; `token_endpoint_auth_method = "none"` is the public-client shape PKCE implies.
async fn register(
    client: &reqwest::Client,
    endpoint: &str,
    redirect_uri: &str,
    name: &str,
) -> Result<(String, Option<String>), String> {
    let body = serde_json::json!({
        "client_name": format!("eclipse mcp ({name})"),
        "redirect_uris": [redirect_uri],
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none",
    });
    let response = client
        .post(endpoint)
        .json(&body)
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| format!("POST {endpoint}: {e}"))?;
    let status = response.status();
    // `#2811`: `response.text()` buffered the whole answer; a bounded chunked read now.
    let text = bounded_text(response, &format!("POST {endpoint}")).await?;
    if !status.is_success() {
        return Err(format!(
            "dynamic registration (RFC 7591) at {endpoint} answered HTTP {}: {}",
            status.as_u16(),
            clip(&text, 200)
        ));
    }
    let value: Value = serde_json::from_str(&text)
        .map_err(|e| format!("the registration answer is not JSON: {e}"))?;
    let client_id = value
        .get("client_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or("the registration answer carries no `client_id`")?;
    Ok((
        client_id.to_string(),
        value
            .get("client_secret")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
    ))
}

async fn get_json(client: &reqwest::Client, url: &str) -> Result<Value, String> {
    let response = client
        .get(url)
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| format!("GET {url}: {e}"))?;
    let status = response.status();
    // `#2811`: bounded, as in `register`.
    let text = bounded_text(response, &format!("GET {url}")).await?;
    if !status.is_success() {
        return Err(format!(
            "GET {url} answered HTTP {}: {}",
            status.as_u16(),
            clip(&text, 200)
        ));
    }
    serde_json::from_str(&text)
        .map_err(|e| format!("GET {url} answered with a body that is not JSON: {e}"))
}

/// Wait for the browser to come back to the loopback listener, and hand back the code and the
/// state it carried. One redirect is answered; then the listener stops — a redirect URI that
/// lives on is a hole made of OAuth.
///
/// A connection that is not the redirect is *not* the end of the flow (`#940`): a browser asking for
/// `/favicon.ico`, a health probe or a port scan used to abort a sign-in the person was still
/// doing. Nor can a client that connects and says nothing hold the verb past `wait`: the accepted
/// socket gets a read timeout, because `accept()` does not inherit the listener's non-blocking flag.
async fn wait_for_callback(
    listener: &std::net::TcpListener,
    expected_state: &str,
    wait: Duration,
) -> Result<(String, String), String> {
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("cannot watch the loopback listener: {e}"))?;
    let deadline = std::time::Instant::now() + wait;
    let mut strays = 0usize;
    loop {
        let now = std::time::Instant::now();
        if now > deadline {
            return Err(format!(
                "no browser came back to the loopback redirect within {}s ({} other connection(s) \
                 were answered on the way) — run `eclipse mcp auth` again and finish the sign-in",
                wait.as_secs(),
                strays
            ));
        }
        match listener.accept() {
            Ok((mut stream, _)) => {
                // At most two seconds, and never past the deadline: a socket that sends nothing is
                // a probe, not a browser.
                let left = deadline
                    .saturating_duration_since(now)
                    .max(Duration::from_secs(1));
                let _ = stream.set_read_timeout(Some(left.min(Duration::from_secs(2))));
                let head = read_request_head(&mut stream).unwrap_or_default();
                match parse_callback(&head) {
                    Callback::Code { code, state } => {
                        answer(&mut stream, "200 OK", DONE_PAGE);
                        return Ok((code, state));
                    }
                    Callback::Refused { why, state }
                        if state.as_deref() == Some(expected_state) =>
                    {
                        answer(&mut stream, "200 OK", DONE_PAGE);
                        return Err(why);
                    }
                    Callback::Refused { .. } | Callback::NotOurs => {
                        strays += 1;
                        answer(&mut stream, "404 Not Found", NOT_HERE_PAGE);
                        if strays >= MAX_STRAYS {
                            return Err(format!(
                                "{} connections reached the loopback redirect and none carried an \
                                 authorization code — the redirect URI the server registered is \
                                 probably not the one this flow is waiting on (`http://127.0.0.1:`)",
                                strays
                            ));
                        }
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(e) => return Err(format!("the loopback redirect errored: {e}")),
        }
    }
}

/// How many connections that are not the redirect are answered before the flow concludes the
/// redirect URI is wrong. Browsers ask for a favicon and re-request the page; twenty is well past
/// that and far short of a hang.
const MAX_STRAYS: usize = 20;

const DONE_PAGE: &str = "<!doctype html><meta charset=\"utf-8\"><title>eclipse</title><p>\
                          Authorization complete. You can close this tab and go back to the \
                          terminal.</p>";

const NOT_HERE_PAGE: &str =
    "<!doctype html><meta charset=\"utf-8\"><title>eclipse</title><p>Nothing to see here.</p>";

fn answer(stream: &mut std::net::TcpStream, status: &str, page: &str) {
    let _ = std::io::Write::write_all(
        stream,
        format!(
            "HTTP/1.1 {status}\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{page}",
            page.len()
        )
        .as_bytes(),
    );
}

fn read_request_head(stream: &mut std::net::TcpStream) -> Result<String, String> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while head.len() < 64 * 1024 {
        match stream.read(&mut byte) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                head.push(byte[0]);
                if head.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
        }
    }
    Ok(String::from_utf8_lossy(&head).into_owned())
}

/// What one connection to the loopback listener turned out to be.
enum Callback {
    /// The authorization redirect, carrying our code and state.
    Code { code: String, state: String },
    /// The redirect came back with the server's refusal — only ends the flow when `state` matches
    /// the flow's minted state (`#3164`).
    Refused { why: String, state: Option<String> },
    /// Anything else: a favicon, a probe, a client that said nothing.
    NotOurs,
}

fn parse_callback(head: &str) -> Callback {
    let line = head.lines().next().unwrap_or("");
    let path = line.split(' ').nth(1).unwrap_or("");
    let Some((_, query)) = path.split_once('?') else {
        return Callback::NotOurs;
    };
    let params = parse_query(query);
    if let Some(error) = params.get("error") {
        let state = params.get("state").filter(|s| !s.is_empty()).cloned();
        return Callback::Refused {
            why: format!("the server refused the sign-in: {error}"),
            state,
        };
    }
    let code = params.get("code").filter(|c| !c.is_empty());
    let state = params.get("state").filter(|s| !s.is_empty());
    match (code, state) {
        (Some(code), Some(state)) => Callback::Code {
            code: code.clone(),
            state: state.clone(),
        },
        _ => Callback::NotOurs,
    }
}

/// Redeem the code at the token endpoint, with the verifier that matches the challenge the
/// authorization request carried.
async fn exchange_code(
    client: &reqwest::Client,
    meta: &ServerMetadata,
    client_id: &str,
    client_secret: Option<&str>,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
) -> Result<TokenFile, String> {
    let mut pairs: Vec<(String, String)> = vec![
        ("grant_type".into(), "authorization_code".into()),
        ("code".into(), code.into()),
        ("redirect_uri".into(), redirect_uri.into()),
        ("client_id".into(), client_id.into()),
        ("code_verifier".into(), verifier.into()),
        // RFC 8707: without this the issued token is scoped to the *issuer* and replayable against
        // every other resource that issuer serves (`#937`).
        ("resource".into(), meta.resource.clone()),
    ];
    if let Some(secret) = client_secret {
        pairs.push(("client_secret".into(), secret.into()));
    }
    let body: Vec<(&str, &str)> = pairs
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let value = post_token_form(client, &meta.token_endpoint, &body).await?;
    let built = token_file_from(&value, meta, client_id, client_secret)?;
    Ok(built)
}

/// One POST to a token endpoint, answered as the token JSON the RFCs describe.
async fn post_token_form(
    client: &reqwest::Client,
    endpoint: &str,
    pairs: &[(&str, &str)],
) -> Result<Value, String> {
    let response = client
        .post(endpoint)
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .body(form_encode(pairs))
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| format!("POST {endpoint}: {e}"))?;
    let status = response.status();
    // `#2811`: bounded, as in `register`.
    let text = bounded_text(response, &format!("POST {endpoint}")).await?;
    if !status.is_success() {
        return Err(format!(
            "the token endpoint answered HTTP {}: {}",
            status.as_u16(),
            clip(&text, 300)
        ));
    }
    let value: Value = serde_json::from_str(&text)
        .map_err(|e| format!("the token endpoint answered with a body that is not JSON: {e}"))?;
    Ok(value)
}

fn token_file_from(
    value: &Value,
    meta: &ServerMetadata,
    client_id: &str,
    client_secret: Option<&str>,
) -> Result<TokenFile, String> {
    let access = value
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or("the token answer carries no `access_token`")?;
    let now = now_unix();
    Ok(TokenFile {
        access_token: access.to_string(),
        refresh_token: value
            .get("refresh_token")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        expires_at: value
            .get("expires_in")
            .and_then(Value::as_i64)
            .map(|secs| now + secs),
        token_endpoint: meta.token_endpoint.clone(),
        client_id: client_id.to_string(),
        client_secret: client_secret.map(str::to_string),
        scope: value
            .get("scope")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        issuer: meta.issuer.clone(),
        authorized_at: Some(now),
        resource: meta.resource.clone(),
    })
}

/// Trade the refresh token for a new access token, in place: the file is rewritten with the
/// rotated pair, atomically and at 0600, before the caller replays the request that was refused.
///
/// Serialised per token path — an async mutex in this process, an advisory lock on a file beside
/// the credential across processes — and the file is re-read *inside* both. Two calls refused at
/// once therefore produce exactly one POST: the second observes that the access token it was given
/// is no longer the file's and takes the rotated pair instead of spending a refresh token the first
/// call already redeemed (`#939`). Under single-use rotation that is not a nicety: the loser's POST
/// is answered with a revoked token, and whichever write landed last could leave the credential
/// dead until somebody ran the verb again.
///
/// `used` is the access token whose request got the 401, which is the only way to tell "nobody has
/// refreshed yet" from "somebody already has".
pub async fn refresh_token(
    client: &reqwest::Client,
    path: &Path,
    used: &str,
) -> Result<TokenFile, String> {
    let gate = refresh_gate(path);
    let _turn = gate.lock().await;
    let _file_lock = lock_beside(path)?;
    let file = read_token_file(path)?.ok_or_else(|| {
        format!(
            "{} is gone; run `eclipse mcp auth` to mint a new credential",
            path.display()
        )
    })?;
    if file.access_token != used {
        // Somebody rotated it while this call waited: take theirs.
        return Ok(file);
    }
    let refresh = file.refresh_token.clone().ok_or_else(|| {
        format!(
            "the credential at {} carries no refresh token — run `eclipse mcp auth` to mint one \
             that does",
            path.display()
        )
    })?;
    let mut pairs: Vec<(String, String)> = vec![
        ("grant_type".into(), "refresh_token".into()),
        ("refresh_token".into(), refresh),
        ("client_id".into(), file.client_id.clone()),
    ];
    if let Some(secret) = &file.client_secret {
        pairs.push(("client_secret".into(), secret.clone()));
    }
    // `#2099`: the file on disk is not a source of truth about the scheme. `discover` refused a
    // plaintext endpoint when it was learned (RFC 8414 §2), but a hand-edited or legacy file is
    // re-read here, on a 401, with the refresh token and the client secret in the body — so the
    // same rule is enforced at the point the POST is about to leave.
    require_https("`token_endpoint`", &file.token_endpoint)?;
    let body: Vec<(&str, &str)> = pairs
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let value = post_token_form(client, &file.token_endpoint, &body).await?;
    let now = now_unix();
    let fresh = TokenFile {
        access_token: value
            .get("access_token")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or("the refresh answer carries no `access_token`")?
            .to_string(),
        // A server that does not rotate the refresh token leaves the old one in force.
        refresh_token: value
            .get("refresh_token")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or(file.refresh_token.clone()),
        expires_at: value
            .get("expires_in")
            .and_then(Value::as_i64)
            .map(|secs| now + secs)
            .or(file.expires_at),
        token_endpoint: file.token_endpoint.clone(),
        client_id: file.client_id.clone(),
        client_secret: file.client_secret.clone(),
        scope: value
            .get("scope")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or(file.scope.clone()),
        issuer: file.issuer.clone(),
        authorized_at: Some(now),
        resource: file.resource.clone(),
    };
    write_token_file(path, &fresh)?;
    Ok(fresh)
}

/// The in-process gate for one token path.
///
/// A map of mutexes rather than one global mutex, because two MCP servers with credentials of their
/// own have no reason to wait for each other.
fn refresh_gate(path: &Path) -> std::sync::Arc<tokio::sync::Mutex<()>> {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, OnceLock};
    static GATES: OnceLock<Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();
    let map = GATES.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    Arc::clone(guard.entry(path.to_path_buf()).or_default())
}

/// An advisory lock beside the credential, so a refresh in another *process* cannot interleave with
/// this one. The kernel drops it when the handle closes, so a run that is killed leaves nothing
/// holding the file.
fn lock_beside(path: &Path) -> Result<std::fs::File, String> {
    let dir = path
        .parent()
        .ok_or_else(|| format!("{} has no directory", path.display()))?;
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let lock = dir.join(format!(".{name}.lock"));
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&lock)
        .map_err(|e| format!("cannot open {}: {e}", lock.display()))?;
    lock_exclusive(&file).map_err(|e| format!("cannot lock {}: {e}", lock.display()))?;
    Ok(file)
}

#[cfg(unix)]
fn lock_exclusive(file: &std::fs::File) -> std::io::Result<()> {
    use std::os::unix::io::AsRawFd;
    // SAFETY: the fd belongs to this live `File` and the call takes no pointer; the lock lives as
    // long as the file description does.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(unix))]
fn lock_exclusive(_file: &std::fs::File) -> std::io::Result<()> {
    Ok(())
}

/// What `eclipse mcp auth <name>` hands the flow.
pub struct Authorize<'a> {
    /// The entry's `url` — the resource the token is minted for.
    pub url: &'a str,
    /// The entry's name, for the messages.
    pub name: &'a str,
    /// Where the minted credential goes.
    pub token_path: &'a Path,
    /// How long the callback may take to arrive — a person is typing into a browser.
    pub wait: Duration,
    /// Called with the authorization URL the moment it is built: the verb prints it and opens a
    /// browser; a test fetches it.
    pub on_url: &'a dyn Fn(&str),
}

/// Run the whole flow: discovery, registration, PKCE, the loopback redirect, the exchange — and
/// the file at the end. It blocks until the browser comes back (or [`Authorize::wait`] expires).
pub fn authorize(req: Authorize) -> Result<TokenFile, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("could not start an HTTP runtime: {e}"))?;
    runtime.block_on(async move { authorize_async(req).await })
}

async fn authorize_async(req: Authorize<'_>) -> Result<TokenFile, String> {
    // `#1084`: `exchange_code` posts the authorization code, the PKCE verifier and the client
    // secret through this client, so a redirect would carry all three to another host.
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("eclipse/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| format!("could not build an HTTP client: {e}"))?;
    // The loopback listener comes first: its port is part of the redirect URI the registration
    // and the authorization request both carry.
    let listener = std::net::TcpListener::bind("127.0.0.1:0")
        .map_err(|e| format!("cannot bind :0 and read the port back: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("cannot read the loopback port: {e}"))?
        .port();
    let redirect_uri = format!("http://127.0.0.1:{port}/callback");
    let meta = discover(&client, req.url).await?;
    let (client_id, client_secret) = match &meta.registration_endpoint {
        Some(endpoint) => register(&client, endpoint, &redirect_uri, req.name).await?,
        None => {
            return Err(format!(
                "the authorization server for `{}` documents no dynamic registration (RFC 7591), \
                 and this build learns a `client_id` only from one",
                req.name
            ))
        }
    };
    let verifier = random_token(64)?;
    let challenge = challenge_for(&verifier);
    let state = random_token(32)?;
    let sep = if meta.authorization_endpoint.contains('?') {
        '&'
    } else {
        '?'
    };
    let auth_url = format!(
        "{base}{sep}response_type=code&client_id={client}&redirect_uri={redirect}&code_challenge={challenge}&code_challenge_method=S256&state={state}&resource={resource}",
        base = meta.authorization_endpoint,
        client = percent_encode(&client_id),
        redirect = percent_encode(&redirect_uri),
        challenge = percent_encode(&challenge),
        state = percent_encode(&state),
        resource = percent_encode(&meta.resource),
    );
    (req.on_url)(&auth_url);
    let (code, got_state) = wait_for_callback(&listener, &state, req.wait).await?;
    if got_state != state {
        return Err(
            "the callback carried a state this flow did not mint — it was not for us, and the \
             code is refused"
                .to_string(),
        );
    }
    let file = exchange_code(
        &client,
        &meta,
        &client_id,
        client_secret.as_deref(),
        &code,
        &verifier,
        &redirect_uri,
    )
    .await?;
    write_token_file(req.token_path, &file)?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `#938`: a trailing slash or a host spelled in another case is the same server, and anything
    /// else is not.
    #[test]
    fn a_resource_is_compared_without_its_trailing_slash_or_host_case() {
        assert_eq!(
            normalize_resource("https://Mail.Example.com/mcp/"),
            normalize_resource("https://mail.example.com/mcp")
        );
        assert!(same_resource(
            "https://mail.example.com/mcp/",
            "https://mail.example.com/mcp"
        ));
        assert!(!same_resource(
            "https://mail.example.com/mcp",
            "https://mail.example.com/other"
        ));
        // A file written before the key existed is unbound, and unbound is never "the same".
        assert!(!same_resource("", "https://mail.example.com/mcp"));
    }

    /// `#937`: RFC 8414 §2 allows plaintext only for a loopback address, and a token endpoint over
    /// plaintext puts the code, the verifier and the refresh token on the wire.
    #[test]
    fn a_plaintext_endpoint_is_refused_unless_it_is_loopback() {
        assert!(require_https("`token_endpoint`", "https://as.example/token").is_ok());
        assert!(require_https("`token_endpoint`", "http://127.0.0.1:8080/token").is_ok());
        assert!(require_https("`token_endpoint`", "http://[::1]:8080/token").is_ok());
        assert!(require_https("`token_endpoint`", "http://localhost:8080/token").is_ok());

        let why = require_https("`token_endpoint`", "http://as.example/token")
            .expect_err("plaintext off loopback is refused");
        assert!(why.contains("not https"), "{why}");
        assert!(
            why.contains("http://as.example/token"),
            "the row names the endpoint: {why}"
        );
        assert!(require_https("`token_endpoint`", "ftp://as.example/token").is_err());
    }

    /// `#937`: RFC 8414 §3.3 requires the document to name the issuer it was fetched for. A
    /// different name is the mix-up attack, not a typo.
    #[test]
    fn an_issuer_that_is_not_the_one_that_was_asked_is_a_mismatch() {
        assert!(same_resource("https://as.example/", "https://as.example"));
        assert!(!same_resource("https://evil.example", "https://as.example"));
    }

    /// Serve one RFC 8414 metadata document on a loopback port and run [`discover`] against it, so a
    /// test can shape the document the check reads (`#976`). The origin the client asks for is
    /// handed to `doc`, which is the only way a document can name the issuer it was fetched for.
    async fn discovery_with(doc: impl FnOnce(&str) -> String) -> Result<ServerMetadata, String> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a loopback port");
        let port = listener.local_addr().unwrap().port();
        let origin = format!("http://127.0.0.1:{port}");
        let body = doc(&origin);
        let server = std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut head = Vec::new();
                let mut chunk = [0u8; 1024];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match std::io::Read::read(&mut stream, &mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => head.extend_from_slice(&chunk[..n]),
                    }
                }
                let head = String::from_utf8_lossy(&head).to_string();
                // The protected-resource document is optional (RFC 9728): 404 sends `discover` to
                // the origin fallback, which is the document under test.
                let reply = if head.contains("oauth-authorization-server") {
                    let meta = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = std::io::Write::write_all(&mut stream, meta.as_bytes());
                    let _ = std::io::Write::flush(&mut stream);
                    break;
                } else {
                    "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                        .to_string()
                };
                let _ = std::io::Write::write_all(&mut stream, reply.as_bytes());
                let _ = std::io::Write::flush(&mut stream);
            }
        });
        let client = reqwest::Client::new();
        let out = discover(&client, &format!("{origin}/mcp")).await;
        let _ = server.join();
        out
    }

    /// The words `discover` refuses `doc` with — a document that is accepted is a failed test, and
    /// `ServerMetadata` carries no `Debug` to print it with.
    async fn discovery_refusal(doc: impl FnOnce(&str) -> String) -> String {
        match discovery_with(doc).await {
            Ok(meta) => panic!("the document was accepted: issuer = {:?}", meta.issuer),
            Err(why) => why,
        }
    }

    /// `#2811`: `register`, `get_json` and `post_token_form` each called `response.text().await`,
    /// which buffers the whole body before the timeout can fire — `mcp.rs` caps its replies at
    /// `MAX_LINE`, and this module had no ceiling at all. The shared `bounded_text` reads in chunks
    /// and refuses past `MAX_OAUTH_BODY`; `discover` reaches it through `get_json`.
    #[tokio::test]
    async fn an_oauth_answer_past_the_body_ceiling_is_refused_rather_than_buffered() {
        // A metadata document well past the 1 MiB ceiling — padded in a JSON string so the body is
        // otherwise a perfectly valid document the code would happily have parsed.
        let why = discovery_refusal(|origin| {
            let pad = "p".repeat(MAX_OAUTH_BODY + 4096);
            format!(
                r#"{{"issuer":"{origin}","authorization_endpoint":"{origin}/authorize","token_endpoint":"{origin}/token","pad":"{pad}"}}"#
            )
        })
        .await;
        assert!(
            why.contains("limit on an OAuth answer") || why.contains("more than"),
            "an oversized answer is refused by the ceiling and not parsed: {why}"
        );
        assert!(
            why.contains(&MAX_OAUTH_BODY.to_string()),
            "and the refusal names the ceiling: {why}"
        );

        // The other side: an ordinary document inside the ceiling is still accepted — the bound
        // did not break discovery.
        let fine = discovery_with(|origin| {
            format!(
                r#"{{"issuer":"{origin}","authorization_endpoint":"{origin}/authorize","token_endpoint":"{origin}/token"}}"#
            )
        })
        .await
        .expect("a document inside the ceiling is accepted");
        assert!(fine.issuer.is_some());
    }

    /// `#976`: RFC 8414 §3.3 says the document *has to* name the issuer it was fetched for. One
    /// that omits the field used to skip the comparison, so a hostile or broken discovery endpoint
    /// defeated the check by staying silent. It is now the refusal the mismatch already was.
    #[tokio::test]
    async fn a_metadata_document_that_omits_its_issuer_is_refused() {
        let honest = discovery_with(|origin| {
            format!(
                r#"{{"issuer":"{origin}","authorization_endpoint":"{origin}/authorize","token_endpoint":"{origin}/token"}}"#
            )
        })
        .await
        .expect("a document that names the issuer it was fetched for is accepted");
        assert!(honest.issuer.is_some());

        let why = discovery_refusal(|_| {
            r#"{"authorization_endpoint":"https://as.example/authorize","token_endpoint":"https://as.example/token"}"#
                .to_string()
        })
        .await;
        assert!(why.contains("omits `issuer`"), "{why}");
        assert!(
            why.contains("mix-up"),
            "the reason, not just the rule: {why}"
        );
    }

    /// `#976`: `pick` filters empty strings, so `"issuer": ""` reaches the check as absence — which
    /// is the same refusal, not an exemption.
    #[tokio::test]
    async fn a_metadata_document_with_an_empty_issuer_is_refused() {
        let why = discovery_refusal(|_| {
            r#"{"issuer":"","authorization_endpoint":"https://as.example/authorize","token_endpoint":"https://as.example/token"}"#
                .to_string()
        })
        .await;
        assert!(why.contains("omits `issuer`"), "{why}");
        assert!(why.contains("mix-up"), "{why}");
    }

    /// `#940`: a browser asking for a favicon, a port scan, or a client that says nothing is not
    /// the redirect — and not the end of the flow either. A redirect that carries the server's
    /// `error` *is* the end.
    #[test]
    fn only_the_redirect_ends_the_wait() {
        let redirect = "GET /callback?code=CODE-1&state=ST-1 HTTP/1.1\r\nhost: 127.0.0.1\r\n\r\n";
        assert!(matches!(
            parse_callback(redirect),
            Callback::Code { code, state } if code == "CODE-1" && state == "ST-1"
        ));

        let favicon = "GET /favicon.ico HTTP/1.1\r\nhost: 127.0.0.1\r\n\r\n";
        assert!(matches!(parse_callback(favicon), Callback::NotOurs));

        let probe = "GET / HTTP/1.1\r\n\r\n";
        assert!(matches!(parse_callback(probe), Callback::NotOurs));

        // A connection that sent nothing at all.
        assert!(matches!(parse_callback(""), Callback::NotOurs));

        let refused = "GET /callback?error=access_denied&state=ST-1 HTTP/1.1\r\n\r\n";
        assert!(matches!(
            parse_callback(refused),
            Callback::Refused { why, state }
                if why.contains("access_denied") && state.as_deref() == Some("ST-1")
        ));
        let refused_no_state = "GET /callback?error=access_denied HTTP/1.1\r\n\r\n";
        assert!(matches!(
            parse_callback(refused_no_state),
            Callback::Refused { state: None, .. }
        ));
    }

    /// `#936`: the file name is a label, not a path, and both a config entry and a plugin manifest
    /// pass through the same gate.
    #[test]
    fn a_token_file_name_cannot_climb_out_of_the_token_directory() {
        assert!(token_path(Path::new("/state"), "ha").is_ok());
        assert!(token_path(Path::new("/state"), "ha-1_x.json").is_ok());
        assert!(token_path(Path::new("/state"), "../x").is_err());
        assert!(token_path(Path::new("/state"), "a/b").is_err());
        assert!(token_path(Path::new("/state"), ".env").is_err());
        assert!(token_path(Path::new("/state"), "").is_err());
    }

    /// `#950`: four states, one helper. A file that does not parse and one with an empty token are
    /// both *present and wrong*, which is not the same word as "there is no file".
    #[test]
    fn the_token_state_tells_absence_from_a_file_that_will_not_work() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ha.json");

        assert!(matches!(token_state_at(&path), TokenState::Missing));
        std::fs::write(&path, "not json").unwrap();
        assert!(matches!(
            token_state_at(&path),
            TokenState::Unreadable(why) if why.contains("not a token file")
        ));

        let empty = TokenFile {
            access_token: "   ".into(),
            refresh_token: None,
            expires_at: None,
            token_endpoint: "https://as.example/token".into(),
            client_id: "c".into(),
            client_secret: None,
            scope: None,
            issuer: None,
            authorized_at: None,
            resource: "https://mcp.example/mcp".into(),
        };
        write_token_file(&path, &empty).unwrap();
        assert!(matches!(token_state_at(&path), TokenState::Empty));

        let mut ready = empty.clone();
        ready.access_token = "AT".into();
        write_token_file(&path, &ready).unwrap();
        assert!(matches!(
            token_state_at(&path),
            TokenState::Ready(file) if file.access_token == "AT"
        ));
    }

    /// `#2099`: the scheme is checked again at the point the POST leaves. `discover` refuses a
    /// plaintext `token_endpoint` when it is learned (RFC 8414 §2), but a refresh re-reads the file
    /// from disk on a 401 and puts the refresh token and the client secret in the body — so a
    /// hand-edited or legacy file had a path around the check.
    #[tokio::test]
    async fn a_refresh_never_posts_secrets_to_a_plaintext_token_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ha.json");
        write_token_file(
            &path,
            &TokenFile {
                access_token: "old".into(),
                refresh_token: Some("r-1".into()),
                expires_at: None,
                token_endpoint: "http://as.example/token".into(),
                client_id: "cid".into(),
                client_secret: Some("shhh".into()),
                scope: None,
                issuer: None,
                authorized_at: None,
                resource: String::new(),
            },
        )
        .unwrap();

        let why = refresh_token(&reqwest::Client::new(), &path, "old")
            .await
            .expect_err("a plaintext token endpoint is refused, not used");
        assert!(why.contains("not https"), "{why}");
        assert!(
            why.contains("token_endpoint"),
            "the refusal names what it refused: {why}"
        );
        // Nothing was spent: the credential is exactly as it was.
        assert_eq!(
            read_token_file(&path)
                .unwrap()
                .unwrap()
                .refresh_token
                .as_deref(),
            Some("r-1")
        );
    }
}
