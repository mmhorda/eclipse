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

/// Send one `GET` and return the response head and body reader. Redirects are not followed:
/// whoever approved or configured this URL did not approve its redirect target.
///
/// Errors are plain sentences naming the host or the cause.
pub async fn get(
    url: &reqwest::Url,
    timeout: Duration,
    reach: Reach,
    headers: &[(&str, &str)],
) -> Result<reqwest::Response, String> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err("only http(s) URLs are allowed".into());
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
    }
    let client = builder.build().map_err(|e| e.to_string())?;
    let mut request = client.get(url.clone());
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    request.send().await.map_err(|e| e.to_string())
}
