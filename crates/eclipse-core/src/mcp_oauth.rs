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
}

/// Now, in unix seconds — the clock the file's `expires_at` is read against.
pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Where an entry's token file lives: `<state dir>/mcp-tokens/<name>.json`.
pub fn token_path(state_dir: &Path, name: &str) -> PathBuf {
    state_dir.join("mcp-tokens").join(format!("{name}.json"))
}

/// The file, or `Ok(None)` when it does not exist. A file that will not parse is an error naming
/// the path — the alternative is an entry that reads as unconfigured and mints a second credential.
pub fn read_token_file(path: &Path) -> Result<Option<TokenFile>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).map(Some).map_err(|e| {
            format!(
                "{} is not a token file this build can read ({e}); run `eclipse mcp auth` to mint a new one",
                path.display()
            )
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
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
    let tmp = dir.join(format!(
        ".{}.tmp.{}",
        name.to_string_lossy(),
        std::process::id()
    ));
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
    std::fs::rename(&tmp, path)
        .map_err(|e| format!("cannot move the token file into place: {e}"))?;
    Ok(())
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

/// What the server's metadata says about where to send a person and where to redeem a code.
struct ServerMetadata {
    authorization_endpoint: String,
    token_endpoint: String,
    registration_endpoint: Option<String>,
    issuer: Option<String>,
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
    Ok(ServerMetadata {
        authorization_endpoint: pick("authorization_endpoint")
            .ok_or("`authorization_endpoint` is missing from the server metadata")?,
        token_endpoint: pick("token_endpoint")
            .ok_or("`token_endpoint` is missing from the server metadata")?,
        registration_endpoint: pick("registration_endpoint"),
        issuer: pick("issuer"),
    })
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
    let text = response
        .text()
        .await
        .map_err(|e| format!("POST {endpoint}: {e}"))?;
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
    let text = response
        .text()
        .await
        .map_err(|e| format!("GET {url}: {e}"))?;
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
/// state it carried. One connection is answered; then the listener stops — a redirect URI that
/// lives on is a hole made of OAuth.
async fn wait_for_callback(
    listener: &std::net::TcpListener,
    wait: Duration,
) -> Result<(String, String), String> {
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("cannot watch the loopback listener: {e}"))?;
    let deadline = std::time::Instant::now() + wait;
    loop {
        if std::time::Instant::now() > deadline {
            return Err(format!(
                "no browser came back to the loopback redirect within {}s — run \
                 `eclipse mcp auth` again and finish the sign-in",
                wait.as_secs()
            ));
        }
        match listener.accept() {
            Ok((mut stream, _)) => {
                let head = read_request_head(&mut stream)?;
                let (code, state) = parse_callback(&head)?;
                let page = "<!doctype html><meta charset=\"utf-8\"><title>eclipse</title><p>\
                            Authorization complete. You can close this tab and go back to the \
                            terminal.</p>";
                let _ = std::io::Write::write_all(
                    &mut stream,
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{page}",
                        page.len()
                    )
                    .as_bytes(),
                );
                return Ok((code, state));
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(e) => return Err(format!("the loopback redirect errored: {e}")),
        }
    }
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

fn parse_callback(head: &str) -> Result<(String, String), String> {
    let line = head.lines().next().unwrap_or("");
    let path = line.split(' ').nth(1).unwrap_or("");
    let Some((_, query)) = path.split_once('?') else {
        return Err(
            "the callback carried no query — the browser was answered with something other than \
             the authorization redirect"
                .to_string(),
        );
    };
    let params = parse_query(query);
    if let Some(error) = params.get("error") {
        return Err(format!("the server refused the sign-in: {error}"));
    }
    let code = params
        .get("code")
        .filter(|c| !c.is_empty())
        .cloned()
        .ok_or("the callback carried no `code`")?;
    let state = params
        .get("state")
        .filter(|s| !s.is_empty())
        .cloned()
        .ok_or("the callback carried no `state`")?;
    Ok((code, state))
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
    let text = response
        .text()
        .await
        .map_err(|e| format!("POST {endpoint}: {e}"))?;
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
    })
}

/// Trade the refresh token for a new access token, in place: the file is rewritten with the
/// rotated pair, atomically and at 0600, before the caller replays the request that was refused.
///
/// This is the whole refresh story — one call per 401 that names `invalid_token`, made by the
/// request that was refused, with no loop around it. A second 401 after this returns is the
/// server's report, untouched. (Two calls refused at once could refresh twice; the file is written
/// atomically, so the worst case is one extra round trip, never a half-written credential.)
pub async fn refresh_token(client: &reqwest::Client, path: &Path) -> Result<TokenFile, String> {
    let file = read_token_file(path)?.ok_or_else(|| {
        format!(
            "{} is gone; run `eclipse mcp auth` to mint a new credential",
            path.display()
        )
    })?;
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
    };
    write_token_file(path, &fresh)?;
    Ok(fresh)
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
    let client = reqwest::Client::builder()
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
        "{base}{sep}response_type=code&client_id={client}&redirect_uri={redirect}&code_challenge={challenge}&code_challenge_method=S256&state={state}",
        base = meta.authorization_endpoint,
        client = percent_encode(&client_id),
        redirect = percent_encode(&redirect_uri),
        challenge = percent_encode(&challenge),
        state = percent_encode(&state),
    );
    (req.on_url)(&auth_url);
    let (code, got_state) = wait_for_callback(&listener, req.wait).await?;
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
