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
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const MARKER_FILE: &str = "install.json";
pub const CACHE_FILE: &str = "update.json";

/// The public repository's latest commit on `main`. GitHub answers with the bare id when asked
/// for `application/vnd.github.sha`, and with a JSON object carrying `sha` otherwise; both are
/// understood so `[update] remote` can point at either kind of server.
pub const DEFAULT_LATEST_URL: &str = "https://api.github.com/repos/mmhorda/eclipse/commits/main";

/// The whole budget for one check: name resolution, connect, and reading the answer.
pub const CHECK_TIMEOUT: Duration = Duration::from_secs(2);

/// An answer longer than this is not a commit id; reading stops here.
const MAX_ANSWER_BYTES: usize = 8 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Channel {
    /// Built from a checkout by `install.sh`. The only channel that can be upgraded today.
    Source,
    /// Installed from a tagged release. Reserved: there are no releases yet.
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

/// `<state>/install.json`: what `install.sh` recorded.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct InstallMarker {
    pub channel: Channel,
    /// Where the binaries live: `<prefix>/bin/eclipse`.
    pub prefix: PathBuf,
    /// The checkout that was built. Recorded rather than derived from `prefix`, because the
    /// two have nothing to do with each other: `--prefix /usr/local` says where the binaries
    /// went, not where the sources are.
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

/// Ask for the latest commit. One `GET` through [`http::get`], inside [`CHECK_TIMEOUT`].
pub async fn fetch_latest(cfg: &UpdateConfig) -> std::result::Result<String, String> {
    let (raw, reach) = match cfg.remote.as_deref() {
        Some(r) => (r, Reach::Anywhere),
        None => (DEFAULT_LATEST_URL, Reach::Public),
    };
    let url = reqwest::Url::parse(raw).map_err(|e| format!("[update] remote {raw:?}: {e}"))?;
    let user_agent = format!("eclipse/{}", env!("CARGO_PKG_VERSION"));
    let ask = async {
        let mut resp = http::get(
            &url,
            CHECK_TIMEOUT,
            reach,
            &[
                ("Accept", "application/vnd.github.sha"),
                ("User-Agent", &user_agent),
            ],
        )
        .await?;
        if !resp.status().is_success() {
            return Err(format!("{url} answered {}", resp.status()));
        }
        let mut body = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
            body.extend_from_slice(&chunk);
            if body.len() > MAX_ANSWER_BYTES {
                break;
            }
        }
        parse_latest(&String::from_utf8_lossy(&body))
            .ok_or_else(|| format!("{url} did not answer with a commit id"))
    };
    tokio::time::timeout(CHECK_TIMEOUT, ask)
        .await
        .unwrap_or_else(|_| Err(format!("{url} did not answer within 2 s")))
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
        let Some(installed) = marker.commit.clone().filter(|c| !c.is_empty()) else {
            return Check::idle();
        };
        let cache_path = state.join(CACHE_FILE);
        let mut cache = UpdateCache::load(&cache_path);

        let mut notice = None;
        if let Some(latest) = cache.latest.clone() {
            if cache.notified.as_deref() != Some(latest.as_str())
                && is_news(&marker, &installed, &latest)
            {
                notice = Some(format!(
                    "a newer eclipse is available ({}, installed {}): run `eclipse upgrade` \
                     \u{2014} this notice is `[update] check`, set it to \"off\" to stop it",
                    short(&latest),
                    short(&installed)
                ));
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
                if let Ok(latest) = fetch_latest(&cfg).await {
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
    /// 2 s the request itself is limited to.
    pub async fn finish(self) {
        if let Some(handle) = self.refresh {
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
        let state = home.path().join(".local/state/eclipse");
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
        let cache = UpdateCache::load(&home.path().join(".local/state/eclipse").join(CACHE_FILE));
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
        let cache = UpdateCache::load(&home.path().join(".local/state/eclipse").join(CACHE_FILE));
        assert_eq!(cache.latest, None);
    }

    #[tokio::test]
    async fn check_off_makes_no_request_and_writes_nothing() {
        let (url, hits) = serve(NEW);
        let (home, cfg) = installed(&url, UpdateCheck::Off);
        assert_eq!(one_run(home.path(), &cfg).await, None);
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        assert!(!home
            .path()
            .join(".local/state/eclipse")
            .join(CACHE_FILE)
            .exists());
    }

    #[tokio::test]
    async fn a_run_with_no_install_marker_makes_no_request() {
        let (url, hits) = serve(NEW);
        let home = tempfile::tempdir().unwrap();
        let cfg = UpdateConfig {
            check: UpdateCheck::Daily,
            remote: Some(url),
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
