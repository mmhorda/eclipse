//! What `eclipse setup` asked, when, and what answered (`#1726`).
//!
//! The wizard has probed its connections for a while — the provider's model list, SearXNG, the
//! transcription endpoint, a second named machine — but the answers lived only in the scrollback.
//! A probe that failed was a sentence somebody could scroll past, and nothing afterwards could say
//! that the file and the machines no longer agreed. This is the record: one entry per probed
//! connection, written into `<state>/setup.json`, read by `config check` and `doctor`.
//!
//! **A state file, not a config key.** This is bookkeeping nobody would set by hand, so it must not
//! move `CONFIG_VERSION` and must not need a migration step on upgrade. It is also not a cache of
//! the answer: it is a statement about *setup time*, so every sentence built from it names the day
//! it is from and says whether anything has re-checked since. A record that claimed to know the
//! present would be a second opinion about a reachable machine, and the wizard and the probe are
//! the authority on that, not a file.
//!
//! **What is deliberately not here.** Nothing re-probes. `config check` is a local, instant report
//! and stays one; a drift line is a comparison of the record against the config, not a new verdict
//! about an endpoint. And `[vision]` is not a connection: it is `mode`, `route` and `allow_cloud`,
//! so its "probe" would be sending a picture somewhere. `doctor` owns that row.

use crate::config::{self, Config, EnvFn};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// The file under the state directory. Named for what wrote it, like `memory-retain.json`.
pub const FILE: &str = "setup.json";

/// Bumped only if the shape changes in a way an older binary cannot read as "no record".
const VERSION: u64 = 1;

/// The connection names the record spells, and the prefix a named route is stored under.
pub const PROVIDER: &str = "provider";
pub const SEARCH: &str = "search";
pub const AUDIO: &str = "audio";
const ROUTE_PREFIX: &str = "route:";

/// What one probe was asked, and what it answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probe {
    /// `provider`, `search`, `audio`, or `route:<name>` — the key a later run merges on.
    pub connection: String,
    /// The address that was probed, without a trailing slash so two spellings compare equal.
    pub url: String,
    /// The model the endpoint was asked to serve, when the question had one (audio, a route).
    pub model: Option<String>,
    /// Whether something answered. `false` is a real answer and is kept: it is the one a person
    /// needs to see again (`#1726`'s whole point).
    pub answered: bool,
    /// Why it did not answer, or what it said when it did and that was worth keeping.
    pub detail: Option<String>,
    /// When the probe ran, in milliseconds since the epoch.
    pub at_ms: u64,
}

impl Probe {
    fn new(
        connection: String,
        url: &str,
        model: Option<&str>,
        answered: bool,
        detail: Option<String>,
        at_ms: u64,
    ) -> Self {
        Self {
            connection,
            url: url.trim().trim_end_matches('/').to_string(),
            model: model
                .map(str::trim)
                .filter(|m| !m.is_empty())
                .map(str::to_string),
            answered,
            // An empty reason is no reason: a line that ends in `()` is worse than one that stops.
            detail: detail.filter(|d| !d.trim().is_empty()),
            at_ms,
        }
    }

    /// The model server the whole install talks to. Its address is asked for before anything else
    /// and kept even when the probe fails, which is why its recorded failure is the loud one.
    pub fn provider(url: &str, answered: bool, detail: Option<String>, at_ms: u64) -> Self {
        Self::new(PROVIDER.to_string(), url, None, answered, detail, at_ms)
    }

    /// The `web_search` backend.
    pub fn search(url: &str, answered: bool, detail: Option<String>, at_ms: u64) -> Self {
        Self::new(SEARCH.to_string(), url, None, answered, detail, at_ms)
    }

    /// The transcription endpoint, with the model name it was asked for.
    pub fn audio(
        url: &str,
        model: &str,
        answered: bool,
        detail: Option<String>,
        at_ms: u64,
    ) -> Self {
        Self::new(AUDIO.to_string(), url, Some(model), answered, detail, at_ms)
    }

    /// A second machine, stored as `route:<name>`.
    pub fn route(
        name: &str,
        url: &str,
        model: &str,
        answered: bool,
        detail: Option<String>,
        at_ms: u64,
    ) -> Self {
        Self::new(
            format!("{ROUTE_PREFIX}{}", name.trim()),
            url,
            Some(model),
            answered,
            detail,
            at_ms,
        )
    }

    fn to_json(&self) -> Value {
        json!({
            "connection": self.connection,
            "url": self.url,
            "model": self.model,
            "answered": self.answered,
            "detail": self.detail,
            "at_ms": self.at_ms,
        })
    }

    fn from_json(value: &Value) -> Option<Self> {
        Some(Self {
            connection: value.get("connection")?.as_str()?.to_string(),
            // Normalized the way `Probe::new` and `live_url` normalize it (#2113): a hand-edited
            // file with a trailing slash is the same endpoint, not a moved one.
            url: value
                .get("url")?
                .as_str()?
                .trim()
                .trim_end_matches('/')
                .to_string(),
            model: value
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_string),
            // An older or hand-edited file that lost the verdict reads as "did not answer": the
            // cautious reading is the one that produces a line, and a line is what this file is for.
            answered: value
                .get("answered")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            detail: value
                .get("detail")
                .and_then(Value::as_str)
                .map(str::to_string),
            at_ms: value.get("at_ms").and_then(Value::as_u64).unwrap_or(0),
        })
    }
}

/// Every probe the last `setup` run recorded, in the state directory's `setup.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SetupRecord {
    /// The newest probe in the file, in milliseconds since the epoch.
    pub at_ms: u64,
    pub probes: Vec<Probe>,
}

impl SetupRecord {
    pub fn path(state_dir: &Path) -> PathBuf {
        state_dir.join(FILE)
    }

    /// The record a state directory holds, or `None` when there is none this build can read.
    ///
    /// A missing file, a file from a hand that is not this program's, and a file from a future
    /// shape all read as `None`: silence is the right answer to "what did setup say", because the
    /// alternative is a report built on a shape nobody can check.
    pub fn read(state_dir: &Path) -> Option<Self> {
        Self::read_checked(state_dir).ok().flatten()
    }

    /// [`read`](Self::read), with a file it could not open or parse reported instead of hidden.
    ///
    /// A report can say nothing rather than something unknown, but a read-modify-write cannot: it
    /// takes `None` for "no record" and writes one holding only this run's probes (`#2185`). So an
    /// `EACCES`, a truncated file or a `version: 1` file missing its list is an error here, while a
    /// missing file stays `Ok(None)` — that is an install that never ran setup. A version this
    /// build does not know is still `Ok(None)`: [`merge_and_write`](Self::merge_and_write) refuses
    /// that one itself, by version, before it merges.
    fn read_checked(state_dir: &Path) -> std::io::Result<Option<Self>> {
        let text = match std::fs::read_to_string(Self::path(state_dir)) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let unreadable = |why: String| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("{} {why}", Self::path(state_dir).display()),
            )
        };
        let value: Value = serde_json::from_str(&text)
            .map_err(|e| unreadable(format!("is not JSON this build can read: {e}")))?;
        // `#1768`: a file from a shape this build does not know — a future `version`, or one that
        // lost the field altogether — is not a record it can read. Without this the fields an
        // unknown schema happens to share were read as an answer, and `config check` reported
        // drift from a shape nobody can interpret.
        if value.get("version").and_then(Value::as_u64) != Some(VERSION) {
            return Ok(None);
        }
        let probes: Vec<Probe> = value
            .get("probes")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                unreadable(format!(
                    "declares version {VERSION} but holds no `probes` list"
                ))
            })?
            .iter()
            .filter_map(Probe::from_json)
            .collect();
        Ok(Some(Self {
            at_ms: value.get("at_ms").and_then(Value::as_u64).unwrap_or(0),
            probes,
        }))
    }

    /// Fold one run's probes in: one entry per connection, so a second `setup` replaces the answer
    /// the first one recorded rather than appending a second opinion beside it.
    ///
    /// A connection this run did not probe keeps what it had — a later run that only changed the
    /// search URL must not erase what the provider said last week.
    pub fn merge(&mut self, probes: Vec<Probe>) {
        for probe in probes {
            self.probes
                .retain(|existing| existing.connection != probe.connection);
            self.at_ms = self.at_ms.max(probe.at_ms);
            self.probes.push(probe);
        }
        self.probes.sort_by(|a, b| a.connection.cmp(&b.connection));
    }

    /// Write this record, under the lock (`#2007`).
    ///
    /// The write is a replacement, so it has to be the last step of a read-modify-write that no
    /// other run is inside of. [`merge_and_write`](Self::merge_and_write) is that whole step.
    pub fn write(&self, state_dir: &Path) -> std::io::Result<()> {
        let _lock = Lock::take(state_dir)?;
        self.write_locked(state_dir)
    }

    fn write_locked(&self, state_dir: &Path) -> std::io::Result<()> {
        let body = json!({
            "version": VERSION,
            "at_ms": self.at_ms,
            "probes": self.probes.iter().map(Probe::to_json).collect::<Vec<_>>(),
        });
        std::fs::create_dir_all(state_dir)?;
        crate::atomic::write_file_atomically(&Self::path(state_dir), &body.to_string())
    }

    /// Fold `probes` into whatever the state directory already holds, under one lock (`#2007`).
    ///
    /// Every run of `eclipse setup` probes its own connections and writes the file whole, so two
    /// runs side by side — one probing `search`, one `audio` — each wrote a record holding only its
    /// own answers, and the later write erased the earlier's. The lock spans read → merge → write;
    /// it is a `flock` on `<state>/setup.json.lock`, released by the kernel when the handle closes,
    /// so a run killed mid-write does not leave the record locked.
    ///
    /// A file from a *newer* build is not overwritten (`#2114`). [`read`](Self::read) answers `None`
    /// for a version this build does not know, and a read-modify-write that took that `None` for an
    /// empty record would replace a future schema with a `version: 1` file holding only this run's
    /// probes. The version is checked before the merge, and the refusal is an error the caller
    /// prints as one line rather than a write that loses a newer record.
    pub fn merge_and_write(state_dir: &Path, probes: Vec<Probe>) -> std::io::Result<Self> {
        let _lock = Lock::take(state_dir)?;
        // `#2791`: this used to refuse only a file from a *newer* build, so a `setup.json` whose
        // `version` was missing, not an integer, or older than this one was `Ok(None)` out of
        // `read_checked` and got replaced by this run's probes alone — every recorded answer gone.
        // Any file that does not declare this version is not one this build can merge into: the
        // newer case keeps its own wording, and the rest are refused all the same.
        if Self::path(state_dir).exists() && Self::is_readable_json(state_dir) {
            match Self::version_on_disk(state_dir) {
                Some(version) if version == VERSION => {}
                Some(version) if version > VERSION => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Unsupported,
                        format!(
                            "{} was written by a newer eclipse (version {version}, this build \
                             reads {VERSION}); leaving it as it is",
                            Self::path(state_dir).display()
                        ),
                    ));
                }
                other => {
                    let said = match other {
                        Some(version) => format!("version {version}"),
                        None => "no readable version".to_string(),
                    };
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!(
                            "{} declares {said} and this build reads version {VERSION}; leaving \
                             it as it is rather than merging into a shape it cannot read",
                            Self::path(state_dir).display()
                        ),
                    ));
                }
            }
        }
        // `#2185`: a file that exists but cannot be read or parsed is not an empty record. Merging
        // into `default()` replaced every probe it still held with this run's; the error costs the
        // caller a bookkeeping line and leaves the old file alone.
        let mut record = Self::read_checked(state_dir)?.unwrap_or_default();
        record.merge(probes);
        record.write_locked(state_dir)?;
        Ok(record)
    }

    /// The `version` the file on disk declares, when there is a readable one.
    fn version_on_disk(state_dir: &Path) -> Option<u64> {
        let text = std::fs::read_to_string(Self::path(state_dir)).ok()?;
        let value: Value = serde_json::from_str(&text).ok()?;
        value.get("version").and_then(Value::as_u64)
    }

    /// Whether a file that exists on disk is JSON this build can read at all.
    ///
    /// `#2791` needs to tell a file whose *shape* it cannot read from one whose JSON is simply
    /// broken: the first is refused for its version and names that, the second is refused by
    /// [`read_checked`](Self::read_checked) for being unreadable (`#2185`).
    fn is_readable_json(state_dir: &Path) -> bool {
        std::fs::read_to_string(Self::path(state_dir))
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .is_some()
    }
}

/// The advisory lock a read-modify-write of `setup.json` is held under (`#2007`).
struct Lock {
    _guard: std::fs::File,
}

impl Lock {
    fn take(state_dir: &Path) -> std::io::Result<Self> {
        std::fs::create_dir_all(state_dir)?;
        let path = state_dir.join(format!("{FILE}.lock"));
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            // Never truncated: the file holds no state, the `flock` on it does.
            .truncate(false)
            .open(&path)?;
        lock_exclusive(&file)?;
        Ok(Self { _guard: file })
    }
}

#[cfg(unix)]
fn lock_exclusive(file: &std::fs::File) -> std::io::Result<()> {
    use std::os::unix::io::AsRawFd;
    // Blocking, not try-lock: the critical section is one small JSON write, so a second `setup`
    // waits for it rather than failing and losing its probes to a race it cannot retry out of.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(unix))]
fn lock_exclusive(_file: &std::fs::File) -> std::io::Result<()> {
    // Without `flock` the atomic write is all there is, as it was before `#2007`.
    Ok(())
}

/// How loudly a drift is said. `Warn` is reserved for the one case where a run cannot work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Note,
    Warn,
}

/// One place the record and the config disagree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Drift {
    pub severity: Severity,
    /// The connection it is about, spelled as the record spells it.
    pub connection: String,
    pub detail: String,
    pub fix: Option<String>,
}

/// The drift a config's own state directory records, or nothing when setup never ran there.
pub fn drift_for(cfg: &Config, env: EnvFn<'_>) -> Vec<Drift> {
    let Ok(state) = cfg.state_dir(env) else {
        return Vec::new();
    };
    match SetupRecord::read(&state) {
        Some(record) => drift(cfg, &record),
        None => Vec::new(),
    }
}

/// Compare what setup recorded with what the config says now.
///
/// Three disagreements, and no fourth: the address changed since the probe, the connection is
/// named no longer, or the probe failed and the config points there anyway. The last one is a
/// `Warn` for the provider alone — every turn needs it — and a `Note` for a tool, whose failure
/// costs one call rather than the install.
pub fn drift(cfg: &Config, record: &SetupRecord) -> Vec<Drift> {
    let routes = cfg.declared_routes();
    let mut out = Vec::new();
    for probe in &record.probes {
        let day = day_of(probe.at_ms);
        let noun = noun(&probe.connection);
        match live_url(cfg, &routes, &probe.connection) {
            Some(url) if url == probe.url => {
                if probe.answered {
                    continue;
                }
                let why = probe
                    .detail
                    .as_deref()
                    .unwrap_or("nothing answered")
                    .to_string();
                out.push(Drift {
                    severity: if probe.connection == PROVIDER {
                        Severity::Warn
                    } else {
                        Severity::Note
                    },
                    connection: probe.connection.clone(),
                    detail: format!(
                        "setup recorded {} on {day} as not answering ({why}); the config still \
                         points there and nothing has re-checked since",
                        probe.url
                    ),
                    fix: Some(format!(
                        "start it and run `eclipse setup` again to record a fresh verdict — every \
                         turn needs the {noun} to answer"
                    )),
                });
            }
            Some(url) => out.push(Drift {
                severity: Severity::Note,
                connection: probe.connection.clone(),
                detail: format!(
                    "setup recorded {} on {day}; the config now says {url}",
                    probe.url
                ),
                fix: Some(
                    "run `eclipse setup` again to record what it now points at — or leave it, if \
                     moving it was the point"
                        .to_string(),
                ),
            }),
            None => out.push(Drift {
                severity: Severity::Note,
                connection: probe.connection.clone(),
                detail: format!(
                    "setup recorded {} on {day}; the config no longer names a {noun}",
                    probe.url
                ),
                fix: Some(
                    "run `eclipse setup` again to record what it points at now, or leave the record \
                     as the last thing that was checked"
                        .to_string(),
                ),
            }),
        }
    }
    out
}

/// The address the config names for a connection right now, normalized the way [`Probe`] stores it.
fn live_url(cfg: &Config, routes: &[config::NamedRoute], connection: &str) -> Option<String> {
    let raw = match connection {
        PROVIDER => cfg.provider.base_url.clone(),
        SEARCH => cfg.search.url.clone(),
        AUDIO => {
            let named = cfg.audio.transcribe.trim();
            if named.is_empty() {
                String::new()
            } else {
                config::find_route(routes, named)
                    .map(|route| route.config.base_url.clone())
                    .unwrap_or_default()
            }
        }
        other => match other.strip_prefix(ROUTE_PREFIX) {
            Some(name) => config::find_route(routes, name)
                .map(|route| route.config.base_url.clone())
                .unwrap_or_default(),
            None => String::new(),
        },
    };
    let url = raw.trim().trim_end_matches('/');
    (!url.is_empty()).then(|| url.to_string())
}

/// The words a person would use for a connection, for a sentence about it.
fn noun(connection: &str) -> String {
    match connection {
        PROVIDER => "model server".to_string(),
        SEARCH => "search backend".to_string(),
        AUDIO => "transcription endpoint".to_string(),
        other => match other.strip_prefix(ROUTE_PREFIX) {
            Some(name) => format!("route `{name}`"),
            None => "connection".to_string(),
        },
    }
}

/// `2026-12-12`, from the same RFC 3339 stamp `install.json` uses. A stamp of zero is a file that
/// lost its time, and says so rather than printing 1970.
fn day_of(at_ms: u64) -> String {
    if at_ms == 0 {
        return "an undated run".to_string();
    }
    crate::update::rfc3339_utc(at_ms)
        .get(..10)
        .unwrap_or("an undated run")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config_pointing_at(url: &str) -> Config {
        let mut cfg = Config::default();
        cfg.provider.base_url = url.to_string();
        cfg.provider.model = "test-model".to_string();
        cfg
    }

    /// `#1726`: the failing probe is the one a person needs to see again, so it is stored with the
    /// reason it failed and survives a round trip through the file.
    #[test]
    fn a_failed_probe_is_recorded_with_its_reason_and_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let mut record = SetupRecord::default();
        record.merge(vec![
            Probe::provider(
                "http://127.0.0.1:8080/v1/",
                false,
                Some("connection refused".to_string()),
                1_765_000_000_000,
            ),
            Probe::search("http://searx.lan", true, None, 1_765_000_000_000),
        ]);
        record.write(dir.path()).unwrap();

        let read = SetupRecord::read(dir.path()).expect("the record this build wrote reads back");
        assert_eq!(read, record);
        let provider = read
            .probes
            .iter()
            .find(|p| p.connection == PROVIDER)
            .unwrap();
        assert!(!provider.answered);
        assert_eq!(provider.detail.as_deref(), Some("connection refused"));
        assert_eq!(
            provider.url, "http://127.0.0.1:8080/v1",
            "the trailing slash is not part of the address"
        );
        assert!(read
            .probes
            .iter()
            .any(|p| p.connection == SEARCH && p.answered));
    }

    /// `#2007`: a run folds its probes into what is already on disk instead of writing a record
    /// holding only its own answers, so two `setup` runs probing different connections both
    /// survive.
    #[test]
    fn a_locked_merge_keeps_the_probes_an_earlier_run_recorded() {
        let dir = tempfile::tempdir().unwrap();
        SetupRecord::merge_and_write(
            dir.path(),
            vec![Probe::search(
                "http://searx.lan",
                true,
                None,
                1_765_000_000_000,
            )],
        )
        .unwrap();
        let written = SetupRecord::merge_and_write(
            dir.path(),
            vec![Probe::audio(
                "http://stt:18001/v1",
                "whisper-1",
                true,
                None,
                1_765_000_001_000,
            )],
        )
        .expect("the second run folds into the first");

        let read = SetupRecord::read(dir.path()).expect("the merged record reads back");
        assert_eq!(read, written);
        assert!(
            read.probes.iter().any(|p| p.connection == SEARCH),
            "the first run's probes are not lost: {:?}",
            read.probes
        );
        assert!(read.probes.iter().any(|p| p.connection == AUDIO));
        assert_eq!(read.probes.len(), 2);
    }

    /// `#2114`: a file this build cannot read because it is from a newer one is left exactly as it
    /// is. Taking `read`'s `None` for "no record" would replace a future schema with a `version: 1`
    /// file holding only this run's probes.
    #[test]
    fn a_file_from_a_newer_build_is_not_overwritten_by_a_merge() {
        let dir = tempfile::tempdir().unwrap();
        let future = serde_json::json!({
            "version": VERSION + 1,
            "at_ms": 1_765_000_000_000u64,
            "probes": [],
            "something_this_build_does_not_know": true,
        });
        let before = future.to_string();
        std::fs::write(SetupRecord::path(dir.path()), &before).unwrap();

        let err = SetupRecord::merge_and_write(
            dir.path(),
            vec![Probe::search("http://searx.lan", true, None, 1)],
        )
        .expect_err("a newer record is not this build's to rewrite");
        assert!(err.to_string().contains("newer eclipse"), "{err}");
        assert_eq!(
            std::fs::read_to_string(SetupRecord::path(dir.path())).unwrap(),
            before,
            "the newer file survives the refused merge byte for byte"
        );
    }

    /// `#2185`: a `setup.json` that exists but cannot be parsed is not an empty record. Taking
    /// `read`'s `None` for "no record" wrote this run's probes over every entry the file held; the
    /// unreadable file is now an error and stays exactly as it was.
    #[test]
    fn an_unreadable_record_is_not_overwritten_by_a_merge() {
        let dir = tempfile::tempdir().unwrap();
        let truncated = format!("{{\"version\": {VERSION}, \"at_ms\": 1, \"probes\": [");
        std::fs::write(SetupRecord::path(dir.path()), &truncated).unwrap();

        let err = SetupRecord::merge_and_write(
            dir.path(),
            vec![Probe::search("http://searx.lan", true, None, 1)],
        )
        .expect_err("an unreadable record is not this build's to rewrite");
        assert!(err.to_string().contains("not JSON"), "{err}");
        assert_eq!(
            std::fs::read_to_string(SetupRecord::path(dir.path())).unwrap(),
            truncated,
            "the unreadable file survives the refused merge byte for byte"
        );
    }

    /// `#2791`: a `setup.json` that exists but does not declare this version — the field missing,
    /// not an integer, or older — was `Ok(None)` out of `read_checked` and got replaced by this
    /// run's probes alone. Every answer an earlier run recorded went with it.
    #[test]
    fn an_older_or_unversioned_record_is_not_overwritten_by_a_merge() {
        for (label, written) in [
            (
                "no version field at all",
                serde_json::json!({"at_ms": 1, "probes": []}).to_string(),
            ),
            (
                "a version that is not an integer",
                serde_json::json!({"version": "1", "at_ms": 1, "probes": []}).to_string(),
            ),
            (
                "an older version",
                serde_json::json!({"version": VERSION - 1, "at_ms": 1, "probes": []}).to_string(),
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(SetupRecord::path(dir.path()), &written).unwrap();

            let err = SetupRecord::merge_and_write(
                dir.path(),
                vec![Probe::search("http://searx.lan", true, None, 1)],
            )
            .expect_err("a record this build cannot read is not one it may merge into");
            assert!(
                err.to_string().contains("leaving it as it is"),
                "{label}: {err}"
            );
            assert_eq!(
                std::fs::read_to_string(SetupRecord::path(dir.path())).unwrap(),
                written,
                "{label}: the file survives the refused merge byte for byte"
            );
        }
    }

    /// `#2113`: a hand-edited `url` with a trailing slash is read back normalized, so `drift` sees
    /// the same endpoint the config names rather than a moved one.
    #[test]
    fn a_url_with_a_trailing_slash_is_read_back_normalized_and_shows_no_drift() {
        let dir = tempfile::tempdir().unwrap();
        let hand_edited = serde_json::json!({
            "version": VERSION,
            "at_ms": 1_765_000_000_000u64,
            "probes": [{
                "connection": PROVIDER,
                "url": "http://127.0.0.1:8080/v1/",
                "answered": true,
                "at_ms": 1_765_000_000_000u64,
            }],
        });
        std::fs::write(SetupRecord::path(dir.path()), hand_edited.to_string()).unwrap();

        let record = SetupRecord::read(dir.path()).expect("a version this build knows");
        assert_eq!(record.probes[0].url, "http://127.0.0.1:8080/v1");
        assert_eq!(
            drift(&config_pointing_at("http://127.0.0.1:8080/v1"), &record),
            Vec::new(),
            "the same endpoint spelled with a slash is not a moved one"
        );
    }

    /// A second run records the new verdict instead of keeping both: two answers for one
    /// connection is a file whose reader has to pick, and it grows without bound.
    #[test]
    fn a_second_run_replaces_the_entry_for_the_same_connection() {
        let mut record = SetupRecord::default();
        record.merge(vec![Probe::provider(
            "http://old:8080/v1",
            false,
            Some("connection refused".to_string()),
            1_000,
        )]);
        record.merge(vec![
            Probe::provider("http://new:8080/v1", true, None, 2_000),
            Probe::audio("http://stt:18001/v1", "whisper-1", true, None, 2_000),
        ]);

        assert_eq!(record.probes.len(), 2, "{:?}", record.probes);
        let provider = record
            .probes
            .iter()
            .find(|p| p.connection == PROVIDER)
            .unwrap();
        assert_eq!(provider.url, "http://new:8080/v1");
        assert!(provider.answered);
        assert_eq!(
            record.at_ms, 2_000,
            "the file's stamp is its newest entry's, not the one just merged"
        );
    }

    /// The first drift sentence the issue asks for: the record and the file disagree about where
    /// the provider lives, and the line names both plus the day the record is from.
    #[test]
    fn a_provider_url_the_file_moved_away_from_is_named_with_the_day_it_was_recorded() {
        let cfg = config_pointing_at("http://127.0.0.1:9000/v1");
        let mut record = SetupRecord::default();
        record.merge(vec![Probe::provider(
            "http://127.0.0.1:8080/v1",
            true,
            None,
            1_765_000_000_000,
        )]);

        let drifts = drift(&cfg, &record);
        assert_eq!(drifts.len(), 1, "{drifts:?}");
        assert_eq!(
            drifts[0].severity,
            Severity::Note,
            "a hand edit is not a failure"
        );
        assert_eq!(
            drifts[0].detail,
            "setup recorded http://127.0.0.1:8080/v1 on 2025-12-06; the config now says \
             http://127.0.0.1:9000/v1"
        );
    }

    /// The second: recorded and it did not answer. A provider is a warning because every turn
    /// needs it; a tool is a note, because its failure costs one call.
    #[test]
    fn a_recorded_failure_the_config_still_points_at_warns_for_the_provider_only() {
        let cfg = config_pointing_at("http://127.0.0.1:8080/v1");
        let mut record = SetupRecord::default();
        record.merge(vec![
            Probe::provider(
                "http://127.0.0.1:8080/v1",
                false,
                Some("connection refused".to_string()),
                1_765_000_000_000,
            ),
            Probe::search(
                "http://searx.lan",
                false,
                Some("HTTP 502".to_string()),
                1_765_000_000_000,
            ),
        ]);

        let drifts = drift(&cfg, &record);
        let provider = drifts.iter().find(|d| d.connection == PROVIDER).unwrap();
        assert_eq!(provider.severity, Severity::Warn);
        assert!(
            provider.detail.contains("connection refused"),
            "the reason is carried, not summarized: {}",
            provider.detail
        );
        let search = drifts.iter().find(|d| d.connection == SEARCH).unwrap();
        assert_eq!(search.severity, Severity::Note);
        assert!(
            search.detail.contains("no longer names a search backend"),
            "{search:?}"
        );
    }

    /// A connection the file dropped is drift too — otherwise the record would go on describing a
    /// service nobody points at, and the fix would be to delete the line rather than re-run setup.
    #[test]
    fn a_connection_the_config_no_longer_names_is_said_out_loud() {
        let mut cfg = Config::default();
        cfg.provider.base_url = "http://127.0.0.1:8080/v1".to_string();
        cfg.audio.transcribe = String::new();
        let mut record = SetupRecord::default();
        record.merge(vec![Probe::audio(
            "http://stt:18001/v1",
            "whisper-1",
            true,
            None,
            1_765_000_000_000,
        )]);

        let drifts = drift(&cfg, &record);
        assert_eq!(drifts.len(), 1);
        assert!(
            drifts[0]
                .detail
                .contains("no longer names a transcription endpoint"),
            "{drifts:?}"
        );
    }

    /// An install that never ran the wizard has no record, and gets no line: silence is right for
    /// a file nobody wrote, and a "no record" note on every `config init` install is noise.
    #[test]
    fn a_state_directory_with_no_record_has_no_drift() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            drift_for(&config_pointing_at("http://127.0.0.1:8080/v1"), &|key| {
                (key == "ECLIPSE_HOME").then(|| dir.path().display().to_string())
            }),
            Vec::new()
        );
    }

    /// `#1768`: a `setup.json` from a shape this build does not know is not a record it can read.
    /// A file that lost the version is not this program's either, and neither may produce drift
    /// sentences from a schema nobody can check.
    #[test]
    fn a_file_from_an_unknown_shape_reads_as_no_record() {
        let dir = tempfile::tempdir().unwrap();
        let future = serde_json::json!({
            "version": VERSION + 1,
            "at_ms": 1_765_000_000_000u64,
            "probes": [{
                "connection": PROVIDER,
                "url": "http://127.0.0.1:8080/v1",
                "answered": true,
                "at_ms": 1,
            }],
        });
        std::fs::write(SetupRecord::path(dir.path()), future.to_string()).unwrap();
        assert_eq!(
            SetupRecord::read(dir.path()),
            None,
            "a future shape is silent, not a record read through unknown fields"
        );

        let unversioned = serde_json::json!({"at_ms": 1, "probes": []});
        std::fs::write(SetupRecord::path(dir.path()), unversioned.to_string()).unwrap();
        assert_eq!(SetupRecord::read(dir.path()), None);
    }
}
