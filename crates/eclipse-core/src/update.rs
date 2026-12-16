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
//! all. It also only runs for an install whose `install.json` can answer for its own channel — a
//! `commit` for a `source` install, a `version` for a `release` one — because without one there is
//! nothing to compare the answer to.
//!
//! The notice and the badge are two readings of one comparison. The notice happens once per
//! answer (`notified`); the badge is the comparison itself, [`behind`], and lasts as long as the
//! install is behind — which is why a surface that repaints asks [`Watch`] again instead of
//! remembering what it was told.

use crate::config::{state_dir, EnvFn, Track, UpdateCheck, UpdateConfig};
use crate::error::{Error, Result};
use crate::http::{self, Reach};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const MARKER_FILE: &str = "install.json";
pub const CACHE_FILE: &str = "update.json";

/// The public repository's latest commit on `main`, which is the branch releases are cut from.
/// GitHub answers with the bare id when asked for `application/vnd.github.sha`, and with a JSON
/// object carrying `sha` otherwise; both are understood so `[update] remote` can point at either
/// kind of server.
pub const DEFAULT_LATEST_URL: &str = "https://api.github.com/repos/mmhorda/eclipse/commits/main";

/// The same question about `develop`, for a source install that follows that track
/// (`[update] track = "develop"`): the commits that are coming, not the ones that were released.
pub const DEVELOP_LATEST_URL: &str = "https://api.github.com/repos/mmhorda/eclipse/commits/develop";

/// The commit question for a track: the branch the track names, unless the user pointed
/// `[update] remote` somewhere of their own — an explicit URL is the escape hatch, and a track
/// must not quietly reroute it.
fn latest_question(cfg: &UpdateConfig) -> (&str, Reach) {
    match cfg.remote.as_deref() {
        Some(remote) => (remote, Reach::Anywhere),
        None => match cfg.track {
            Track::Release => (DEFAULT_LATEST_URL, Reach::Public),
            Track::Develop => (DEVELOP_LATEST_URL, Reach::Public),
        },
    }
}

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

/// A release version: three numbers, and the pre-release suffix when a tag carries one.
///
/// The suffix is kept rather than dropped (`#772`). `0.3.0-rc.1` parsed as `0.3.0`, so an install on
/// the candidate was told it was current, and a mirror serving an rc tag looked like a full
/// release. Build metadata after `+` is not a pre-release and is dropped: two builds of one version
/// are the same version. It is dropped from the whole tag *before* the `-` is read, because a
/// metadata identifier may contain a hyphen (`0.24.5+build-1`) and that used to read as a
/// pre-release called `1` (`#1073`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    /// `rc.1`, `beta.2` — whatever followed the first `-`. `None` for a release.
    pub pre: Option<String>,
}

impl Version {
    /// `v0.2.1`, `0.2.1` or `0.3.0-rc.1`; anything else is `None` rather than a guess.
    pub fn parse(text: &str) -> Option<Version> {
        let text = text.trim();
        let text = text.strip_prefix('v').unwrap_or(text);
        // `+build7` is metadata, not ordering: two builds of one version are the same version. It
        // is cut from the *whole* tag before the `-` is read: a metadata identifier may carry a
        // hyphen (`0.24.5+build-1`), and splitting on `-` first made that a pre-release called `1`
        // which sorted below the release it builds (`#1073`).
        let text = text.split('+').next().unwrap_or(text);
        // The suffix is cut off *before* the dots are read: `0.3.0-rc.1` has three dots and four
        // segments, and splitting first made every pre-release an unparsable version rather than a
        // candidate one (`#772`).
        let (core, pre) = match text.split_once('-') {
            Some((core, rest)) => (core, Some(rest)),
            None => (text, None),
        };
        let pre = pre
            .map(|rest| rest.trim().to_string())
            .filter(|rest| !rest.is_empty());
        let mut parts = core.split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next()?.parse().ok()?;
        let patch = parts.next()?.parse().ok()?;
        if parts.next().is_some() {
            return None;
        }
        Some(Version {
            major,
            minor,
            patch,
            pre,
        })
    }
}

/// A pre-release sorts before the release it leads to, and two pre-releases of one version compare
/// segment by segment — `beta.2` before `rc.1`, which is the order the taggers use — with an
/// all-digit segment compared as a number, so `rc.10` is after `rc.2` rather than before it
/// (`#1073`).
impl Ord for Version {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        self.major
            .cmp(&other.major)
            .then(self.minor.cmp(&other.minor))
            .then(self.patch.cmp(&other.patch))
            .then_with(|| match (&self.pre, &other.pre) {
                (None, None) => Ordering::Equal,
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (Some(a), Some(b)) => compare_pre(a, b),
            })
    }
}

/// Pre-release order, semver-ish and deliberately small: split on `.`, compare two all-digit
/// segments as numbers and everything else as text. Reading `rc.10` and `rc.2` as strings put the
/// tenth candidate below the second, so an install on rc.2 was told rc.10 was the older build and
/// the update check could offer a downgrade (`#1073`).
fn compare_pre(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let mut left = a.split('.');
    let mut right = b.split('.');
    loop {
        match (left.next(), right.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) => {
                let order = match (x.parse::<u64>(), y.parse::<u64>()) {
                    (Ok(x), Ok(y)) => x.cmp(&y),
                    _ => x.cmp(y),
                };
                if order != Ordering::Equal {
                    return order;
                }
            }
        }
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        match &self.pre {
            Some(pre) => write!(f, "-{pre}"),
            None => Ok(()),
        }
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

/// One asset name is one path component. The name comes from the release JSON, which is written
/// by whoever holds the account the answer came from — a compromised account or a hostile
/// `[update] releases` mirror — so it is data from an untrusted side: `Path::join` with `../x` or
/// an absolute path leaves the work dir, and the fetch truncates that path *before* the checksum
/// is read (`#1061`). Refused at parse time, and again in the downloader.
pub fn is_one_file_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains('/') && !name.contains('\\')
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
    // `#1061`: the name is joined onto the work dir and the fetch creates that path, so a name
    // that is not one plain file name is a release this machine will not install from.
    if !is_one_file_name(&tarball_name) {
        return Err(format!(
            "{tag} names its tarball {tarball_name:?}, which is not one file name; refusing it"
        ));
    }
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
        .await
        .map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("{url} answered {}", resp.status()));
        }
        let mut body = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
            body.extend_from_slice(&chunk);
            if body.len() > cap {
                // Truncating silently cut the JSON in half and handed the parser the pieces, so
                // the person saw a serde error instead of "this answer is not a release list"
                // (`#426`).
                return Err(format!(
                    "{url} answered more than {} KB, which is not a release list or a commit id; \
                     nothing was read",
                    cap / 1024
                ));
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

/// Ask for the latest commit on the track's branch. One `GET` through [`http::get`], inside
/// [`CHECK_TIMEOUT`].
pub async fn fetch_latest(cfg: &UpdateConfig) -> std::result::Result<String, String> {
    let (raw, reach) = latest_question(cfg);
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
/// [`is_news`] behind the memo in [`NewsMemo`]: the same answer for the same pair, computed once.
fn is_news_cached(marker: &InstallMarker, installed: &str, latest: &str, memo: &NewsMemo) -> bool {
    let key = (installed.to_string(), latest.to_string());
    if let Ok(guard) = memo.slot.lock() {
        if let Some((cached, answer)) = guard.as_ref() {
            if *cached == key {
                return *answer;
            }
        }
    }
    let answer = is_news(marker, installed, latest);
    if let Ok(mut guard) = memo.slot.lock() {
        *guard = Some((key, answer));
    }
    answer
}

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

/// A newer version exists and the install has not taken it yet.
///
/// This is what a surface keeps on screen: a comparison, not an event. The same install stays
/// behind the same answer across any number of runs until `eclipse upgrade` rewrites
/// `install.json`, which is why it cannot be gated by the cache's `notified` field — that field
/// makes a line happen once, and the badge is a fact that lasts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Behind {
    /// What the install has, in the shape its channel compares: a version, or a short commit.
    pub installed: String,
    /// The newest answer, the same shape: a tag as the release names it, or a short commit.
    pub latest: String,
}

impl Behind {
    /// `0.6.1` or `3f2a1c9`: the badge names the version, not the tag's `v` and not the whole
    /// forty-character commit id.
    pub fn shown_latest(&self) -> String {
        Version::parse(&self.latest)
            .map(|v| v.to_string())
            .unwrap_or_else(|| self.latest.clone())
    }

    /// The badge as one line, for a surface with one colour to give it: the terminal's plain
    /// REPL, and anything that logs.
    pub fn line(&self) -> String {
        format!("↑ {} available · eclipse upgrade", self.shown_latest())
    }
}

/// The marker and the cache compared: `Some` exactly while the installed thing is behind the
/// cached answer. One rule, so the badge, the REPL, the dashboard and the gateway cannot
/// disagree about what "behind" means.
pub fn behind(marker: &InstallMarker, cache: &UpdateCache) -> Option<Behind> {
    behind_with(marker, cache, &NewsMemo::default())
}

/// One remembered `git merge-base` answer, keyed by the pair it was computed from.
///
/// The badge is read once a second by the full-screen interface and per command by the REPL, and
/// the answer for a given `(installed, latest)` pair never changes — but it used to be recomputed,
/// starting a `git` process on the render thread every second, which froze a frame on a slow or
/// locked checkout (`#772`). The memo lives in [`Watch`] because that is the surface that asks
/// repeatedly; the free [`behind`] keeps a fresh one, so a caller that asks once pays once.
#[derive(Debug, Default)]
pub struct NewsMemo {
    slot: std::sync::Mutex<Option<((String, String), bool)>>,
}

/// Compared by nothing: a memo is what a watch has remembered, not what it is. Two watches for one
/// state directory are the same watch whether or not one of them has an answer in hand.
impl PartialEq for NewsMemo {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for NewsMemo {}

fn behind_with(marker: &InstallMarker, cache: &UpdateCache, memo: &NewsMemo) -> Option<Behind> {
    let latest = cache.latest.as_deref()?;
    match Installed::of(marker)? {
        Installed::Commit(commit) => {
            is_news_cached(marker, &commit, latest, memo).then(|| Behind {
                installed: short(&commit).to_string(),
                latest: short(latest).to_string(),
            })
        }
        Installed::Version(version) => {
            // An answer that is not a version (an old commit id from a source install, a
            // captive portal) is not news rather than an error, exactly as the notice treats it.
            let newest = Version::parse(latest)?;
            (newest > version).then(|| Behind {
                installed: version.to_string(),
                latest: latest.trim().to_string(),
            })
        }
    }
}

/// How long an answer may stand before a surface that cannot refresh it stops repeating it. A
/// week is longer than either `[update] check` period, so only a machine that has stopped
/// asking reaches this.
pub const STALE_AFTER_SECS: u64 = 7 * 86_400;

/// What the dashboard renders: the cache's own numbers, with the comparison already made.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    /// The version (release install) or short commit (source install) the marker names.
    pub installed: Option<String>,
    /// The newest answer cached, in the same shape. `None` when nothing was ever cached.
    pub latest: Option<String>,
    /// Whether this install is behind *and* the answer is fresh enough to still mean it.
    pub behind: bool,
    /// Unix seconds of the last attempt, successful or not. `0` when never asked.
    pub checked_at: u64,
    pub channel: Option<Channel>,
}

/// Where a badge is read from, for a surface that asks more than once per process: the state
/// directory (the plain one, never a profile's — an install belongs to the machine user) and the
/// `[update]` section that decides whether there is anything to say. Reading it is two small
/// files, so a frame or a request may ask again rather than cache the answer in memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Watch {
    state: PathBuf,
    cfg: UpdateConfig,
    /// See [`NewsMemo`]: the badge is read every second, and the answer does not change.
    news: std::sync::Arc<NewsMemo>,
}

impl Watch {
    /// The watch for a process's own environment. `None` when the user asked not to be told
    /// (`check = "off"`) or when there is no state directory to look in: both mean no badge.
    pub fn for_env(env: EnvFn, cfg: &UpdateConfig) -> Option<Watch> {
        if cfg.check == UpdateCheck::Off {
            return None;
        }
        Some(Watch {
            state: state_dir(env)?,
            cfg: cfg.clone(),
            news: Default::default(),
        })
    }

    /// The watch for a process that resolved its own state directory — the gateway, whose
    /// environment is the unit's, not a shell's.
    pub fn at(state: PathBuf, cfg: &UpdateConfig) -> Watch {
        Watch {
            state,
            cfg: cfg.clone(),
            news: Default::default(),
        }
    }

    /// The badge as the files stand now, or `None` when there is nothing to say.
    pub fn read(&self) -> Option<Behind> {
        if self.cfg.check == UpdateCheck::Off {
            return None;
        }
        let marker = InstallMarker::load(&self.state.join(MARKER_FILE))
            .ok()
            .flatten()?;
        let cache = UpdateCache::load(&self.state.join(CACHE_FILE));
        behind_with(&marker, &cache, &self.news)
    }

    /// The same numbers, for a page: `checked_at` is kept so a stale claim can be recognised
    /// rather than shown, and the channel because the two channels upgrade differently.
    pub fn snapshot(&self, now_secs: u64) -> Snapshot {
        if self.cfg.check == UpdateCheck::Off {
            return Snapshot::default();
        }
        let marker = InstallMarker::load(&self.state.join(MARKER_FILE))
            .ok()
            .flatten();
        let cache = UpdateCache::load(&self.state.join(CACHE_FILE));
        // The same memo `read` uses: a dashboard tab polls this once a second, and a fresh
        // `NewsMemo` per call means a `git merge-base` per call — the freeze the memo exists to
        // prevent (#1431, #772).
        let behind = marker
            .as_ref()
            .and_then(|m| behind_with(m, &cache, &self.news));
        let fresh = now_secs.saturating_sub(cache.checked_at) <= STALE_AFTER_SECS;
        Snapshot {
            installed: behind
                .as_ref()
                .map(|b| b.installed.clone())
                .or_else(|| marker.as_ref().and_then(installed_text)),
            latest: behind
                .as_ref()
                .map(|b| b.latest.clone())
                .or_else(|| cache.latest.clone()),
            behind: behind.is_some() && fresh,
            checked_at: cache.checked_at,
            channel: marker.as_ref().map(|m| m.channel),
        }
    }
}

/// What the marker says it has, as a reader would write it: the version a release install
/// reports, or the short commit a source install was built from.
fn installed_text(marker: &InstallMarker) -> Option<String> {
    match Installed::of(marker)? {
        Installed::Commit(commit) => Some(short(&commit).to_string()),
        Installed::Version(version) => Some(version.to_string()),
    }
}

/// What one refresh did, for a caller that logs or tests it. `Behind` carries the badge, so a
/// caller that only renders does not have to ask the disk again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing was asked: `check = "off"`, no install marker, or the answer is still inside
    /// the period and the install is current.
    NotDue,
    Current,
    Behind(Behind),
    Failed(String),
}

/// Ask the repository, if the cache says it is time, and leave the answer where every reader
/// looks. This is what a long-lived process runs on its schedule: the CLI's per-run check and
/// the gateway's tick write the same `update.json`, so one of them answering spares the other
/// the request.
///
/// Nothing here installs anything: a version change is a decision, and a background timer is
/// not the place to make it.
pub async fn refresh(state: &Path, cfg: &UpdateConfig) -> Outcome {
    if cfg.check == UpdateCheck::Off {
        return Outcome::NotDue;
    }
    let Ok(Some(marker)) = InstallMarker::load(&state.join(MARKER_FILE)) else {
        return Outcome::NotDue;
    };
    let Some(installed) = Installed::of(&marker) else {
        return Outcome::NotDue;
    };
    let cache_path = state.join(CACHE_FILE);
    let mut cache = UpdateCache::load(&cache_path);
    let now = crate::session::now_ms() / 1000;
    if !cache.is_due(cfg.check, now) {
        return match behind(&marker, &cache) {
            Some(b) => Outcome::Behind(b),
            None => Outcome::NotDue,
        };
    }
    // The attempt is recorded before the question. A server that is down must not be asked on
    // every tick, and a process killed mid-request must not leave the next one asking either.
    cache.checked_at = now;
    cache.save(&cache_path);
    match ask_and_cache(state, cfg, &installed).await {
        Ok(_) => match behind(&marker, &UpdateCache::load(&cache_path)) {
            Some(b) => Outcome::Behind(b),
            None => Outcome::Current,
        },
        Err(why) => Outcome::Failed(why),
    }
}

/// The one question this module asks on a schedule, answered into the cache. Returns the
/// answer it wrote, which is what the caller's log line names.
async fn ask_and_cache(
    state: &Path,
    cfg: &UpdateConfig,
    installed: &Installed,
) -> std::result::Result<String, String> {
    let latest = match installed {
        Installed::Version(_) => fetch_release(cfg).await.map(|release| release.tag),
        Installed::Commit(_) => fetch_latest(cfg).await,
    }?;
    // Re-read before writing: another process may have recorded an attempt meanwhile, and its
    // `checked_at` is the one that keeps the next run quiet.
    let path = state.join(CACHE_FILE);
    let mut cache = UpdateCache::load(&path);
    cache.latest = Some(latest.clone());
    cache.save(&path);
    Ok(latest)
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

/// What a front door (`run`, the interactive interface) does about the notice: the line to say
/// once, if any, the badge, and the refresh that may still be in flight.
#[derive(Default)]
pub struct Check {
    /// The one-line notice, already marked as shown in the cache.
    pub notice: Option<String>,
    /// The badge as the disk stood when the run started. A surface that repaints reads its
    /// [`Watch`] again instead of this, so an answer that lands mid-run still shows up.
    pub badge: Option<Behind>,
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
        let cache_path = state.join(CACHE_FILE);
        let mut cache = UpdateCache::load(&cache_path);

        // The badge is the comparison; the notice is that comparison being said for the first
        // time, which is what `notified` still keeps to one line per answer. The badge itself
        // is not gated by it: an install that stays behind stays behind across every run.
        let badge = behind(&marker, &cache);
        let mut notice = None;
        if let Some(behind) = &badge {
            if cache.latest.as_deref() != cache.notified.as_deref() {
                notice = Some(format!(
                    "a newer eclipse is available ({}, installed {}): run `eclipse upgrade` \
                     \u{2014} this notice is `[update] check`, set it to \"off\" to stop it",
                    behind.latest, behind.installed
                ));
                cache.notified = cache.latest.clone();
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
            let state = state.clone();
            tokio::spawn(async move {
                let _ = ask_and_cache(&state, &cfg, &installed).await;
            })
        });
        Check {
            notice,
            badge,
            refresh,
        }
    }

    /// Give a refresh still in flight its chance to land before the process exits. It was
    /// started with the run, so after any real run this returns at once; the worst case is the
    /// deadline the request itself is limited to.
    pub async fn finish(self) {
        if let Some(handle) = self.refresh {
            // The check's own budget, not the download's: the module promises "a 2 s timeout" for
            // the one request made without being asked, and waiting out 20 s delayed every exit
            // once per period (`#772`).
            let _ = tokio::time::timeout(CHECK_TIMEOUT, handle).await;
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
            track: Track::Release,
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
            track: Track::Release,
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

    /// The track names a branch, and the question follows it — unless the person wrote a URL,
    /// which is the escape hatch a track must not quietly reroute.
    #[test]
    fn the_commit_question_follows_the_tracks_branch_unless_a_remote_was_set() {
        let asked = |track, remote: Option<&str>| {
            let cfg = UpdateConfig {
                check: UpdateCheck::Daily,
                track,
                remote: remote.map(str::to_string),
                releases: None,
            };
            latest_question(&cfg).0.to_string()
        };
        assert_eq!(asked(Track::Release, None), DEFAULT_LATEST_URL);
        assert_eq!(
            asked(Track::Develop, None),
            DEVELOP_LATEST_URL,
            "a develop checkout is asked about develop, never about main"
        );
        assert!(DEVELOP_LATEST_URL.ends_with("/commits/develop"));
        for track in [Track::Release, Track::Develop] {
            assert_eq!(
                asked(track, Some("http://mirror/latest")),
                "http://mirror/latest",
                "an explicit remote wins on either track"
            );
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
                patch: 1,
                pre: None
            })
        );
        assert_eq!(Version::parse(" 0.10.0 ").unwrap().to_string(), "0.10.0");
        assert!(Version::parse("v0.10.0") > Version::parse("v0.9.9"));
        assert!(Version::parse("v1.0.0") > Version::parse("v0.99.99"));
        // `#772`: a candidate is not the release. `0.3.0-rc.1` used to parse as `0.3.0`, so an
        // install on the rc was told it was current and a mirror's tag looked like a full release.
        let rc = Version::parse("v0.3.0-rc.1").unwrap();
        let release = Version::parse("v0.3.0").unwrap();
        assert!(rc < release, "a pre-release sorts before its release");
        assert!(rc < Version::parse("v0.3.1").unwrap());
        assert_eq!(rc.to_string(), "0.3.0-rc.1");
        assert!(
            Version::parse("0.3.0-rc.2").unwrap() > rc,
            "two candidates of one version order by their own text"
        );
        assert_eq!(
            Version::parse("0.3.0+build7").unwrap(),
            Version::parse("0.3.0").unwrap(),
            "build metadata is not a pre-release"
        );
        // `#1073`: a hyphen inside build metadata is not a pre-release boundary. `0.24.5+build-1`
        // read as pre-release `1` and sorted below the release it builds.
        let built = Version::parse("0.24.5+build-1").unwrap();
        assert_eq!(built, Version::parse("0.24.5").unwrap());
        assert!(built >= Version::parse("0.24.5").unwrap());
        assert_eq!(
            Version::parse("0.24.5-rc.1+build-7").unwrap().to_string(),
            "0.24.5-rc.1",
            "metadata is stripped from the whole tag, after the candidate suffix is read"
        );
        // Two candidates of one version compare by segment, numbers as numbers: rc.10 is after
        // rc.2, which string order got backwards.
        let rc2 = Version::parse("0.24.5-rc.2").unwrap();
        let rc10 = Version::parse("0.24.5-rc.10").unwrap();
        assert!(rc10 > rc2, "rc.10 is the later candidate");
        assert!(
            Version::parse("0.24.5-rc.9").unwrap() < rc10,
            "a two-digit segment is still a number"
        );
        assert!(
            Version::parse("0.24.5-beta.2").unwrap() < Version::parse("0.24.5-rc.1").unwrap(),
            "an alpha segment still compares as text"
        );
        for bad in [
            "", "v", "1", "1.2", "1.2.3.4", "v1.two.3",
            "main",
            // `v0.2.1-rc1.x` used to be here: a pre-release suffix is a candidate version, not a
            // bad one (`#772`), so it parses now.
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

    /// `#1061`: the asset name is joined onto the work dir, and the download truncates that path
    /// before the SHA256SUMS digest is read. A name that escapes the dir is refused at parse time.
    #[test]
    fn a_release_whose_tarball_name_leaves_the_work_dir_is_refused() {
        for name in [
            "../eclipse-v0.3.0-x86_64-unknown-linux-gnu.tar.gz",
            "sub/eclipse-v0.3.0-x86_64-unknown-linux-gnu.tar.gz",
            "/tmp/eclipse-v0.3.0-x86_64-unknown-linux-gnu.tar.gz",
        ] {
            let body = format!(
                r#"{{"tag_name":"v0.3.0","assets":[
                    {{"name":"{name}","browser_download_url":"https://x/linux"}},
                    {{"name":"{SUMS_NAME}","browser_download_url":"https://x/sums"}}]}}"#
            );
            let refused = parse_release(&body).unwrap_err();
            assert!(
                refused.contains("not one file name"),
                "expected a refusal for {name:?}, got {refused}"
            );
        }
        assert!(is_one_file_name(
            "eclipse-v0.3.0-x86_64-unknown-linux-gnu.tar.gz"
        ));
        for name in ["", ".", "..", "../x", "a/b", "a\\b"] {
            assert!(!is_one_file_name(name), "{name:?} is not one file name");
        }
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
            track: Track::Release,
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
            track: Track::Release,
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

    /// `#772`: the badge is read once a second, and the ancestry answer for one `(installed,
    /// latest)` pair never changes — but a `git` process was started for every read, on the render
    /// thread. The memo answers the second read without running git at all.
    #[test]
    fn the_ancestry_answer_is_remembered_rather_than_run_again() {
        let repo = tempfile::tempdir().unwrap();
        git(repo.path(), &["init", "-q"]);
        git(repo.path(), &["commit", "-q", "--allow-empty", "-m", "one"]);
        let old = git(repo.path(), &["rev-parse", "HEAD"]);
        git(repo.path(), &["commit", "-q", "--allow-empty", "-m", "two"]);
        let new = git(repo.path(), &["rev-parse", "HEAD"]);
        let mut marker = InstallMarker {
            channel: Channel::Source,
            prefix: "/x".into(),
            workspace: Some(repo.path().to_path_buf()),
            commit: Some(new.clone()),
            installed_at: "t".into(),
            build: None,
            version: None,
        };
        let cache = UpdateCache {
            latest: Some(old.clone()),
            ..UpdateCache::default()
        };
        let memo = NewsMemo::default();
        assert_eq!(
            behind_with(&marker, &cache, &memo),
            None,
            "`new` already contains what the answer calls latest: not news"
        );
        // The checkout is gone, so a second `git` run would answer "news". The memo does not ask.
        marker.workspace = None;
        assert_eq!(
            behind_with(&marker, &cache, &memo),
            None,
            "the remembered answer stands for the same pair"
        );
        assert!(
            behind_with(&marker, &cache, &NewsMemo::default()).is_some(),
            "a fresh memo asks again, and without a checkout the answer is news"
        );
    }

    /// `#1431`: the dashboard's `Snapshot` built a fresh `NewsMemo` for every call, so an open tab
    /// paid a `git merge-base` per poll while `Watch::read` paid one — the freeze `NewsMemo` exists
    /// to prevent (#772). Same shape as the memo test above: the checkout that produced the answer
    /// is gone, so a second `git` run would answer "news".
    #[test]
    fn a_snapshot_reads_the_answer_the_watch_already_has() {
        let repo = tempfile::tempdir().unwrap();
        git(repo.path(), &["init", "-q"]);
        git(repo.path(), &["commit", "-q", "--allow-empty", "-m", "one"]);
        let old = git(repo.path(), &["rev-parse", "HEAD"]);
        git(repo.path(), &["commit", "-q", "--allow-empty", "-m", "two"]);
        let new = git(repo.path(), &["rev-parse", "HEAD"]);

        let home = tempfile::tempdir().unwrap();
        let state = state_of(home.path());
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(
            state.join(MARKER_FILE),
            format!(
                r#"{{"channel":"source","prefix":"/x","workspace":"{}","commit":"{new}","installed_at":"t"}}"#,
                repo.path().display()
            ),
        )
        .unwrap();
        let now = now_secs();
        write_cache(home.path(), &old, now);
        let cfg = UpdateConfig {
            check: UpdateCheck::Daily,
            track: Track::Release,
            remote: None,
            releases: None,
        };

        let watch = Watch::at(state.clone(), &cfg);
        assert!(
            watch.read().is_none(),
            "the checkout shows the install already contains what the answer calls latest"
        );
        std::fs::remove_dir_all(repo.path()).unwrap();

        assert!(
            !watch.snapshot(now).behind,
            "a poll is the same question `read` answered, and must not ask git again"
        );
        assert!(
            Watch::at(state, &cfg).snapshot(now).behind,
            "a watch with no answer in hand does ask, and without a checkout the answer is news"
        );
    }

    /// A release answer for `tag`, as a static body a loopback server can hand back.
    fn release_body(tag: &str) -> &'static str {
        Box::leak(
            format!(
                r#"{{"tag_name":"{tag}","assets":[{{"name":"eclipse-{tag}{TARBALL_SUFFIX}","browser_download_url":"https://x/linux"}},{{"name":"{SUMS_NAME}","browser_download_url":"https://x/sums"}}]}}"#
            )
            .into_boxed_str(),
        )
    }

    /// The same run `one_run` makes, keeping the badge as well as the notice.
    async fn one_run_check(home: &Path, cfg: &UpdateConfig) -> (Option<String>, Option<Behind>) {
        let env = env_of(home);
        let check = Check::start(&env, cfg);
        let seen = (check.notice.clone(), check.badge.clone());
        check.finish().await;
        seen
    }

    fn state_of(home: &Path) -> PathBuf {
        home.join(".eclipse/state")
    }

    /// The file `eclipse upgrade` rewrites, for the test that moves an install forward.
    fn rewrite_marker_version(home: &Path, version: &str) {
        std::fs::write(
            state_of(home).join(MARKER_FILE),
            format!(
                r#"{{"channel":"release","prefix":"/x","installed_at":"2026-01-01T00:00:00Z","version":"{version}"}}"#
            ),
        )
        .unwrap();
    }

    fn write_cache(home: &Path, latest: &str, checked_at: u64) {
        let cache = UpdateCache {
            checked_at,
            latest: Some(latest.to_string()),
            notified: None,
        };
        cache.save(&state_of(home).join(CACHE_FILE));
    }

    fn now_secs() -> u64 {
        crate::session::now_ms() / 1000
    }

    /// The issue's headline: the notice is a one-shot, the badge is not. An install that stays
    /// behind says so on every run, and says it without asking again.
    #[tokio::test]
    async fn the_badge_lasts_across_runs_while_the_notice_is_only_said_once() {
        let (url, hits) = serve(release_body("v0.3.0"));
        let (home, cfg) = installed_release("0.2.0", &url);

        // The first run asks, and there is nothing cached to badge yet.
        assert_eq!(one_run_check(home.path(), &cfg).await, (None, None));
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // The second run says it, and shows it.
        let (notice, badge) = one_run_check(home.path(), &cfg).await;
        assert!(
            notice.expect("a notice").contains("v0.3.0"),
            "the notice still names the tag"
        );
        let badge = badge.expect("a badge");
        assert_eq!(badge.installed, "0.2.0");
        assert_eq!(
            badge.line(),
            "↑ 0.3.0 available · eclipse upgrade",
            "one version, without the tag's v"
        );

        // The third run is the whole point: the notice is spent, the badge is not.
        let (notice, badge) = one_run_check(home.path(), &cfg).await;
        assert_eq!(notice, None, "a notice happens once per answer");
        assert!(
            badge.is_some(),
            "a badge lasts as long as the install is behind"
        );
        assert_eq!(hits.load(Ordering::SeqCst), 1, "neither run asked again");
    }

    /// And it goes when the install moves, from the marker alone: no timer, no acknowledgement.
    #[tokio::test]
    async fn the_badge_clears_when_the_install_reaches_the_new_version() {
        let (url, _hits) = serve(release_body("v0.3.0"));
        let (home, cfg) = installed_release("0.2.0", &url);
        assert_eq!(one_run_check(home.path(), &cfg).await, (None, None));
        assert!(one_run_check(home.path(), &cfg).await.1.is_some());

        rewrite_marker_version(home.path(), "0.3.0");
        let env = env_of(home.path());
        let watch = Watch::for_env(&env, &cfg).expect("a watch");
        assert_eq!(watch.read(), None, "the upgrade is what clears it");
    }

    /// A source install has no version, so the badge names the short commit it was built from.
    #[test]
    fn a_source_install_badges_the_short_commit_it_has_never_seen() {
        let marker = InstallMarker {
            channel: Channel::Source,
            prefix: "/x".into(),
            workspace: None,
            commit: Some(OLD.into()),
            installed_at: "t".into(),
            build: None,
            version: None,
        };
        let cache = UpdateCache {
            checked_at: 1,
            latest: Some(NEW.into()),
            notified: Some(NEW.into()),
        };
        let badge = behind(&marker, &cache).expect("a badge");
        assert_eq!(badge.installed, "1111111");
        assert_eq!(badge.line(), "↑ 2222222 available · eclipse upgrade");
    }

    /// `check = "off"` is not "do not ask" — it is "do not tell me", so a cached answer from
    /// before the switch cannot bring the badge back on either surface.
    #[tokio::test]
    async fn check_off_produces_no_badge_even_from_a_cached_answer() {
        let (home, mut cfg) = installed_release("0.2.0", "http://127.0.0.1:1/latest");
        write_cache(home.path(), "v0.3.0", now_secs());
        cfg.check = UpdateCheck::Off;

        let env = env_of(home.path());
        assert!(Watch::for_env(&env, &cfg).is_none(), "nothing to watch");
        assert_eq!(Check::start(&env, &cfg).badge, None);

        // The dashboard asks the same question through a state directory it already resolved.
        let snapshot = Watch::at(state_of(home.path()), &cfg).snapshot(now_secs());
        assert!(
            !snapshot.behind,
            "the answer is there and must not be shown"
        );
        assert_eq!(snapshot.latest, None);
    }

    /// A gateway that has stopped asking must stop claiming: a week-old answer is a stale
    /// answer, and the page shows nothing rather than a version that may long since be gone.
    #[test]
    fn a_snapshot_stops_claiming_an_answer_older_than_a_week() {
        let (home, cfg) = installed_release("0.2.0", "http://127.0.0.1:1/latest");
        let now = now_secs();
        write_cache(home.path(), "v0.3.0", now - STALE_AFTER_SECS - 60);

        let snapshot = Watch::at(state_of(home.path()), &cfg).snapshot(now);
        assert!(!snapshot.behind, "eight days old is not a claim to make");
        assert_eq!(snapshot.installed.as_deref(), Some("0.2.0"));
        assert_eq!(
            snapshot.latest.as_deref(),
            Some("v0.3.0"),
            "the number is still reported, it is the claim that is withheld"
        );
        assert_eq!(snapshot.channel, Some(Channel::Release));

        // Inside the week, the same cache is the badge the CLI would show.
        write_cache(home.path(), "v0.3.0", now - 3600);
        let fresh = Watch::at(state_of(home.path()), &cfg).snapshot(now);
        assert!(fresh.behind);
        assert_eq!(fresh.checked_at, now - 3600);
    }

    /// The gateway's tick and the CLI's run share one cache: whoever asks first spares the
    /// other the request, which is what keeps three dashboard tabs from hammering GitHub.
    #[tokio::test]
    async fn a_scheduled_refresh_writes_the_cache_and_asks_once_a_period() {
        let (url, hits) = serve(release_body("v0.3.0"));
        let (home, cfg) = installed_release("0.2.0", &url);
        let state = state_of(home.path());

        match refresh(&state, &cfg).await {
            Outcome::Behind(badge) => assert_eq!(badge.latest, "v0.3.0"),
            other => panic!("expected a badge, got {other:?}"),
        }
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        let cache = UpdateCache::load(&state.join(CACHE_FILE));
        assert!(cache.checked_at > 0, "the attempt is recorded");
        assert_eq!(cache.latest.as_deref(), Some("v0.3.0"));

        // Inside the period: the answer is read, nothing is asked.
        assert!(matches!(refresh(&state, &cfg).await, Outcome::Behind(_)));
        assert_eq!(hits.load(Ordering::SeqCst), 1, "one request per period");
        assert_eq!(
            Watch::at(state.clone(), &cfg).read().map(|b| b.latest),
            Some("v0.3.0".to_string()),
            "and the CLI's reader sees exactly what the gateway wrote"
        );
    }

    /// A check that cannot reach the repository says why, and still counts as the period's
    /// attempt so a downed server is not asked on every tick.
    #[tokio::test]
    async fn a_refresh_that_fails_reports_it_and_records_the_attempt() {
        let (home, cfg) = installed_release("0.2.0", &dead_url());
        let state = state_of(home.path());
        match refresh(&state, &cfg).await {
            Outcome::Failed(why) => assert!(!why.is_empty(), "{why}"),
            other => panic!("expected a failure, got {other:?}"),
        }
        let cache = UpdateCache::load(&state.join(CACHE_FILE));
        assert!(cache.checked_at > 0, "a failure is still an attempt");
        assert_eq!(cache.latest, None);
        assert!(
            matches!(refresh(&state, &cfg).await, Outcome::NotDue),
            "and the next tick inside the period asks nothing"
        );
    }
}
