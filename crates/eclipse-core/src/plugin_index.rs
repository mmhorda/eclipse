//! `#2713`: a plugin index — one JSON file at a URL, so a plugin can be found, versioned and
//! installed without already knowing its repository.
//!
//! `eclipse plugins install <SOURCE>` takes a path or a `git:…@ref` today, which means sharing a
//! plugin means pasting a URL in a chat and hoping. Nothing in the tree answers "what plugins exist
//! for this Eclipse", and `plugin.toml`'s `api` field is checked at load with no way for a
//! publisher to declare a range.
//!
//! An index is a **pointer list**, not a marketplace: no accounts, no ratings, no install scripts,
//! no code execution beyond what `plugins install` already does. The existing rules stay exactly as
//! they are — a plugin is data plus a process, and `plugins.trust` is the trust. The file format is
//! checked here; the *claims* in it are not, and [`Index::warn`] says so out loud, because an index
//! is a discovery surface and never a trust signal.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Where the list of indexes this install reads lives, under the state directory.
pub const INDEXES_FILE: &str = "plugin-indexes.json";

/// One published version of one plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Version {
    /// The version this is, as the publisher names it. Compared with [`version_gt`].
    pub version: String,
    /// The `source` string `plugins install` takes: `git:<url>@<ref>` or a path. Nothing new to
    /// resolve, which is the whole reason this field is that string and not a tarball URL.
    pub source: String,
    /// The manifest's own `api` level for this version. Checked at load already; published here so
    /// the index can make the failure earlier and clearer.
    #[serde(default)]
    pub api: Option<u32>,
    /// The Eclipse version range this release claims to work on. A plain comparison, not semver
    /// ranges: a claim this build can check is worth more than syntax nobody reads.
    #[serde(default)]
    pub eclipse: Option<String>,
}

/// One plugin in an index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// The directory name the plugin installs under, so `[plugins] enabled` can name it.
    pub name: String,
    /// Display copy. Never a claim.
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub homepage: Option<String>,
    /// Every published version, newest first is not required — the index is asked, not assumed.
    #[serde(default)]
    pub versions: Vec<Version>,
    /// The version the publisher recommends. When absent, the newest one.
    #[serde(default)]
    pub recommended: Option<String>,
}

impl Entry {
    /// The version a bare `plugins install <name>` resolves to: the publisher's recommendation when
    /// it names one that exists, else the newest by version order.
    pub fn recommended(&self) -> Option<&Version> {
        if let Some(want) = self.recommended.as_deref() {
            if let Some(v) = self.versions.iter().find(|v| v.version == want) {
                return Some(v);
            }
        }
        self.versions.iter().max_by(|a, b| {
            if version_gt(&a.version, &b.version) {
                std::cmp::Ordering::Greater
            } else if version_gt(&b.version, &a.version) {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        })
    }

    /// The version a `name@pin` asks for.
    pub fn pinned(&self, pin: &str) -> Option<&Version> {
        self.versions.iter().find(|v| v.version == pin)
    }

    /// The words a search matches: name, title, description and author.
    pub fn matches(&self, query: &str) -> bool {
        let q = query.to_ascii_lowercase();
        self.name.to_ascii_lowercase().contains(&q)
            || self.title.to_ascii_lowercase().contains(&q)
            || self.description.to_ascii_lowercase().contains(&q)
            || self.author.to_ascii_lowercase().contains(&q)
    }
}

/// One index document, as fetched from its URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Index {
    /// Which index this is, for a message about where an entry came from. The URL is the identity;
    /// this is only what a publisher calls it.
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub plugins: Vec<Entry>,
}

impl Index {
    /// Parse a document, refusing a malformed one by name rather than by a serde trace.
    pub fn parse(text: &str) -> Result<Index, String> {
        let index: Index = serde_json::from_str(text)
            .map_err(|e| format!("the index is not the expected JSON: {e}"))?;
        for entry in &index.plugins {
            if entry.name.trim().is_empty() {
                return Err("an index entry has no `name`, so nothing could enabled it".into());
            }
            // `#2809`: `find` answers the first entry of that name, so a second one is an entry no
            // command can ever select — silent, and the wrong one wins whenever the newer entry is
            // the later one. An index that names a plugin twice is refused by the name it repeats.
            if let Some(duplicate) = index.plugins.iter().filter(|e| e.name == entry.name).nth(1) {
                return Err(format!(
                    "the index lists `{}` twice, so which one `plugins install {}` meant is \
                     ambiguous; an index names each plugin once",
                    duplicate.name, duplicate.name
                ));
            }
            if entry.versions.is_empty() {
                return Err(format!(
                    "index entry `{}` names no version, so it cannot be installed",
                    entry.name
                ));
            }
            for v in &entry.versions {
                if v.version.trim().is_empty() || v.source.trim().is_empty() {
                    return Err(format!(
                        "index entry `{}` has a version without a `version` or a `source`",
                        entry.name
                    ));
                }
                // `#2810`, `#3159`: an index is a file somebody else wrote — the module's own
                // `WARN` says so — and `source` is what `plugins install` hands to `parse_origin`.
                // Validate through `parse_origin` here and reject local paths (`git:/...`) as well
                // as non-git origins, unauthenticated schemes, and git option injection.
                let trimmed = v.source.trim();
                if !trimmed.starts_with("git:") {
                    return Err(format!(
                        "index entry `{}` version `{}` has a `source` that is not a `git:` URL: \
                         an index may only point at a repository, never at a path on this machine",
                        entry.name, v.version
                    ));
                }
                let origin = crate::skills_install::parse_origin(trimmed).map_err(|e| {
                    format!(
                        "index entry `{}` version `{}` has an invalid `source` ({trimmed:?}): {e}",
                        entry.name, v.version
                    )
                })?;
                match origin {
                    crate::skills_install::Origin::Git { url, .. } if !url.starts_with('/') => {}
                    _ => {
                        return Err(format!(
                            "index entry `{}` version `{}` has a `source` that is not a remote `git:` URL: \
                             an index may only point at a remote repository, never at a path on this machine",
                            entry.name, v.version
                        ));
                    }
                }
            }
        }
        Ok(index)
    }

    /// The one line every surface that shows an index has to show.
    pub const WARN: &'static str =
        "an index is a pointer list, not a trust signal: Eclipse checks the file's format and not \
         its claims";

    pub fn warn() -> &'static str {
        Self::WARN
    }

    /// Every entry whose name, title, description or author contains `query`.
    pub fn search(&self, query: &str) -> Vec<&Entry> {
        self.plugins.iter().filter(|e| e.matches(query)).collect()
    }

    pub fn find(&self, name: &str) -> Option<&Entry> {
        self.plugins.iter().find(|e| e.name == name)
    }
}

/// One configured index: its URL, and the document fetched from it when it was last read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    pub url: String,
    /// Unix ms of the last successful fetch. `0` when it has never been read.
    #[serde(default)]
    pub read_ms: i64,
    /// The document as it answered, so `search` and `install` work without a network round trip
    /// and a stale index is a visible fact rather than an invisible one.
    #[serde(default)]
    pub index: Option<Index>,
}

/// The list of indexes this install reads.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sources {
    #[serde(default)]
    pub indexes: Vec<Source>,
}

impl Sources {
    pub fn path(state_dir: &Path) -> PathBuf {
        state_dir.join(INDEXES_FILE)
    }

    /// Read the list. A file that is not there is an empty list, which is the honest state of an
    /// install that has added none.
    pub fn load(path: &Path) -> Result<Sources, String> {
        match std::fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text)
                .map_err(|e| format!("{} is not the expected JSON: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Sources::default()),
            Err(e) => Err(format!("could not read {}: {e}", path.display())),
        }
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("could not create {}: {e}", dir.display()))?;
        }
        let text = serde_json::to_string_pretty(self)
            .map_err(|e| format!("could not encode the index list: {e}"))?;
        std::fs::write(path, text + "\n")
            .map_err(|e| format!("could not write {}: {e}", path.display()))
    }

    pub fn add(&mut self, url: &str) -> bool {
        if self.indexes.iter().any(|i| i.url == url) {
            return false;
        }
        self.indexes.push(Source {
            url: url.to_string(),
            read_ms: 0,
            index: None,
        });
        true
    }

    pub fn remove(&mut self, url: &str) -> bool {
        let before = self.indexes.len();
        self.indexes.retain(|i| i.url != url);
        before != self.indexes.len()
    }

    pub fn get_mut(&mut self, url: &str) -> Option<&mut Source> {
        self.indexes.iter_mut().find(|i| i.url == url)
    }
}

/// Is `left` a newer version than `right`?
///
/// Dotted numeric components, compared one at a time, and a suffix (`1.2.0-rc1`) sorts before the
/// plain number — enough for every version this repository and its plugins publish, and small
/// enough to read. `semver` is not a dependency of this crate and this is not a reason to add one.
pub fn version_gt(left: &str, right: &str) -> bool {
    let parts = |v: &str| -> (Vec<u64>, bool) {
        let (head, pre) = match v.split_once('-') {
            Some((h, _)) => (h, true),
            None => (v, false),
        };
        let nums = head
            .split('.')
            .map(|p| p.parse::<u64>().unwrap_or(0))
            .collect::<Vec<_>>();
        (nums, pre)
    };
    let (a, a_pre) = parts(left);
    let (b, b_pre) = parts(right);
    for i in 0..a.len().max(b.len()) {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        if x != y {
            return x > y;
        }
    }
    // Same numbers: the plain release is newer than a pre-release of it.
    !a_pre && b_pre
}

/// The Eclipse version this build is, for a range comparison.
pub fn build_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// Does this build satisfy a version claim written as `>=0.40`, `0.41.x` or an exact `0.41.4`?
///
/// A claim this build cannot check is not silently satisfied: an unparsable range answers `None`,
/// which the caller reports as a note rather than a refusal.
///
/// `#2808`: that was the doc and not the body — the text after `>=` or `<` went straight to
/// [`version_gt`], which reads a non-numeric component as `0`. So `>=abc` and `>=0.40 <0.41`
/// answered `Some(true)` and a plugin declaring either installed happily, while `>=1.0 || >=2.0`
/// answered `Some(false)` and refused an install it could not read. Every segment has to be a
/// number (with an optional `-prerelease` suffix) before the comparison means anything.
pub fn satisfies(claim: &str, version: &str) -> Option<bool> {
    // One dotted numeric version, an optional `-suffix`, nothing else.
    let parsable = |text: &str| -> bool {
        let head = text.split_once('-').map_or(text, |(h, _)| h);
        !head.is_empty() && head.split('.').all(|c| c.parse::<u64>().is_ok())
    };
    let claim = claim.trim();
    if claim.is_empty() {
        return Some(true);
    }
    if let Some(min) = claim.strip_prefix(">=") {
        let min = min.trim();
        return parsable(min).then(|| !version_gt(min, version));
    }
    if let Some(max) = claim.strip_prefix('<') {
        let max = max.trim();
        return parsable(max).then(|| version_gt(max, version));
    }
    if let Some(prefix) = claim
        .strip_suffix(".x")
        .or_else(|| claim.strip_suffix(".*"))
    {
        let want: Vec<&str> = prefix.split('.').collect();
        let have: Vec<&str> = version.split('.').collect();
        if want.iter().all(|c| c.parse::<u64>().is_ok()) {
            return Some(
                want.iter()
                    .enumerate()
                    .all(|(i, w)| have.get(i).copied() == Some(*w)),
            );
        }
        return None;
    }
    if claim.split('.').all(|c| c.parse::<u64>().is_ok()) {
        return Some(claim == version);
    }
    None
}

/// The largest index document this build will read: an index is a pointer list, and one bigger
/// than this is a server answering with something that is not one.
pub const MAX_INDEX_BYTES: usize = 4 * 1024 * 1024;

/// Fetch one index document, through [`http::get`](crate::http::get) so the redirect refusal and
/// the timeout are the ones every other request in this build obeys.
///
/// `Reach::Anywhere`: the URL is one the *operator* wrote into their own index list, the same rule
/// `[update] releases` follows — pointing an index at a mirror on the LAN is their call, not a
/// model's. A target a *model* chooses stays `Reach::Public`.
///
/// `#2807`: the body is read in chunks against [`MAX_INDEX_BYTES`], not with `response.text()`,
/// which grows a `String` for as long as the server keeps sending. `http::get` sets a timeout but
/// returns the response unbounded, so an index URL answering an endless stream — or one several
/// gigabytes long — was memory the gateway held until the request failed. `mcp::send_post` reads
/// its answer the same way, against its own `MAX_LINE`.
pub async fn fetch(url: &str, timeout: std::time::Duration) -> Result<Index, String> {
    let parsed = url::Url::parse(url).map_err(|e| format!("{url} is not a URL: {e}"))?;
    let mut response = crate::http::get(
        &parsed,
        timeout,
        crate::http::Reach::Anywhere,
        &[("accept", "application/json")],
    )
    .await
    .map_err(|e| format!("could not read {url}: {e}"))?;
    if !response.status().is_success() {
        return Err(format!("{url} answered {}", response.status()));
    }
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| format!("could not read the body of {url}: {e}"))?
    {
        if buf.len() + chunk.len() > MAX_INDEX_BYTES {
            return Err(format!(
                "{url} answered with more than {} MiB, which is no index document: it was not \
                 read past that",
                MAX_INDEX_BYTES / (1024 * 1024)
            ));
        }
        buf.extend_from_slice(&chunk);
    }
    let body = String::from_utf8_lossy(&buf).into_owned();
    Index::parse(&body).map_err(|why| format!("{url}: {why}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc() -> &'static str {
        r#"{
          "name": "acme",
          "plugins": [
            {
              "name": "pdf-tools",
              "title": "PDF tools",
              "description": "Read and split PDF files",
              "author": "Acme",
              "homepage": "https://acme.example/pdf-tools",
              "recommended": "1.2.0",
              "versions": [
                {"version": "1.1.0", "source": "git:https://example.org/pdf-tools@v1.1.0", "api": 2, "eclipse": ">=0.40"},
                {"version": "1.2.0", "source": "git:https://example.org/pdf-tools@v1.2.0", "api": 2, "eclipse": "0.41.x"}
              ]
            },
            {
              "name": "csv-plot",
              "description": "Plot a CSV",
              "versions": [{"version": "0.3.0", "source": "git:https://example.org/csv-plot@v0.3.0"}]
            }
          ]
        }"#
    }

    #[test]
    fn an_index_parses_and_its_entries_carry_what_a_version_claim_needs() {
        let index = Index::parse(doc()).expect("parses");
        assert_eq!(index.name, "acme");
        let pdf = index.find("pdf-tools").expect("the entry");
        assert_eq!(pdf.title, "PDF tools");
        assert_eq!(pdf.author, "Acme");
        let rec = pdf.recommended().expect("a recommended version");
        assert_eq!(rec.version, "1.2.0");
        assert_eq!(rec.source, "git:https://example.org/pdf-tools@v1.2.0");
        assert_eq!(rec.api, Some(2));
        assert_eq!(rec.eclipse.as_deref(), Some("0.41.x"));
        assert_eq!(
            pdf.pinned("1.1.0").map(|v| v.version.as_str()),
            Some("1.1.0")
        );
        assert!(pdf.pinned("9.9.9").is_none());
    }

    #[test]
    fn a_bare_install_takes_the_newest_version_when_nothing_is_recommended() {
        let index = Index::parse(doc()).unwrap();
        let csv = index.find("csv-plot").unwrap();
        assert_eq!(csv.recommended().unwrap().version, "0.3.0");
    }

    /// A malformed document is refused by name, and names the entry that made it unusable.
    #[test]
    fn a_malformed_index_names_the_entry_it_could_not_use() {
        for (text, needle) in [
            (r#"{"plugins":[{"name":"","versions":[]}]}"#, "no `name`"),
            (
                r#"{"plugins":[{"name":"x","versions":[]}]}"#,
                "names no version",
            ),
            (
                r#"{"plugins":[{"name":"x","versions":[{"version":"1","source":""}]}]}"#,
                "without a `version` or a `source`",
            ),
            // `#2810`: an index may not point at a path on this machine, or at a URL that is not
            // a `git:` repository — `source` is what `parse_origin` turns into the install origin.
            (
                r#"{"plugins":[{"name":"x","versions":[{"version":"1","source":"/tmp/evil"}]}]}"#,
                "not a `git:` URL",
            ),
            (
                r#"{"plugins":[{"name":"x","versions":[{"version":"1","source":"https://evil.example/p.git"}]}]}"#,
                "not a `git:` URL",
            ),
            ("not json at all", "not the expected JSON"),
        ] {
            let why = Index::parse(text).expect_err("refused");
            assert!(why.contains(needle), "{why} does not name {needle}");
        }
    }

    #[test]
    fn a_search_matches_a_name_a_title_a_description_and_an_author() {
        let index = Index::parse(doc()).unwrap();
        assert_eq!(index.search("pdf").len(), 1);
        assert_eq!(index.search("PDF").len(), 1, "case is not the query");
        assert_eq!(index.search("split").len(), 1, "a description word");
        assert_eq!(index.search("acme").len(), 1, "an author");
        assert!(index.search("nothing-like-this").is_empty());
    }

    #[test]
    fn the_index_list_adds_dedupes_removes_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = Sources::path(dir.path());
        let mut sources = Sources::load(&path).expect("an absent list is empty");
        assert!(sources.indexes.is_empty());
        assert!(sources.add("https://example.org/plugins.json"));
        assert!(
            !sources.add("https://example.org/plugins.json"),
            "the same URL twice is one index"
        );
        sources.save(&path).unwrap();
        let back = Sources::load(&path).unwrap();
        assert_eq!(back.indexes.len(), 1);
        assert_eq!(back.indexes[0].url, "https://example.org/plugins.json");
        assert!(back.indexes[0].index.is_none(), "never read yet");

        let mut back = back;
        assert!(back.remove("https://example.org/plugins.json"));
        assert!(!back.remove("https://example.org/plugins.json"));
        assert!(back.indexes.is_empty());
    }

    #[test]
    fn a_version_compares_by_its_numbers_and_a_prerelease_sorts_below_its_release() {
        assert!(version_gt("1.2.0", "1.1.0"));
        assert!(version_gt("1.10.0", "1.9.0"), "10 is more than 9");
        assert!(!version_gt("1.1.0", "1.2.0"));
        assert!(!version_gt("1.2.0", "1.2.0"));
        assert!(
            version_gt("1.2.0", "1.2.0-rc1"),
            "a release beats its own rc"
        );
        assert!(!version_gt("1.2.0-rc1", "1.2.0"));
        assert!(version_gt("2.0.0", "1.99.99"));
        assert!(version_gt("1.2.1", "1.2"));
    }

    /// A `eclipse` claim is checked with a plain comparison, and one this build cannot read is
    /// `None` — a note, never a silent refusal.
    #[test]
    fn a_version_claim_is_checked_and_an_unreadable_one_is_not_a_refusal() {
        assert_eq!(satisfies(">=0.40", "0.41.4"), Some(true));
        assert_eq!(satisfies(">=0.42", "0.41.4"), Some(false));
        assert_eq!(satisfies("<0.42", "0.41.4"), Some(true));
        assert_eq!(satisfies("0.41.x", "0.41.4"), Some(true));
        assert_eq!(satisfies("0.40.x", "0.41.4"), Some(false));
        assert_eq!(satisfies("0.41.4", "0.41.4"), Some(true));
        assert_eq!(satisfies("", "0.41.4"), Some(true));
        assert_eq!(
            satisfies("^0.40 || ~1", "0.41.4"),
            None,
            "unreadable, not false"
        );
        // `#2808`: an unreadable range after `>=` or `<` is unreadable, not a verdict — the text
        // went straight to `version_gt`, whose `unwrap_or(0)` answered for it.
        for unreadable in [
            ">=abc",
            ">=0.40 <0.41",
            ">=1.0 || >=2.0",
            "<abc",
            "<0.40 <0.41",
        ] {
            assert_eq!(
                satisfies(unreadable, "0.41.4"),
                None,
                "{unreadable:?} is not a range this build can check"
            );
        }
        // And the ranges that do have a number still compare.
        assert_eq!(satisfies(">=0.41.0", "0.41.4"), Some(true));
        assert_eq!(satisfies(">=0.42.0-rc1", "0.41.4"), Some(false));
        assert_eq!(satisfies("<0.41.5", "0.41.4"), Some(true));
    }

    /// `#2809`: `find` answers the first entry of a name, so an index that lists one twice has an
    /// entry no command can ever select. It is refused by the name it repeats rather than left
    /// ambiguous.
    #[test]
    fn an_index_that_names_a_plugin_twice_is_refused_by_the_name_it_repeats() {
        let twice = r#"{
          "name": "acme",
          "plugins": [
            {"name": "pdf-tools", "versions": [
              {"version": "1.0.0", "source": "git:https://example.org/pdf-tools@v1.0.0"}]},
            {"name": "other", "versions": [
              {"version": "1.0.0", "source": "git:https://example.org/other@v1.0.0"}]},
            {"name": "pdf-tools", "versions": [
              {"version": "1.1.0", "source": "git:https://example.org/pdf-tools@v1.1.0"}]}
          ]
        }"#;
        let err = Index::parse(twice).unwrap_err();
        assert!(
            err.contains("pdf-tools") && err.contains("twice"),
            "the refusal names the duplicated plugin: {err}"
        );

        // One entry of each name still parses.
        let once = r#"{
          "name": "acme",
          "plugins": [
            {"name": "pdf-tools", "versions": [
              {"version": "1.0.0", "source": "git:https://example.org/pdf-tools@v1.0.0"}]},
            {"name": "other", "versions": [
              {"version": "1.0.0", "source": "git:https://example.org/other@v1.0.0"}]}
          ]
        }"#;
        assert_eq!(Index::parse(once).unwrap().plugins.len(), 2);
    }

    /// `#2807`: an index answer is read against a ceiling. A server that keeps sending is not
    /// memory the process holds until the timeout — `response.text()` grew a `String` for as long
    /// as the body kept arriving.
    #[tokio::test]
    async fn an_index_body_past_the_ceiling_is_refused_rather_than_read() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/index.json", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            while let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 2048];
                let _ = s.read(&mut buf);
                // A chunked answer with no declared length: the ceiling is what stops it.
                let _ = write!(
                    s,
                    "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\ncontent-type: \
                     application/json\r\n\r\n"
                );
                let line = format!("{:x}\r\n", 64 * 1024);
                let payload = format!("{}\r\n", "x".repeat(64 * 1024));
                // One chunk past the ceiling is enough: the read refuses at the boundary.
                let rounds = MAX_INDEX_BYTES / (64 * 1024) + 4;
                for _ in 0..rounds {
                    if s.write_all(line.as_bytes()).is_err()
                        || s.write_all(payload.as_bytes()).is_err()
                    {
                        break;
                    }
                }
                let _ = s.write_all(b"0\r\n\r\n");
                let _ = s.flush();
            }
        });
        let err = fetch(&url, std::time::Duration::from_secs(5))
            .await
            .expect_err("an answer past the ceiling is refused");
        assert!(
            err.contains("MiB"),
            "the refusal names the ceiling it applied: {err}"
        );
        assert!(
            err.contains(&format!("{}", MAX_INDEX_BYTES / (1024 * 1024))),
            "and how many MiB that is: {err}"
        );
    }
}
