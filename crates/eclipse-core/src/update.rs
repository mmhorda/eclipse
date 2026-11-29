//! What an install knows about itself, and the notice that says a newer commit exists.
//!
//! Two files live in the state directory, next to the sessions but not in them:
//!
//! - `install.json`, written by `install.sh` (never by this crate): which channel the install
//!   came from, where its binaries and its checkout are, and the commit it was built from.
//!   `eclipse upgrade` and the notice both read it; neither writes it.
//! - `update.json`, written here: when the public repository was last asked and what it said.
//!
//! The notice is the only request this tool makes that is neither a model call nor something
//! the user asked for. It is bounded accordingly: at most one `GET` per `[update] check` period,
//! a 2 s timeout, no credentials, every failure silent, and `check = "off"` makes no request at
//! all. It also only runs for an install that has an `install.json` with a commit, because
//! without one there is nothing to compare the answer to.

use crate::config::{state_dir, EnvFn, UpdateCheck, UpdateConfig};
use crate::error::{Error, Result};
use crate::http::{self, Reach};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const MARKER_FILE: &str = "install.json";
pub const CACHE_FILE: &str = "update.json";

/// The public repository's latest commit on `main`. GitHub answers with the bare id when asked
/// for `application/vnd.github.sha`, and with a JSON object carrying `sha` otherwise; both are
/// understood so `[update] remote` can point at either kind of server.
pub const DEFAULT_LATEST_URL: &str = "https://api.github.com/repos/mmhorda/eclipse/commits/main";

/// The newest release. A `release` install compares a tag with a version, not a commit with a
/// commit, so it asks a different question; the answer carries the tag and the asset URLs that
/// `eclipse upgrade` downloads from, which is why a mirror can stand in for GitHub here too.
pub const DEFAULT_RELEASES_URL: &str =
    "https://api.github.com/repos/mmhorda/eclipse/releases/latest";

/// The one asset a Linux install can use. Named rather than guessed from `uname`: a release with
/// no matching asset is a refusal that lists what the release does carry.
pub const TARBALL_SUFFIX: &str = "-x86_64-unknown-linux-gnu.tar.gz";

/// The asset that says which bytes the tarball should be.
pub const SUMS_NAME: &str = "SHA256SUMS";

/// A release answer is a tag, a page and a handful of assets; a body larger than this is
/// something else.
const MAX_RELEASE_BYTES: usize = 64 * 1024;

/// Asking for a release is two round trips' worth of latency on a bad day, not a 2 s notice.
pub const RELEASE_TIMEOUT: Duration = Duration::from_secs(20);

/// The whole budget for one check: name resolution, connect, and reading the answer.
pub const CHECK_TIMEOUT: Duration = Duration::from_secs(2);

/// An answer longer than this is not a commit id; reading stops here.
const MAX_ANSWER_BYTES: usize = 8 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Channel {
    /// Built from a checkout by `install.sh`. Upgraded by `git pull` and a rebuild.
    Source,
    /// Installed from an unpacked release tarball. Upgraded by downloading the next tag's
    /// tarball and swapping the binaries in place.
    Release,
}

impl Channel {
    pub fn label(self) -> &'static str {
        match self {
            Channel::Source => "source",
            Channel::Release => "release",
        }
    }
}

/// A release version: three numbers, no pre-release. The workflow refuses a tag that disagrees
/// with `Cargo.toml`, and `Cargo.toml` carries no pre-release, so a fourth field would be a
/// parser nobody can reach from a real release.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl Version {
    /// `v0.2.1` or `0.2.1`; anything else is `None` rather than a guess.
    pub fn parse(text: &str) -> Option<Version> {
        let text = text.trim();
        let text = text.strip_prefix('v').unwrap_or(text);
        let mut parts = text.split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next()?.parse().ok()?;
        // A suffix on the last number is dropped: it is not part of what orders two releases,
        // and no tag that survives the release workflow carries one.
        let patch = parts.next()?.split(['-', '+']).next()?.parse().ok()?;
        if parts.next().is_some() {
            return None;
        }
        Some(Version {
            major,
            minor,
            patch,
        })
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// One release, as the API describes it: enough to fetch and verify the one asset this machine
/// can use, and nothing else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    /// The tag, `v` included, because that is how the release is named.
    pub tag: String,
    pub version: Version,
    pub tarball_url: String,
    pub tarball_name: String,
    pub sums_url: String,
    /// The release page, for a message that has to say what a major jump contains.
    pub page: Option<String>,
}

/// Read a release answer. The assets are the API's, not a URL built from a template: a tag can
/// be republished, an asset name can change with the platform rule, and a mirror answers the
/// same shape with its own URLs.
pub fn parse_release(body: &str) -> std::result::Result<Release, String> {
    let value: serde_json::Value =
        serde_json::from_str(body).map_err(|e| format!("not a release object: {e}"))?;
    let tag = value
        .get("tag_name")
        .and_then(|v| v.as_str())
        .ok_or("the answer carries no tag_name")?
        .trim()
        .to_string();
    let version =
        Version::parse(&tag).ok_or_else(|| format!("tag {tag:?} is not vMAJOR.MINOR.PATCH"))?;
    let assets = value
        .get("assets")
        .and_then(|v| v.as_array())
        .ok_or("the answer carries no assets")?;
    let find = |want: &dyn Fn(&str) -> bool| -> Option<(String, String)> {
        assets.iter().find_map(|a| {
            let name = a.get("name")?.as_str()?;
            if !want(name) {
                return None;
            }
            let url = a.get("browser_download_url")?.as_str()?.to_string();
            Some((name.to_string(), url))
        })
    };
    let (tarball_name, tarball_url) = find(&|n| n.ends_with(TARBALL_SUFFIX)).ok_or_else(|| {
        format!(
            "{tag} has no {TARBALL_SUFFIX} asset (it carries: {})",
            asset_names(assets)
        )
    })?;
    let sums_url = find(&|n| n == SUMS_NAME)
        .map(|(_, url)| url)
        .ok_or_else(|| {
            format!("{tag} has no {SUMS_NAME} asset, so a download could not be checked")
        })?;
    Ok(Release {
        tag,
        version,
        tarball_url,
        tarball_name,
        sums_url,
        page: value
            .get("html_url")
            .and_then(|v| v.as_str())
            .map(str::to_string),
    })
}

fn asset_names(assets: &[serde_json::Value]) -> String {
    let names: Vec<&str> = assets
        .iter()
        .filter_map(|a| a.get("name").and_then(|n| n.as_str()))
        .collect();
    if names.is_empty() {
        "nothing".to_string()
    } else {
        names.join(", ")
    }
}

/// `<state>/install.json`: what `install.sh` recorded.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct InstallMarker {
    pub channel: Channel,
    /// Where the binaries live: `<prefix>/bin/eclipse`.
    pub prefix: PathBuf,
    /// The checkout that was built. Recorded rather than derived from `prefix`, because the
    /// two have nothing to do with each other: `--prefix /usr/local` says where the binaries
    /// went, not where the sources are. `None` for a release install, which has no checkout.
    #[serde(default)]
    pub workspace: Option<PathBuf>,
    /// `git rev-parse HEAD` of the checkout at install time; `None` for an install that had no
    /// git checkout, such as an unpacked tarball.
    #[serde(default)]
    pub commit: Option<String>,
    /// RFC 3339, UTC.
    pub installed_at: String,
    /// `release` or `debug`: which cargo profile `install.sh` built, so an upgrade installs
    /// the same kind rather than quietly switching.
    #[serde(default)]
    pub build: Option<String>,
    /// The version the binaries report, without the `v`. Written for both channels: it is what
    /// a release install compares against a newer tag, and what a refusal can name when the
    /// marker is older than this field.
    #[serde(default)]
    pub version: Option<String>,
}

impl InstallMarker {
    /// Where the marker is, or `None` when HOME and the XDG variables leave no state directory.
    ///
    /// Always the plain state directory, never a profile's: an install belongs to the machine
    /// user, not to a profile, and `install.sh` has no notion of profiles.
    pub fn path(env: EnvFn) -> Option<PathBuf> {
        state_dir(env).map(|d| d.join(MARKER_FILE))
    }

    /// Read the marker at `path`. `None` means there is no such file, which is a state to report
    /// (the caller says what to do), not an error; a file that is there but unreadable or not
    /// understood is an error naming the file.
    pub fn load(path: &Path) -> Result<Option<InstallMarker>> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Error::io(path, e)),
        };
        serde_json::from_str(&text)
            .map(Some)
            .map_err(|e| Error::Parse {
                path: path.to_path_buf(),
                message: format!("{e} (run install.sh again to rewrite it)"),
            })
    }
}

/// `<state>/update.json`: the last time the repository was asked, and what it said.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdateCache {
    /// Unix seconds of the last *attempt*. A failure counts: a server that is down is not asked
    /// again until the period is up, or every run would pay for the question.
    pub checked_at: u64,
    /// The latest commit the last successful answer named.
    pub latest: Option<String>,
    /// The commit the notice was last printed for, so it is said once and not on every run.
    pub notified: Option<String>,
}

impl UpdateCache {
    /// A missing or unreadable cache is an empty one: it only ever saves a request.
    pub fn load(path: &Path) -> UpdateCache {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    /// Best effort and atomic (write beside, rename over): a cache that cannot be written
    /// costs a request next time, and must not cost a run.
    pub fn save(&self, path: &Path) {
        let Ok(text) = serde_json::to_string_pretty(self) else {
            return;
        };
        if let Some(dir) = path.parent() {
            if std::fs::create_dir_all(dir).is_err() {
                return;
            }
        }
        let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
        if std::fs::write(&tmp, text + "\n").is_err() || std::fs::rename(&tmp, path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }

    /// Whether the repository should be asked now.
    pub fn is_due(&self, check: UpdateCheck, now_secs: u64) -> bool {
        match check.period_secs() {
            None => false,
            Some(period) => now_secs.saturating_sub(self.checked_at) >= period,
        }
    }
}

/// A commit id out of an answer: the whole body, or a JSON object's `sha`.
pub fn parse_latest(body: &str) -> Option<String> {
    let is_id = |s: &str| matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit());
    let bare = body.trim();
    if is_id(bare) {
        return Some(bare.to_ascii_lowercase());
    }
    let value: serde_json::Value = serde_json::from_str(bare).ok()?;
    let sha = value.get("sha")?.as_str()?.trim();
    is_id(sha).then(|| sha.to_ascii_lowercase())
}

/// One `GET`, read to a cap, inside one deadline. Both questions this module asks go through
/// here so a mirror, a proxy and a captive portal behave identically for each of them.
async fn get_body(
    raw: &str,
    reach: Reach,
    accept: &str,
    timeout: Duration,
    cap: usize,
) -> std::result::Result<String, String> {
    let url = reqwest::Url::parse(raw).map_err(|e| format!("{raw:?}: {e}"))?;
    let user_agent = format!("eclipse/{}", env!("CARGO_PKG_VERSION"));
    let ask = async {
        let mut resp = http::get(
            &url,
            timeout,
            reach,
            &[("Accept", accept), ("User-Agent", &user_agent)],
        )
        .await?;
        if !resp.status().is_success() {
            return Err(format!("{url} answered {}", resp.status()));
        }
        let mut body = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
            body.extend_from_slice(&chunk);
            if body.len() > cap {
                break;
            }
        }
        Ok(String::from_utf8_lossy(&body).into_owned())
    };
    tokio::time::timeout(timeout, ask)
        .await
        .unwrap_or_else(|_| {
            Err(format!(
                "{url} did not answer within {} s",
                timeout.as_secs()
            ))
        })
}

/// Ask for the latest commit. One `GET` through [`http::get`], inside [`CHECK_TIMEOUT`].
pub async fn fetch_latest(cfg: &UpdateConfig) -> std::result::Result<String, String> {
    let (raw, reach) = match cfg.remote.as_deref() {
        Some(r) => (r, Reach::Anywhere),
        None => (DEFAULT_LATEST_URL, Reach::Public),
    };
    let body = get_body(
        raw,
        reach,
        "application/vnd.github.sha",
        CHECK_TIMEOUT,
        MAX_ANSWER_BYTES,
    )
    .await?;
    parse_latest(&body).ok_or_else(|| format!("{raw} did not answer with a commit id"))
}

/// Ask for the newest release, through the same `GET`. `[update] releases` is the user's URL, so
/// it may be a host on their own network, exactly like `[update] remote`.
pub async fn fetch_release(cfg: &UpdateConfig) -> std::result::Result<Release, String> {
    let (raw, reach) = match cfg.releases.as_deref() {
        Some(r) => (r, Reach::Anywhere),
        None => (DEFAULT_RELEASES_URL, Reach::Public),
    };
    let body = get_body(
        raw,
        reach,
        "application/vnd.github+json",
        RELEASE_TIMEOUT,
        MAX_RELEASE_BYTES,
    )
    .await?;
    parse_release(&body).map_err(|e| format!("{raw}: {e}"))
}

/// Whether `latest` is something the install does not already contain.
///
/// Different ids are not enough: an install built from a commit *ahead* of the public branch
/// (a fork, unpushed work) would be told to "update" backwards. When the recorded checkout
/// still has the commit and it is an ancestor of what was installed, it is not news. Anything
/// this cannot establish — no checkout, no git, a commit the checkout has never seen — is news.
fn is_news(marker: &InstallMarker, installed: &str, latest: &str) -> bool {
    if latest == installed {
        return false;
    }
    let Some(workspace) = &marker.workspace else {
        return true;
    };
    let contains = std::process::Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args(["merge-base", "--is-ancestor", latest, installed])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    !contains
}

/// A release install answers with a tag, and the comparison is the version, so an answer that is
/// not a version (an older cached commit id, a captive portal) is not news rather than an error.
fn version_is_news(installed: &Version, latest: &str) -> bool {
    Version::parse(latest).is_some_and(|l| l > *installed)
}

/// What the marker says is installed, in the shape that channel compares. A marker that cannot
/// answer for its own channel has nothing to check against, and the notice stays silent.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Installed {
    /// A source install: a commit id, compared with the branch's head.
    Commit(String),
    /// A release install: a version, compared with the newest tag.
    Version(Version),
}

impl Installed {
    fn of(marker: &InstallMarker) -> Option<Installed> {
        match marker.channel {
            Channel::Source => marker
                .commit
                .clone()
                .filter(|c| !c.is_empty())
                .map(Installed::Commit),
            Channel::Release => marker
                .version
                .as_deref()
                .and_then(Version::parse)
                .map(Installed::Version),
        }
    }
}

/// The marker's `installed_at`: RFC 3339 in UTC, the same shape `install.sh` writes with
/// `date -u`, so the two cannot disagree about what a timestamp looks like.
pub fn rfc3339_utc(ms: u64) -> String {
    let secs = ms / 1000;
    let (y, m, d) = crate::cron::civil_from_days((secs / 86_400) as i64);
    let rem = secs % 86_400;
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

fn short(id: &str) -> &str {
    id.get(..7).unwrap_or(id)
}

/// What a front door (`run`, the interactive interface) does about the notice: the line to
/// print now, if any, and the refresh that may still be in flight.
#[derive(Default)]
pub struct Check {
    /// The one-line notice, already marked as shown in the cache.
    pub notice: Option<String>,
    refresh: Option<tokio::task::JoinHandle<()>>,
}

impl Check {
    /// Never started anything: `[update] check = "off"`, no install marker, or nothing due.
    pub fn idle() -> Check {
        Check::default()
    }

    /// Start the notice for this run. Never fails and never waits: the line printed comes from
    /// what an earlier run cached, and a refresh, if one is due, runs in the background.
    /// Needs a tokio runtime.
    pub fn start(env: EnvFn, cfg: &UpdateConfig) -> Check {
        if cfg.check == UpdateCheck::Off {
            return Check::idle();
        }
        let Some(state) = state_dir(env) else {
            return Check::idle();
        };
        let Ok(Some(marker)) = InstallMarker::load(&state.join(MARKER_FILE)) else {
            return Check::idle();
        };
        let Some(installed) = Installed::of(&marker) else {
            return Check::idle();
        };
        let by_tag = matches!(installed, Installed::Version(_));
        let cache_path = state.join(CACHE_FILE);
        let mut cache = UpdateCache::load(&cache_path);

        let mut notice = None;
        if let Some(latest) = cache.latest.clone() {
            let news = match &installed {
                Installed::Commit(commit) => is_news(&marker, commit, &latest),
                Installed::Version(version) => version_is_news(version, &latest),
            };
            if news && cache.notified.as_deref() != Some(latest.as_str()) {
                notice = Some(match &installed {
                    Installed::Commit(commit) => format!(
                        "a newer eclipse is available ({}, installed {}): run `eclipse upgrade` \
                         \u{2014} this notice is `[update] check`, set it to \"off\" to stop it",
                        short(&latest),
                        short(commit)
                    ),
                    Installed::Version(version) => format!(
                        "a newer eclipse is available ({latest}, installed {version}): run \
                         `eclipse upgrade` \u{2014} this notice is `[update] check`, set it to \
                         \"off\" to stop it"
                    ),
                });
                cache.notified = Some(latest);
            }
        }

        let now = crate::session::now_ms() / 1000;
        let due = cache.is_due(cfg.check, now);
        if due {
            cache.checked_at = now;
        }
        if notice.is_some() || due {
            cache.save(&cache_path);
        }

        let refresh = due.then(|| {
            let cfg = cfg.clone();
            tokio::spawn(async move {
                let answer = if by_tag {
                    fetch_release(&cfg).await.map(|release| release.tag)
                } else {
                    fetch_latest(&cfg).await
                };
                if let Ok(latest) = answer {
                    // Re-read: a run that finished meanwhile may have marked the notice shown.
                    let mut cache = UpdateCache::load(&cache_path);
                    cache.latest = Some(latest);
                    cache.save(&cache_path);
                }
            })
        });
        Check { notice, refresh }
    }

    /// Give a refresh still in flight its chance to land before the process exits. It was
    /// started with the run, so after any real run this returns at once; the worst case is the
    /// deadline the request itself is limited to.
    pub async fn finish(self) {
        if let Some(handle) = self.refresh {
            let _ = tokio::time::timeout(RELEASE_TIMEOUT, handle).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    const OLD: &str = "1111111111111111111111111111111111111111";
    const NEW: &str = "2222222222222222222222222222222222222222";

    /// A loopback server that answers every request with `body` and counts them.
    fn serve(body: &'static str) -> (String, Arc<AtomicUsize>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/latest", listener.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let counted = hits.clone();
        std::thread::spawn(move || {
            while let Ok((mut s, _)) = listener.accept() {
                counted.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 2048];
                let _ = s.read(&mut buf);
                let _ = write!(
                    s,
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        (url, hits)
    }

    /// A URL nothing listens on.
    fn dead_url() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/latest", listener.local_addr().unwrap());
        drop(listener);
        url
    }

    /// A state directory holding a marker for an install built from `OLD`.
    fn installed(remote: &str, check: UpdateCheck) -> (tempfile::TempDir, UpdateConfig) {
        let home = tempfile::tempdir().unwrap();
        let state = home.path().join(".eclipse/state");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(
            state.join(MARKER_FILE),
            format!(
                r#"{{"channel":"source","prefix":"/x","commit":"{OLD}","installed_at":"2026-01-01T00:00:00Z"}}"#
            ),
        )
        .unwrap();
        let cfg = UpdateConfig {
            check,
            remote: Some(remote.to_string()),
            releases: None,
        };
        (home, cfg)
    }

    fn env_of(home: &Path) -> impl Fn(&str) -> Option<String> {
        let home = home.to_string_lossy().into_owned();
        move |k| (k == "HOME").then(|| home.clone())
    }

    async fn one_run(home: &Path, cfg: &UpdateConfig) -> Option<String> {
        let env = env_of(home);
        let check = Check::start(&env, cfg);
        let notice = check.notice.clone();
        check.finish().await;
        notice
    }

    #[tokio::test]
    async fn the_latest_commit_is_asked_once_per_period_and_the_notice_is_said_once() {
        let (url, hits) = serve(NEW);
        let (home, cfg) = installed(&url, UpdateCheck::Daily);

        // The first run has nothing cached to say, but it asks.
        assert_eq!(one_run(home.path(), &cfg).await, None);
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // The second run says it, from the cache, without asking again.
        let line = one_run(home.path(), &cfg).await.expect("a notice");
        assert!(
            line.contains("2222222") && line.contains("eclipse upgrade"),
            "{line}"
        );
        assert!(
            line.contains("off"),
            "it says how to turn itself off: {line}"
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "one request across two runs"
        );

        // And only once.
        assert_eq!(one_run(home.path(), &cfg).await, None);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_server_that_is_down_is_silent_and_is_not_asked_again_within_the_period() {
        let (home, cfg) = installed(&dead_url(), UpdateCheck::Daily);
        assert_eq!(one_run(home.path(), &cfg).await, None);
        let cache = UpdateCache::load(&home.path().join(".eclipse/state").join(CACHE_FILE));
        assert!(cache.checked_at > 0, "the attempt is recorded");
        assert_eq!(cache.latest, None);
        assert!(!cache.is_due(UpdateCheck::Daily, cache.checked_at + 60));
        assert_eq!(one_run(home.path(), &cfg).await, None);
    }

    #[tokio::test]
    async fn an_answer_that_is_not_a_commit_id_is_never_cached_as_one() {
        let (url, hits) = serve("<html>captive portal</html>");
        let (home, cfg) = installed(&url, UpdateCheck::Daily);
        assert_eq!(one_run(home.path(), &cfg).await, None);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        let cache = UpdateCache::load(&home.path().join(".eclipse/state").join(CACHE_FILE));
        assert_eq!(cache.latest, None);
    }

    #[tokio::test]
    async fn check_off_makes_no_request_and_writes_nothing() {
        let (url, hits) = serve(NEW);
        let (home, cfg) = installed(&url, UpdateCheck::Off);
        assert_eq!(one_run(home.path(), &cfg).await, None);
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        assert!(!home.path().join(".eclipse/state").join(CACHE_FILE).exists());
    }

    #[tokio::test]
    async fn a_run_with_no_install_marker_makes_no_request() {
        let (url, hits) = serve(NEW);
        let home = tempfile::tempdir().unwrap();
        let cfg = UpdateConfig {
            check: UpdateCheck::Daily,
            remote: Some(url),
            releases: None,
        };
        assert_eq!(one_run(home.path(), &cfg).await, None);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "nothing to compare with, nothing asked"
        );
    }

    #[test]
    fn a_commit_id_is_read_from_a_bare_body_or_a_json_sha_and_nothing_else() {
        assert_eq!(parse_latest(&format!("{NEW}\n")).as_deref(), Some(NEW));
        assert_eq!(
            parse_latest(&format!(
                r#"{{"sha":"{}","commit":{{}}}}"#,
                NEW.to_uppercase()
            ))
            .as_deref(),
            Some(NEW)
        );
        for bad in ["", "main", "abc123", r#"{"sha":"nope"}"#, "<html></html>"] {
            assert_eq!(parse_latest(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_marker_that_is_missing_is_none_and_one_that_is_broken_names_its_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(MARKER_FILE);
        assert_eq!(InstallMarker::load(&path).unwrap(), None);
        std::fs::write(
            &path,
            r#"{"channel":"carrier-pigeon","prefix":"/x","installed_at":"t"}"#,
        )
        .unwrap();
        let err = InstallMarker::load(&path).unwrap_err().to_string();
        assert!(
            err.contains("install.json") && err.contains("carrier-pigeon"),
            "{err}"
        );
    }

    #[test]
    fn a_marker_from_a_tarball_install_has_no_commit_and_no_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(MARKER_FILE);
        std::fs::write(
            &path,
            r#"{"channel":"source","prefix":"/p","workspace":null,"commit":null,"installed_at":"2026-01-01T00:00:00Z"}"#,
        )
        .unwrap();
        let m = InstallMarker::load(&path).unwrap().unwrap();
        assert_eq!((m.commit, m.workspace), (None, None));
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn a_release_version_is_three_numbers_and_orders_by_them() {
        assert_eq!(
            Version::parse("v0.2.1"),
            Some(Version {
                major: 0,
                minor: 2,
                patch: 1
            })
        );
        assert_eq!(Version::parse(" 0.10.0 ").unwrap().to_string(), "0.10.0");
        assert!(Version::parse("v0.10.0") > Version::parse("v0.9.9"));
        assert!(Version::parse("v1.0.0") > Version::parse("v0.99.99"));
        for bad in [
            "",
            "v",
            "1",
            "1.2",
            "1.2.3.4",
            "v1.two.3",
            "main",
            "v0.2.1-rc1.x",
        ] {
            assert_eq!(Version::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_release_answer_names_the_linux_tarball_and_its_sums_or_says_what_it_carries() {
        let body = format!(
            r#"{{
                "tag_name": "v0.3.0",
                "html_url": "https://example.invalid/releases/v0.3.0",
                "assets": [
                    {{"name": "eclipse-v0.3.0-aarch64-apple-darwin.tar.gz", "browser_download_url": "https://x/mac"}},
                    {{"name": "eclipse-v0.3.0-x86_64-unknown-linux-gnu.tar.gz", "browser_download_url": "https://x/linux"}},
                    {{"name": "{SUMS_NAME}", "browser_download_url": "https://x/sums"}}
                ]
            }}"#
        );
        let release = parse_release(&body).expect("a release");
        assert_eq!(release.version.to_string(), "0.3.0");
        assert_eq!(release.tarball_url, "https://x/linux");
        assert_eq!(release.sums_url, "https://x/sums");
        assert_eq!(
            release.page.as_deref(),
            Some("https://example.invalid/releases/v0.3.0")
        );

        // No Linux asset: the refusal lists what the release does carry, which is what makes it
        // actionable rather than a bare "not found".
        let missing = parse_release(
            r#"{"tag_name":"v0.3.0","assets":[{"name":"eclipse-v0.3.0-aarch64-apple-darwin.tar.gz","browser_download_url":"https://x/mac"}]}"#,
        )
        .unwrap_err();
        assert!(
            missing.contains("no") && missing.contains("darwin"),
            "{missing}"
        );

        // A tag that is not a version at all is refused by name, not parsed into nonsense.
        let bad_tag = parse_release(r#"{"tag_name":"nightly","assets":[]}"#).unwrap_err();
        assert!(bad_tag.contains("nightly"), "{bad_tag}");
    }

    /// A state directory holding a release marker, and a config whose release question points at
    /// `url`.
    fn installed_release(version: &str, url: &str) -> (tempfile::TempDir, UpdateConfig) {
        let home = tempfile::tempdir().unwrap();
        let state = home.path().join(".eclipse/state");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(
            state.join(MARKER_FILE),
            format!(
                r#"{{"channel":"release","prefix":"/x","workspace":null,"commit":null,"installed_at":"2026-01-01T00:00:00Z","build":"release","version":"{version}"}}"#
            ),
        )
        .unwrap();
        let cfg = UpdateConfig {
            check: UpdateCheck::Daily,
            remote: None,
            releases: Some(url.to_string()),
        };
        (home, cfg)
    }

    #[tokio::test]
    async fn a_release_install_is_told_about_a_newer_tag_by_version_and_only_once() {
        let body: &'static str = Box::leak(
            format!(
                r#"{{"tag_name":"v0.3.0","assets":[{{"name":"eclipse-v0.3.0{TARBALL_SUFFIX}","browser_download_url":"https://x/linux"}},{{"name":"{SUMS_NAME}","browser_download_url":"https://x/sums"}}]}}"#
            )
            .into_boxed_str(),
        );
        let (url, hits) = serve(body);
        let (home, cfg) = installed_release("0.2.0", &url);

        // The first run asks; the notice comes from the second run's cache.
        assert_eq!(one_run(home.path(), &cfg).await, None);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        let line = one_run(home.path(), &cfg).await.expect("a notice");
        assert!(
            line.contains("v0.3.0") && line.contains("0.2.0") && line.contains("eclipse upgrade"),
            "{line}"
        );
        assert_eq!(one_run(home.path(), &cfg).await, None, "said once");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_release_install_on_the_newest_tag_is_silent() {
        let body: &'static str = Box::leak(
            format!(
                r#"{{"tag_name":"v0.2.0","assets":[{{"name":"eclipse-v0.2.0{TARBALL_SUFFIX}","browser_download_url":"https://x/linux"}},{{"name":"{SUMS_NAME}","browser_download_url":"https://x/sums"}}]}}"#
            )
            .into_boxed_str(),
        );
        let (url, _hits) = serve(body);
        let (home, cfg) = installed_release("0.2.0", &url);
        assert_eq!(one_run(home.path(), &cfg).await, None);
        assert_eq!(one_run(home.path(), &cfg).await, None, "never a notice");
    }

    #[tokio::test]
    async fn a_release_marker_with_no_version_asks_nothing() {
        let (url, hits) = serve("{}");
        let home = tempfile::tempdir().unwrap();
        let state = home.path().join(".eclipse/state");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(
            state.join(MARKER_FILE),
            r#"{"channel":"release","prefix":"/x","installed_at":"t"}"#,
        )
        .unwrap();
        let cfg = UpdateConfig {
            check: UpdateCheck::Daily,
            remote: None,
            releases: Some(url),
        };
        assert_eq!(one_run(home.path(), &cfg).await, None);
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_commit_the_install_already_contains_is_not_news_and_one_it_has_never_seen_is() {
        let repo = tempfile::tempdir().unwrap();
        git(repo.path(), &["init", "-q"]);
        git(repo.path(), &["commit", "-q", "--allow-empty", "-m", "one"]);
        let first = git(repo.path(), &["rev-parse", "HEAD"]);
        git(repo.path(), &["commit", "-q", "--allow-empty", "-m", "two"]);
        let second = git(repo.path(), &["rev-parse", "HEAD"]);
        let marker = InstallMarker {
            channel: Channel::Source,
            prefix: "/x".into(),
            workspace: Some(repo.path().to_path_buf()),
            commit: Some(second.clone()),
            installed_at: "t".into(),
            build: None,
            version: None,
        };
        assert!(!is_news(&marker, &second, &second));
        assert!(
            !is_news(&marker, &second, &first),
            "an older commit is not an update"
        );
        assert!(is_news(&marker, &first, &second), "a newer one is");
        assert!(
            is_news(&marker, &second, NEW),
            "so is one this checkout has never seen"
        );
    }
}
