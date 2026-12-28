//! Getting a skill or a plugin onto this machine, and remembering where it came from (`#1199`).
//!
//! A skill is a directory with a `SKILL.md`; a plugin is a directory with a `plugin.toml`. Putting
//! one here is a copy — what this module adds is the three things a copy cannot do: it can say
//! *where* the copy came from, it can pin that to a commit, and it can refuse to overwrite an edit
//! the user made after installing.
//!
//! There is no registry here and none is needed: a git URL is the host, and an explicit ref is the
//! contract. A `skills.json` in a source repository is the whole of what a catalog is.

use crate::error::Error;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// What a directory is, which decides what is verified before it is allowed in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Skill,
    Plugin,
}

impl Kind {
    fn manifest(self) -> &'static str {
        match self {
            Kind::Skill => "SKILL.md",
            Kind::Plugin => "plugin.toml",
        }
    }

    fn noun(self) -> &'static str {
        match self {
            Kind::Skill => "skill",
            Kind::Plugin => "plugin",
        }
    }
}

/// Where a directory came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    /// A directory on this machine. Recorded as its canonical path.
    Path(PathBuf),
    /// A git repository, optionally at a ref. `github.com/u/r` is expanded to https.
    Git {
        url: String,
        reference: Option<String>,
    },
}

impl Origin {
    /// The one-line spelling this install records and `list` shows back.
    pub fn describe(&self) -> String {
        match self {
            Origin::Path(path) => path.display().to_string(),
            Origin::Git { url, reference } => match reference {
                Some(reference) => format!("git:{url}@{reference}"),
                None => format!("git:{url}"),
            },
        }
    }
}

/// Parse `git:<url>[@<ref>]` or a path.
///
/// The ref is split on the **last** `@`, and only when nothing after it looks like a path, so an
/// `https://user@host/repo` keeps its user and `git@github.com:u/r` has no ref at all.
///
/// This is the one parser for that spelling (`#1273`, `#1285`). `update` used to re-derive the
/// origin from the ledger with a first-`@` split, which turned every `git@github.com:u/r` install
/// into `https://git` and left it un-updatable; and nothing stopped a `ref` from being an option.
pub fn parse_origin(text: &str) -> Result<Origin, Error> {
    let Some(rest) = text.strip_prefix("git:") else {
        let path = PathBuf::from(text);
        if !path.exists() {
            return Err(Error::Install(format!(
                "`{text}` is neither a path that exists nor a `git:` URL"
            )));
        }
        return Ok(Origin::Path(path));
    };
    let (url, reference) = match rest.rsplit_once('@') {
        Some((head, tail)) if !head.is_empty() && !tail.contains('/') && !tail.contains(':') => {
            (head.to_string(), Some(tail.to_string()))
        }
        _ => (rest.to_string(), None),
    };
    if url.trim().is_empty() {
        return Err(Error::Install(format!("`{text}` names no repository")));
    }
    if let Some(reference) = &reference {
        check_reference(reference)?;
    }
    // `ext::sh -c …` and `file::/…` are git's own transports-with-a-command, and neither is a
    // repository somebody meant to install a skill from (`#1273`).
    if url.contains("::") {
        return Err(Error::Install(format!(
            "`{url}` contains `::`, which git reads as a transport that runs a command; name an `https://` or `ssh://` repository"
        )));
    }
    Ok(Origin::Git {
        url: expand(&url)?,
        reference,
    })
}

/// A ref is a name git resolves, never an option it parses (`#1273`).
///
/// `git fetch … origin --upload-pack=sh` is `/bin/echo`-proved remote execution: git takes the
/// argument for an option because it comes before any refspec. The `--` in `fetch` is the
/// backstop; this is the refusal, and it keeps the ledger from recording an option as a ref.
fn check_reference(reference: &str) -> Result<(), Error> {
    if reference.is_empty() {
        return Err(Error::Install(
            "the ref is empty; name a branch, a tag or a commit after the `@`".to_string(),
        ));
    }
    if reference.starts_with('-') {
        return Err(Error::Install(format!(
            "`{reference}` starts with `-`; git would read it as an option, not as a ref — name a branch, a tag or a commit"
        )));
    }
    if reference.contains("::") {
        return Err(Error::Install(format!(
            "`{reference}` contains `::`; a ref is a name, not a transport"
        )));
    }
    Ok(())
}

/// `github.com/u/r` is not a URL git can clone; `https://` is the default every host understands.
///
/// `#1297`: `http://` and `git://` were accepted and both are unauthenticated — a checkout that
/// arrived over one cannot be told from one an attacker wrote. Only `https://`, `ssh://` and the
/// `git@host:path` scp spelling are transports this command installs from.
fn expand(url: &str) -> Result<String, Error> {
    if let Some((scheme, _)) = url.split_once("://") {
        return match scheme {
            "https" | "ssh" => Ok(url.to_string()),
            _ => Err(refuse_scheme(url, scheme)),
        };
    }
    if url.starts_with("git@") || url.starts_with('/') {
        Ok(url.to_string())
    } else {
        Ok(format!("https://{url}"))
    }
}

fn refuse_scheme(url: &str, scheme: &str) -> Error {
    Error::Install(format!(
        "`{url}` is `{scheme}://`, which is unauthenticated; install from `https://`, `ssh://` or `git@host:path`"
    ))
}

/// One installed directory, as the ledger keeps it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Installed {
    pub kind: Kind,
    pub name: String,
    /// Where the directory on disk lives, so `list` can match it against a discovered skill.
    pub dir: String,
    /// `git:url@ref`, or the path it was copied from.
    pub source: String,
    /// Where inside the source the directory came from: relative to the checkout root, `""` for the
    /// root itself. Absent on an entry an older build wrote, where `update` can only look for a
    /// directory named after the skill (`#2195`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subpath: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    /// The commit the ref resolved to. Recorded because a tag can move and a branch always does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    pub installed_ms: i64,
    /// A digest of everything installed. An edit after install changes it, which is how `update`
    /// knows the user's copy is no longer the copy it recorded.
    pub digest: String,
}

/// `state/installed.json`: what was put here, by this command, and when.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ledger {
    #[serde(default)]
    pub installed: Vec<Installed>,
}

impl Ledger {
    pub fn load(path: &Path) -> Result<Self, Error> {
        match std::fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text).map_err(|e| Error::Parse {
                path: path.to_path_buf(),
                message: e.to_string(),
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(Error::io(path, e)),
        }
    }

    pub fn save(&self, path: &Path) -> Result<(), Error> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| Error::io_write(dir, e))?;
        }
        let text = serde_json::to_string_pretty(self).expect("a ledger of strings serialises");
        crate::atomic::write_file_atomically(path, &text).map_err(|e| Error::io_write(path, e))?;
        Ok(())
    }

    /// The entry for one installed directory, by the key the ledger is written under (`#1286`).
    ///
    /// Name alone is not the key: a skill and a plugin may both be called `x`, they live in
    /// different directories, and evicting one because the other was installed left its files on
    /// disk with nothing that remembers where they came from.
    pub fn find(&self, kind: Kind, name: &str) -> Option<&Installed> {
        self.installed
            .iter()
            .find(|i| i.kind == kind && i.name == name)
    }

    /// The entry whose directory is `dir`, for a `list` that wants to name a skill's origin.
    pub fn for_dir(&self, dir: &Path) -> Option<&Installed> {
        self.installed.iter().find(|i| Path::new(&i.dir) == dir)
    }

    fn record(&mut self, entry: Installed) {
        self.installed
            .retain(|i| i.kind != entry.kind || i.name != entry.name);
        self.installed.push(entry);
    }
}

/// An advisory lock on a file beside the ledger, held across the read-modify-write (`#1297`).
///
/// The ledger write is atomic, but `load` → `record` → `save` is not: two installs that both read
/// the old ledger and both write it back drop one of the two entries and leave that directory
/// unmanaged. `flock` is the lock this crate already uses elsewhere — the kernel drops it when the
/// handle closes, so a process killed mid-install does not leave the ledger locked.
struct LedgerLock {
    _guard: std::fs::File,
}

impl LedgerLock {
    fn take(ledger: &Path) -> Result<Self, Error> {
        if let Some(dir) = ledger.parent() {
            std::fs::create_dir_all(dir).map_err(|e| Error::io_write(dir, e))?;
        }
        let mut name = ledger.file_name().unwrap_or_default().to_os_string();
        name.push(".lock");
        let path = ledger.with_file_name(name);
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            // Never truncated: the file holds no state, the `flock` on it does.
            .truncate(false)
            .open(&path)
            .map_err(|e| Error::io_write(&path, e))?;
        lock_exclusive(&file).map_err(|e| Error::io_write(&path, e))?;
        Ok(Self { _guard: file })
    }
}

#[cfg(unix)]
fn lock_exclusive(file: &std::fs::File) -> std::io::Result<()> {
    use std::os::unix::io::AsRawFd;
    // Blocking, not try-lock: the critical section is one JSON write, so the second install waits
    // for it instead of failing and losing its entry to a race it cannot retry out of.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(unix))]
fn lock_exclusive(_file: &std::fs::File) -> std::io::Result<()> {
    // Without `flock` the atomic write is all there is, as it was before `#1297`.
    Ok(())
}

/// What one install did, for the receipt the command prints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Done {
    pub entry: Installed,
    /// Files written, relative to the installed directory.
    pub files: Vec<(String, u64)>,
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// The most a skill may be (`#1297`).
///
/// A checkout is fetched into `std::env::temp_dir()`, which is a tmpfs on this host, and nothing
/// bounded the walk, the copy or the digest that followed: a repository could fill the RAM-backed
/// filesystem and read every byte of itself into the digest buffer. A skill is text — the largest
/// in this repository is a few hundred KiB — so these are generous and still finite.
#[derive(Debug, Clone, Copy)]
struct Limits {
    files: usize,
    depth: usize,
    file_bytes: u64,
    total_bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            files: 10_000,
            depth: 32,
            file_bytes: 8 * 1024 * 1024,
            total_bytes: 64 * 1024 * 1024,
        }
    }
}

/// What one walk or copy has spent so far, checked against [`Limits`].
struct Budget {
    limits: Limits,
    files: usize,
    bytes: u64,
}

impl Budget {
    fn new(limits: Limits) -> Self {
        Self {
            limits,
            files: 0,
            bytes: 0,
        }
    }

    /// Count one regular file, refusing it whole before it is read or written.
    fn spend(&mut self, path: &Path, size: u64) -> Result<(), Error> {
        if size > self.limits.file_bytes {
            return Err(Error::Install(format!(
                "`{}` is {size} bytes, past the {} this command copies from one file; refusing it",
                path.display(),
                self.limits.file_bytes
            )));
        }
        self.files += 1;
        self.bytes = self.bytes.saturating_add(size);
        if self.files > self.limits.files {
            return Err(Error::Install(format!(
                "`{}` holds more than {} files; refusing to copy it",
                path.display(),
                self.limits.files
            )));
        }
        if self.bytes > self.limits.total_bytes {
            return Err(Error::Install(format!(
                "the tree is past {} bytes at `{}`; refusing to copy it",
                self.limits.total_bytes,
                path.display()
            )));
        }
        Ok(())
    }

    fn descend(&self, depth: usize, path: &Path) -> Result<(), Error> {
        if depth > self.limits.depth {
            return Err(Error::Install(format!(
                "`{}` is nested deeper than {} directories; refusing to walk it",
                path.display(),
                self.limits.depth
            )));
        }
        Ok(())
    }
}

/// A directory's content, as one number: paths and bytes, in sorted order.
///
/// FNV-1a and not a cryptographic hash — nothing here defends against a forged digest, it detects
/// an edit, and a digest that two processes disagreed about would make every update a refusal.
pub fn digest_dir(dir: &Path) -> Result<String, Error> {
    digest_dir_with(dir, Limits::default())
}

fn digest_dir_with(dir: &Path, limits: Limits) -> Result<String, Error> {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for (rel, path) in walk_with(dir, limits)? {
        let mut bytes = rel.to_string_lossy().into_owned().into_bytes();
        bytes.push(0);
        // `#2008`: an unreadable file is an I/O error, not an empty one. Hashing it as empty bytes
        // read as "the installed copy was edited" (or, if it really was empty, as "not dirty"), and
        // a digest that cannot see a file is not a digest of the tree.
        bytes.extend(std::fs::read(&path).map_err(|e| Error::io(&path, e))?);
        bytes.push(0xff);
        for byte in bytes {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    Ok(format!("{hash:016x}"))
}

/// Every file under `dir`, relative path and absolute path, sorted so the digest is stable.
///
/// `#1283`: `path.is_dir()` follows a symlink, so a checkout that ships `loop -> ..` recursed
/// until the stack gave out and one that ships `ssh -> ~/.ssh` had the keys read into a digest.
/// `file_type()` is the entry's own type; anything that is not a regular file or a real directory
/// is refused by name, because a skill the installer cannot enumerate is a skill it cannot verify.
fn walk(dir: &Path) -> Result<Vec<(PathBuf, PathBuf)>, Error> {
    walk_with(dir, Limits::default())
}

fn walk_with(dir: &Path, limits: Limits) -> Result<Vec<(PathBuf, PathBuf)>, Error> {
    let mut budget = Budget::new(limits);
    let mut out = Vec::new();
    let mut stack = vec![(dir.to_path_buf(), 0usize)];
    while let Some((current, depth)) = stack.pop() {
        let entries = std::fs::read_dir(&current).map_err(|e| Error::io(&current, e))?;
        for entry in entries {
            // `#2115`: `flatten()` dropped an entry whose own read failed, so a mid-directory I/O
            // error silently shortened the digest — and an install that verified against it.
            let entry = entry.map_err(|e| Error::io(&current, e))?;
            let path = entry.path();
            // `.git` is not part of what was installed; a source checkout would otherwise make
            // every digest depend on its own metadata.
            if entry.file_name() == ".git" {
                continue;
            }
            let kind = entry.file_type().map_err(|e| Error::io(&path, e))?;
            if kind.is_dir() {
                budget.descend(depth + 1, &path)?;
                stack.push((path, depth + 1));
            } else if kind.is_file() {
                // `DirEntry::metadata` is an `lstat`: the size of the entry, not of a link target.
                let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                budget.spend(&path, size)?;
                let rel = path.strip_prefix(dir).unwrap_or(&path).to_path_buf();
                out.push((rel, path));
            } else {
                return Err(Error::Install(format!(
                    "`{}` is not a regular file or a directory (a symlink?); a skill the installer cannot verify is refused",
                    path.display()
                )));
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Refuse a checkout that is already past the ceilings, before anything is copied out of it.
fn ensure_within(dir: &Path, limits: Limits) -> Result<(), Error> {
    walk_with(dir, limits).map(|_| ())
}

/// The files of `dir`, with their sizes: what a receipt and a person both read.
fn files_of(dir: &Path) -> Result<Vec<(String, u64)>, Error> {
    Ok(walk(dir)?
        .into_iter()
        .map(|(rel, path)| {
            let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            (rel.to_string_lossy().into_owned(), size)
        })
        .collect())
}

/// A temporary directory this process owns, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Result<Self, Error> {
        // A counter as well as the clock: two tests in one process ask in the same millisecond, and
        // a shared directory is one test deleting another's root while it works.
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut path = std::env::temp_dir();
        path.push(format!(
            "eclipse-{tag}-{}-{}-{n}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&path).map_err(|e| Error::io_write(&path, e))?;
        Ok(Self(path))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn git(args: &[&str], cwd: &Path) -> Result<String, Error> {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|e| Error::Install(format!("git is not runnable: {e}")))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(Error::Install(format!(
            "`git {}` failed: {}",
            args.join(" "),
            err.trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// A source, fetched into a temporary directory that lives as long as this value.
struct Checkout {
    _guard: Option<TempDir>,
    dir: PathBuf,
    commit: Option<String>,
}

fn fetch(origin: &Origin) -> Result<Checkout, Error> {
    match origin {
        Origin::Path(path) => Ok(Checkout {
            dir: std::fs::canonicalize(path).map_err(|e| Error::io(path, e))?,
            _guard: None,
            commit: None,
        }),
        Origin::Git { url, reference } => {
            // `#1273`: a ref that reached a ledger written by an older version must not reach git
            // as an option either — refuse before `git init` runs.
            if let Some(reference) = reference {
                check_reference(reference)?;
            }
            let guard = TempDir::new("fetch")?;
            git(&["init", "--quiet"], &guard.0)?;
            git(&["remote", "add", "origin", url], &guard.0)?;
            // Fetched by name: `--depth 1` on a branch or a tag is one commit, and a full SHA is
            // fetched directly. Without one, the default branch.
            let refspec = reference.clone().unwrap_or_else(|| "HEAD".to_string());
            // `--` before the remote (`#1273`): everything after it is a repository and a refspec,
            // so a ref can never be parsed as an option again, whatever the ledger holds.
            git(
                &["fetch", "--quiet", "--depth", "1", "--", "origin", &refspec],
                &guard.0,
            )?;
            git(&["checkout", "--quiet", "FETCH_HEAD"], &guard.0)?;
            let commit = Some(git(&["rev-parse", "HEAD"], &guard.0)?);
            Ok(Checkout {
                dir: guard.0.clone(),
                _guard: Some(guard),
                commit,
            })
        }
    }
}

/// Which directory inside a source is the thing to install.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pick {
    /// The source is the directory itself.
    Root,
    /// A named subdirectory of the source.
    Named(String),
    /// Whatever the source's `skills.json` names.
    Set,
}

/// Copy `from` into `dest`, verify it, and hand back the entry.
///
/// `subpath` is where `from` sits inside the source it was fetched from (`""` for the root): it is
/// what lets a later `update` find the same directory again (`#2195`).
fn place(
    from: &Path,
    subpath: &str,
    dest: &Path,
    kind: Kind,
    origin: &Origin,
    commit: Option<String>,
) -> Result<Installed, Error> {
    if !from.is_dir() {
        return Err(Error::Install(format!(
            "`{}` is not a directory",
            from.display()
        )));
    }
    let name = match origin {
        // `#2810`: a `git:` checkout lives in a temp directory named after the process, not after
        // anything the person wrote — so its directory name is not a name at all. With `source`
        // restricted to `git:` repositories, that made every index-resolved install impossible:
        // `place` took `eclipse-fetch-<pid>-<ms>-<n>` for the plugin's name and `verify` refused
        // the manifest that disagreed with it. The manifest's own `name` is the name.
        Origin::Git { .. } if subpath.is_empty() => {
            declared_manifest_name(from, kind)?.unwrap_or_default()
        }
        _ => from
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
    };
    if crate::cron::validate_job_name(&name).is_err() {
        return Err(Error::Install(format!(
            "`{name}` is not usable as a name: letters, digits, `-` and `_`"
        )));
    }
    let target = dest.join(&name);
    if target.exists() {
        return Err(Error::Install(format!(
            "`{name}` is already installed at {}; run `update {name}` (or remove the directory first)",
            target.display()
        )));
    }
    std::fs::create_dir_all(dest).map_err(|e| Error::io_write(dest, e))?;
    // Staged next to the target and renamed in: a copy that fails halfway must not leave a
    // directory that looks installed.
    let stage = dest.join(format!(".{name}.installing"));
    let _ = std::fs::remove_dir_all(&stage);
    // A refused copy (a symlink in the checkout, `#1283`) must not leave the staging directory
    // behind: the next install would remove it, but until then the tree says something is coming.
    if let Err(e) = copy_tree(from, &stage) {
        let _ = std::fs::remove_dir_all(&stage);
        return Err(e);
    }
    if let Err(e) = verify(&stage, kind, &name) {
        let _ = std::fs::remove_dir_all(&stage);
        return Err(e);
    }
    // `#2197`: discovery keys a skill by its frontmatter `name`, not its directory, and resolves
    // equal names last-wins — so a differently-named directory declaring an installed skill's name
    // is a silent shadow. Refused here, where the person can still rename it.
    //
    // `#2471`: and discovery descends into category folders (`<dest>/<category>/SKILL.md`), while
    // this check read only the stage's own root `SKILL.md`. A staged tree whose only `SKILL.md` is
    // nested passed `verify`, skipped the shadow check, and shadowed an installed name.
    let shadow = if kind == Kind::Skill {
        declared_names(&stage).and_then(|declared| {
            for declared in declared {
                if let Some(taken) = shadowed_by(dest, &declared)? {
                    return Ok(Some((declared, taken)));
                }
            }
            Ok(None)
        })
    } else {
        Ok(None)
    };
    match shadow {
        Ok(None) => {}
        Ok(Some((declared, taken))) => {
            let _ = std::fs::remove_dir_all(&stage);
            return Err(Error::Install(format!(
                "`{declared}` is already installed at {}; this directory declares the same \
                 `name` and would shadow it — rename it in `SKILL.md`, or remove the other copy \
                 first",
                taken.display()
            )));
        }
        Err(e) => {
            let _ = std::fs::remove_dir_all(&stage);
            return Err(e);
        }
    }
    // `#1550`: the digest is taken from the stage, *before* the rename. The directory that is
    // renamed in is the directory the digest describes, so this is the same answer — and a failure
    // here leaves the stage to be removed with nothing installed, instead of a skill directory on
    // disk that the ledger never heard of and `install` will refuse to overwrite.
    let digest = digest_stage(&stage)?;
    std::fs::rename(&stage, &target).map_err(|e| Error::io_write(&target, e))?;
    Ok(Installed {
        kind,
        name,
        dir: target.display().to_string(),
        source: origin.describe(),
        subpath: Some(subpath.to_string()),
        reference: match origin {
            Origin::Git { reference, .. } => reference.clone(),
            Origin::Path(_) => None,
        },
        commit,
        installed_ms: now_ms(),
        digest,
    })
}

/// The digest of a staged copy, taken while it is still the stage (`#1550`, `#1551`).
///
/// The order is the fix. `digest_dir` used to be asked *after* the copy was renamed into place, so
/// an error there left a directory nobody manages: no ledger entry in `place`, and in `update` the
/// new files against the old digest with `.previous` still beside them. Asking before the move is
/// the same digest — the paths are relative to the directory — and a failure has nothing installed
/// to undo.
fn digest_stage(stage: &Path) -> Result<String, Error> {
    match digest_dir(stage) {
        Ok(digest) => Ok(digest),
        Err(e) => {
            let _ = std::fs::remove_dir_all(stage);
            Err(e)
        }
    }
}

/// Every `SKILL.md` (or `plugin.toml`) in a staged directory has to parse.
///
/// This is the difference between installing a skill and installing a typo: a `SKILL.md` with no
/// frontmatter is a directory that silently never appears in the agent's list. Finding that out now
/// is a message; finding it out in a week is a mystery.
///
/// `name` is the directory name the staged copy will be renamed to. A plugin's manifest has to
/// match it — `plugins::read_manifest` refuses one that does not at startup, so installing it would
/// report a plugin that never loads (`#2196`). The stage is called `.{name}.installing`, so the
/// staged path's own file name is not the answer.
fn verify(dir: &Path, kind: Kind, name: &str) -> Result<(), Error> {
    let manifest = kind.manifest();
    let mut found = 0usize;
    for (rel, path) in walk(dir)? {
        if path.file_name().map(|n| n == manifest) != Some(true) {
            continue;
        }
        found += 1;
        let text = std::fs::read_to_string(&path).map_err(|e| Error::io(&path, e))?;
        match kind {
            Kind::Skill => {
                crate::skills::parse(&text)
                    .map_err(|e| Error::Install(format!("{}: {e}", rel.display())))?;
            }
            Kind::Plugin => {
                // The same check the loader makes, so a plugin that would be skipped at startup
                // fails here instead of never appearing.
                let value: toml::Value = toml::from_str(&text)
                    .map_err(|e| Error::Install(format!("{}: {e}", rel.display())))?;
                let declared = value
                    .get("name")
                    .and_then(|n| n.as_str())
                    .unwrap_or_default()
                    .trim();
                if declared.is_empty() {
                    return Err(Error::Install(format!("{} has no `name`", rel.display())));
                }
                let dir_name = match rel.parent().filter(|p| !p.as_os_str().is_empty()) {
                    Some(parent) => parent
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    None => name.to_string(),
                };
                if declared != dir_name {
                    return Err(Error::Install(format!(
                        "{} declares `name = \"{declared}\"` but its directory is `{dir_name}`; the \
                         plugin loader requires them to match",
                        rel.display()
                    )));
                }
            }
        }
    }
    if found == 0 {
        return Err(Error::Install(format!(
            "there is no `{manifest}` in it, so it is not a {}",
            kind.noun()
        )));
    }
    Ok(())
}

/// Every `name` a staged skill declares, at any depth discovery reaches.
///
/// `#2471`: `declared_name` reads only the stage's own root `SKILL.md`, so a staged tree whose only
/// `SKILL.md` is nested (a category folder) declared nothing here while `verify` accepted it and
/// `skills::discover` loaded it. The walk is discovery's — dot-prefixed entries are not skills, a
/// directory holding a `SKILL.md` is not descended into, and the depth is `skills::MAX_DEPTH`.
fn declared_names(dir: &Path) -> Result<Vec<String>, Error> {
    let mut out = Vec::new();
    if std::fs::symlink_metadata(dir.join(crate::skills::SKILL_FILE)).is_ok() {
        if let Some(name) = declared_name(dir)? {
            out.push(name);
        }
        return Ok(out);
    }
    collect_declared_names(dir, 0, &mut out)?;
    Ok(out)
}

fn collect_declared_names(dir: &Path, depth: usize, out: &mut Vec<String>) -> Result<(), Error> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(Error::io(dir, e)),
    };
    for entry in entries {
        let entry = entry.map_err(|e| Error::io(dir, e))?;
        let child = entry.path();
        if !child.is_dir() || entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        if std::fs::symlink_metadata(child.join(crate::skills::SKILL_FILE)).is_ok() {
            if let Some(name) = declared_name(&child)? {
                out.push(name);
            }
        } else if depth + 1 < crate::skills::MAX_DEPTH {
            collect_declared_names(&child, depth + 1, out)?;
        }
    }
    Ok(())
}

/// The `name` a staged manifest declares, for either kind.
///
/// `#2810`: a `git:` checkout's directory is a temp one (`eclipse-fetch-<pid>-<ms>-<n>`), so
/// `place` cannot take the plugin's name from it the way a path install does — the manifest is the
/// only place that name is written. Both kinds are read here so `place` asks one question.
fn declared_manifest_name(dir: &Path, kind: Kind) -> Result<Option<String>, Error> {
    if kind == Kind::Skill {
        return declared_name(dir);
    }
    let path = dir.join(kind.manifest());
    if !path.is_file() {
        return Ok(None);
    }
    let text = std::fs::read_to_string(&path).map_err(|e| Error::io(&path, e))?;
    let value: toml::Value =
        toml::from_str(&text).map_err(|e| Error::Install(format!("{}: {e}", path.display())))?;
    let name = value
        .get("name")
        .and_then(|n| n.as_str())
        .unwrap_or_default()
        .trim()
        .to_string();
    Ok(if name.is_empty() { None } else { Some(name) })
}

/// The `name` a staged skill's `SKILL.md` declares, if it declares one.
///
/// `verify` has already refused a file that does not parse, so a failure here is an unreadable file
/// and is reported rather than guessed around.
fn declared_name(dir: &Path) -> Result<Option<String>, Error> {
    let path = dir.join(Kind::Skill.manifest());
    if !path.is_file() {
        return Ok(None);
    }
    let text = std::fs::read_to_string(&path).map_err(|e| Error::io(&path, e))?;
    let skill = crate::skills::parse(&text)
        .map_err(|e| Error::Install(format!("{}: {e}", path.display())))?;
    let name = skill.meta.name.trim().to_string();
    Ok(if name.is_empty() { None } else { Some(name) })
}

/// The directory already in `dest` whose `SKILL.md` declares `name` (`#2197`).
///
/// Discovery resolves equal names last-wins whatever the directories are called, so this is the
/// question `place` has to ask; a directory whose frontmatter no longer parses cannot shadow
/// anything — discovery skips it — and is not a collision.
///
/// `#2271`: discovery descends into category folders (`<dest>/<category>/<skill>/SKILL.md`,
/// `skills::MAX_DEPTH` deep), so a name already installed there shadowed an install that checked
/// only the direct children of `dest`. The walk here is discovery's: dot-prefixed entries are not
/// skills, a directory holding a `SKILL.md` is not descended into, and the depth is the same one.
fn shadowed_by(dest: &Path, name: &str) -> Result<Option<PathBuf>, Error> {
    shadowed_in(dest, name, 0)
}

fn shadowed_in(dir: &Path, name: &str, depth: usize) -> Result<Option<PathBuf>, Error> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::io(dir, e)),
    };
    for entry in entries {
        let entry = entry.map_err(|e| Error::io(dir, e))?;
        let child = entry.path();
        if !child.is_dir() {
            continue;
        }
        // A staging or backup directory is not installed yet, and its `SKILL.md` is a copy of a
        // directory that either exists or does not.
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        // `symlink_metadata` for discovery's reason: a `SKILL.md` that is a directory or a
        // dangling link is a skill that is broken, not a category folder to walk past.
        if std::fs::symlink_metadata(child.join(crate::skills::SKILL_FILE)).is_ok() {
            if let Ok(Some(declared)) = declared_name(&child) {
                if declared == name {
                    return Ok(Some(child));
                }
            }
        } else if depth + 1 < crate::skills::MAX_DEPTH {
            if let Some(found) = shadowed_in(&child, name, depth + 1)? {
                return Ok(Some(found));
            }
        }
    }
    Ok(None)
}

/// Copy a directory tree, refusing anything the installer could not have put there.
///
/// `#1283`: `path.is_dir()` and `std::fs::copy` both follow a symlink, so `ssh -> ~/.ssh` copied
/// key material into the installed skill and `loop -> ..` recursed until the disk filled. The
/// entry's own `file_type` decides; a symlink is refused by name rather than copied.
fn copy_tree(from: &Path, to: &Path) -> Result<(), Error> {
    copy_tree_with(from, to, Limits::default())
}

fn copy_tree_with(from: &Path, to: &Path, limits: Limits) -> Result<(), Error> {
    copy_into(from, to, &mut Budget::new(limits), 0)
}

fn copy_into(from: &Path, to: &Path, budget: &mut Budget, depth: usize) -> Result<(), Error> {
    std::fs::create_dir_all(to).map_err(|e| Error::io_write(to, e))?;
    let entries = std::fs::read_dir(from).map_err(|e| Error::io(from, e))?;
    for entry in entries {
        // `#2115`: a dropped entry is an install that copied less than the skill and said it
        // succeeded; the error is the only thing that can tell the person why.
        let entry = entry.map_err(|e| Error::io(from, e))?;
        let path = entry.path();
        let name = entry.file_name();
        if name == ".git" {
            continue;
        }
        let target = to.join(&name);
        let kind = entry.file_type().map_err(|e| Error::io(&path, e))?;
        if kind.is_dir() {
            budget.descend(depth + 1, &path)?;
            copy_into(&path, &target, budget, depth + 1)?;
        } else if kind.is_file() {
            // Counted before the copy, so a tree past its ceiling is refused before it is on disk.
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            budget.spend(&path, size)?;
            std::fs::copy(&path, &target).map_err(|e| Error::io_write(&target, e))?;
        } else {
            return Err(Error::Install(format!(
                "`{}` is not a regular file or a directory (a symlink?); refusing to copy it",
                path.display()
            )));
        }
    }
    Ok(())
}

/// Install from `origin`.
pub fn install(
    origin: &Origin,
    pick: Pick,
    kind: Kind,
    dest: &Path,
    ledger_path: &Path,
) -> Result<Vec<Done>, Error> {
    let checkout = fetch(origin)?;
    // `#1297`: a checkout lives on a tmpfs until it is copied, so its size is a ceiling before
    // anything is read out of it — for `Pick::Named` as well as for the whole repository.
    ensure_within(&checkout.dir, Limits::default())?;
    // Each pick carries where it sits inside the checkout, so `update` can find it again (`#2195`):
    // the ledger keeps the source, and a name alone does not say which directory of it was used.
    let picks: Vec<(PathBuf, String)> = match &pick {
        Pick::Root => vec![(checkout.dir.clone(), String::new())],
        Pick::Named(name) => vec![(safe_join(&checkout.dir, name)?, name.clone())],
        Pick::Set => {
            let mut out = Vec::new();
            for name in read_set(&checkout.dir)? {
                out.push((safe_join(&checkout.dir, &name)?, name));
            }
            out
        }
    };
    if picks.is_empty() {
        return Err(Error::Install("the set names nothing".to_string()));
    }

    // `#1297`: the ledger is read, modified and written back under one lock, so two installs in
    // flight add two entries instead of one evicting the other.
    let _lock = LedgerLock::take(ledger_path)?;
    let mut ledger = Ledger::load(ledger_path)?;
    let mut placed: Vec<Installed> = Vec::new();
    for (from, subpath) in picks {
        match place(&from, &subpath, dest, kind, origin, checkout.commit.clone()) {
            Ok(entry) => placed.push(entry),
            Err(e) => {
                // A set is one install: a third skill that fails must not leave the first two
                // behind, because the receipt the person reads never happened.
                unplace(&placed);
                return Err(e);
            }
        }
    }
    // `#1386`: the same rule for everything after the last `place`. `files_of` and
    // `ledger.save` can both fail, and either one used to return with the skills already
    // renamed into `dest`: on disk, discovered by `skills::discover`, and named by no ledger
    // entry — so `update` refuses it as unmanaged and a retried `install` refuses it as
    // already installed. One bad byte count cost the person the ability to install at all.
    let mut done = Vec::new();
    for entry in placed.iter() {
        match files_of(Path::new(&entry.dir)) {
            Ok(files) => {
                ledger.record(entry.clone());
                done.push(Done {
                    entry: entry.clone(),
                    files,
                });
            }
            Err(e) => {
                unplace(&placed);
                return Err(e);
            }
        }
    }
    if let Err(e) = ledger.save(ledger_path) {
        unplace(&placed);
        return Err(e);
    }
    Ok(done)
}

/// Remove every directory this install put in `dest` (`#1386`).
///
/// Best-effort on purpose: this runs on the error path, and a directory that will not go must not
/// replace the error that made the install fail with a different one.
fn unplace(placed: &[Installed]) {
    for entry in placed {
        let _ = std::fs::remove_dir_all(&entry.dir);
    }
}

/// A path inside the source that cannot escape it.
///
/// The names come from a `skills.json` in somebody else's repository, so `../../etc` is a thing
/// that will be tried — and so is `escape`, a symlink to `/etc` (`#1284`). The lexical pass is the
/// fast refusal; the canonical comparison is the one that holds, because a component that is a
/// symlink passes every lexical check and resolves wherever it likes.
fn safe_join(base: &Path, rel: &str) -> Result<PathBuf, Error> {
    let candidate = Path::new(rel);
    if candidate.is_absolute() {
        return Err(Error::Install(format!(
            "`{rel}` is absolute; a source may only name a directory inside itself"
        )));
    }
    for part in candidate.components() {
        if !matches!(part, std::path::Component::Normal(_)) {
            return Err(Error::Install(format!(
                "`{rel}` reaches outside the source; a source may only name a directory inside itself"
            )));
        }
    }
    let joined = base.join(candidate);
    if !joined.is_dir() {
        return Err(Error::Install(format!(
            "the source has no directory `{rel}`"
        )));
    }
    let base = std::fs::canonicalize(base).map_err(|e| Error::io(base, e))?;
    let resolved = std::fs::canonicalize(&joined).map_err(|e| Error::io(&joined, e))?;
    if !resolved.starts_with(&base) {
        return Err(Error::Install(format!(
            "`{rel}` resolves to {}, outside the source {}; a source may only name a directory inside itself",
            resolved.display(),
            base.display()
        )));
    }
    Ok(resolved)
}

/// The skills a source's `skills.json` names.
#[derive(Debug, Deserialize)]
struct SetFile {
    #[serde(default)]
    skills: Vec<String>,
}

/// Read `skills.json` from a source, for `--set`.
pub fn read_set(base: &Path) -> Result<Vec<String>, Error> {
    let path = base.join("skills.json");
    let text = std::fs::read_to_string(&path).map_err(|e| Error::io(&path, e))?;
    let file: SetFile = serde_json::from_str(&text).map_err(|e| Error::Parse {
        path: path.clone(),
        message: e.to_string(),
    })?;
    Ok(file.skills)
}

/// What an update did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Changed {
    /// The source says the same thing as the installed copy: nothing was written.
    Same,
    /// Replaced, with what moved.
    Replaced {
        added: Vec<String>,
        changed: Vec<String>,
        removed: Vec<String>,
    },
}

/// The origin a ledger entry was installed from, read back with the parser that wrote it.
///
/// `#1285`: `update` re-derived this by hand and split on the **first** `@`, so a `git@…` origin
/// became `https://git` and an `https://user@host` one became `https://user` — every such skill
/// failed to update with a message naming a host that does not exist. The ledger stores
/// `Origin::describe()`, so `parse_origin` is the exact inverse of what wrote it.
fn origin_of(entry: &Installed) -> Result<Origin, Error> {
    if entry.source.starts_with("git:") {
        parse_origin(&entry.source)
    } else {
        // A path origin is recorded as the canonical path it was copied from. It is not a URL,
        // and `parse_origin`'s "must still exist" rule would turn a removed source into a
        // grammar error instead of the fetch failure it is.
        Ok(Origin::Path(PathBuf::from(&entry.source)))
    }
}

/// Move `stage` into `target`, keeping the old `target` at `backup` until the swap has worked.
///
/// `#1297`: these were two renames and no way back, so a failure on the second left the installed
/// skill nowhere — the directory was `.previous` and nothing named it, while the ledger still said
/// the skill was installed.
fn swap_in(target: &Path, stage: &Path, backup: &Path) -> Result<(), Error> {
    std::fs::rename(target, backup).map_err(|e| Error::io_write(target, e))?;
    if let Err(e) = std::fs::rename(stage, target) {
        // Put the installed copy back before returning: an update that failed leaves the skill it
        // was updating exactly as it was.
        let restored = std::fs::rename(backup, target);
        let _ = std::fs::remove_dir_all(stage);
        return Err(Error::Install(format!(
            "`{}` could not be replaced ({e}); {}",
            target.display(),
            if restored.is_ok() {
                "the installed copy is unchanged".to_string()
            } else {
                format!(
                    "the installed copy is at {} — move it back by hand",
                    backup.display()
                )
            }
        )));
    }
    Ok(())
}

/// Re-fetch `name` at the ref it was installed at.
///
/// A dirty target is a refusal: the edit is the one thing here that cannot be reconstructed, so it
/// is named rather than overwritten. `kind` is part of the lookup (`#1286`) — a skill and a plugin
/// of one name are two entries, and `update` must not pick the other one's directory.
pub fn update(kind: Kind, name: &str, dest: &Path, ledger_path: &Path) -> Result<Changed, Error> {
    // `#1297`: an update reads the ledger, rewrites a directory and writes the ledger back. Two of
    // them at once would interleave both, so the whole of it is one critical section.
    let _lock = LedgerLock::take(ledger_path)?;
    let mut ledger = Ledger::load(ledger_path)?;
    let entry = ledger.find(kind, name).cloned().ok_or_else(|| {
        Error::Install(format!(
            "`{name}` was not installed as a {} by this command",
            kind.noun()
        ))
    })?;
    let target = PathBuf::from(&entry.dir);
    if !target.is_dir() {
        return Err(Error::Install(format!(
            "`{name}` is not on disk any more ({}); install it again",
            target.display()
        )));
    }

    let origin = origin_of(&entry)?;
    let checkout = fetch(&origin)?;
    ensure_within(&checkout.dir, Limits::default())?;
    // The same directory has to be found again in the source (`#2195`). The ledger now says which
    // one it was: the subpath relative to the checkout root, `""` for the root itself. An entry
    // from before that field existed has only the old guess — a directory named after the skill,
    // else the root — which is kept for those entries.
    let from = match entry.subpath.as_deref() {
        Some("") => checkout.dir.clone(),
        Some(rel) => safe_join(&checkout.dir, rel)?,
        None if checkout.dir.join(name).is_dir() => checkout.dir.join(name),
        None => checkout.dir.clone(),
    };

    let upstream = files_of(&from)?;
    let on_disk = files_of(&target)?;
    // Dirty is decided against the source, not against the sizes it has now: an edit that keeps a
    // file's length is still an edit.
    let differs = |a: &[(String, u64)], b: &[(String, u64)]| {
        a.len() != b.len()
            || a.iter()
                .zip(b.iter())
                .any(|((ra, sa), (rb, sb))| ra != rb || sa != sb)
    };
    let dirty = digest_dir(&target)? != entry.digest;
    if dirty {
        // Name what moved, by comparing the copy on disk with the source it claims to be.
        let mut names: Vec<String> = Vec::new();
        for (rel, _) in &on_disk {
            let here = std::fs::read(target.join(rel)).ok();
            let there = std::fs::read(from.join(rel)).ok();
            if here != there {
                names.push(rel.clone());
            }
        }
        for (rel, _) in &upstream {
            if !on_disk.iter().any(|(r, _)| r == rel) {
                names.push(format!("{rel} (missing)"));
            }
        }
        return Err(Error::Install(format!(
            "`{name}` was edited after it was installed ({}); nothing was written — remove it and install again if that is what you want",
            if names.is_empty() {
                "contents differ".to_string()
            } else {
                names.join(", ")
            }
        )));
    }
    if digest_dir(&from)? == entry.digest && !differs(&upstream, &on_disk) {
        return Ok(Changed::Same);
    }

    let mut added = Vec::new();
    let mut changed = Vec::new();
    for (rel, size) in &upstream {
        match on_disk.iter().find(|(r, _)| r == rel) {
            None => added.push(rel.clone()),
            Some((_, old)) if old != size => changed.push(rel.clone()),
            Some(_) => {
                // Same length, different bytes: the digest says so, and a receipt that called this
                // "unchanged" would be lying about a file it did write.
                if std::fs::read(target.join(rel)).ok() != std::fs::read(from.join(rel)).ok() {
                    changed.push(rel.clone());
                }
            }
        }
    }
    let removed: Vec<String> = on_disk
        .iter()
        .map(|(rel, _)| rel.clone())
        .filter(|rel| !upstream.iter().any(|(r, _)| r == rel))
        .collect();

    let stage = dest.join(format!(".{name}.updating"));
    let _ = std::fs::remove_dir_all(&stage);
    if let Err(e) = copy_tree(&from, &stage) {
        let _ = std::fs::remove_dir_all(&stage);
        return Err(e);
    }
    if let Err(e) = verify(&stage, entry.kind, name) {
        let _ = std::fs::remove_dir_all(&stage);
        return Err(e);
    }
    // `#1551`: the digest of the new copy is taken while it is still the stage. Asking after
    // `swap_in` meant a failure there left the new files installed against the old ledger digest
    // (so every later `update` called them locally edited) with `.previous` sitting beside them.
    let digest = digest_stage(&stage)?;
    let backup = dest.join(format!(".{name}.previous"));
    let _ = std::fs::remove_dir_all(&backup);
    swap_in(&target, &stage, &backup)?;

    let mut entry = entry;
    entry.digest = digest;
    entry.commit = checkout.commit.clone();
    entry.installed_ms = now_ms();
    ledger.record(entry);
    if let Err(e) = ledger.save(ledger_path) {
        // The new copy is on disk and the ledger still holds the old digest, which the dirty check
        // would then report as a local edit forever (`#1297`): put the installed copy back.
        let _ = std::fs::remove_dir_all(&target);
        let restored = std::fs::rename(&backup, &target);
        return Err(if restored.is_ok() {
            e
        } else {
            Error::Install(format!(
                "the ledger could not be saved ({e}) and the previous copy is at {}",
                backup.display()
            ))
        });
    }
    let _ = std::fs::remove_dir_all(&backup);
    Ok(Changed::Replaced {
        added,
        changed,
        removed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp() -> TempDir {
        TempDir::new("test").unwrap()
    }

    /// A skill directory with one file the frontmatter parser accepts.
    fn skill(dir: &Path, name: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: a test skill\n---\n\nbody\n"),
        )
        .unwrap();
        std::fs::write(dir.join("notes.txt"), "one\n").unwrap();
    }

    fn commit(repo: &Path, message: &str) {
        git(&["add", "-A"], repo).unwrap();
        git(
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "commit",
                "--quiet",
                "-m",
                message,
            ],
            repo,
        )
        .unwrap();
    }

    /// `#1199`: a copy records where it came from, and the files it wrote.
    #[test]
    fn installing_from_a_path_records_where_it_came_from() {
        let root = temp();
        let source = root.0.join("library/my-skill");
        skill(&source, "my-skill");
        let dest = root.0.join("skills");
        let ledger = root.0.join("state/installed.json");

        let done = install(
            &Origin::Path(source.clone()),
            Pick::Root,
            Kind::Skill,
            &dest,
            &ledger,
        )
        .unwrap();
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].entry.name, "my-skill");
        assert_eq!(done[0].entry.kind, Kind::Skill);
        assert!(
            done[0].files.iter().any(|(rel, _)| rel == "SKILL.md"),
            "{:?}",
            done[0].files
        );
        assert!(dest.join("my-skill/SKILL.md").is_file());

        let saved = Ledger::load(&ledger).unwrap();
        let entry = saved.find(Kind::Skill, "my-skill").expect("recorded");
        assert_eq!(entry.digest, digest_dir(&dest.join("my-skill")).unwrap());
        assert_eq!(
            entry.source,
            source.canonicalize().unwrap().display().to_string()
        );
    }

    /// `#2810`: a plugin installed from a `git:` repository is named by its manifest, not by the
    /// temp directory the clone landed in. Every `git:`-root install used to fail `verify` with
    /// "declares `name = …` but its directory is `eclipse-fetch-…`" — invisible while an index
    /// entry could point at a local path, and fatal the moment an index is restricted to
    /// repositories.
    #[test]
    fn a_plugin_cloned_from_git_is_named_by_its_manifest() {
        let root = temp();
        let repo = root.0.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&["init", "--quiet"], &repo).unwrap();
        std::fs::write(
            repo.join("plugin.toml"),
            "name = \"pdf-tools\"\nversion = \"1.2.0\"\ndescription = \"Read PDFs\"\napi = 2\n",
        )
        .unwrap();
        commit(&repo, "one");
        let dest = root.0.join("plugins");
        let ledger = root.0.join("state/installed.json");
        let origin = Origin::Git {
            url: repo.display().to_string(),
            reference: None,
        };
        let done = install(&origin, Pick::Root, Kind::Plugin, &dest, &ledger)
            .expect("a git-root plugin install must work");
        assert_eq!(
            done[0].entry.name, "pdf-tools",
            "the name comes from the manifest, not the checkout directory"
        );
        assert!(
            dest.join("pdf-tools/plugin.toml").is_file(),
            "and it is installed under that name"
        );
    }

    /// `#1199`: a ref is pinned to the commit it resolved to, and a moved branch does not change
    /// what an already-installed copy says it got.
    #[test]
    fn a_git_ref_is_pinned_and_the_commit_is_recorded() {
        let root = temp();
        let repo = root.0.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&["init", "--quiet"], &repo).unwrap();
        skill(&repo.join("my-skill"), "my-skill");
        commit(&repo, "one");
        git(&["tag", "v1"], &repo).unwrap();
        let pinned = git(&["rev-parse", "HEAD"], &repo).unwrap();

        let dest = root.0.join("skills");
        let ledger = root.0.join("state/installed.json");
        let origin = Origin::Git {
            url: repo.display().to_string(),
            reference: Some("v1".to_string()),
        };
        let done = install(
            &origin,
            Pick::Named("my-skill".into()),
            Kind::Skill,
            &dest,
            &ledger,
        )
        .unwrap();
        assert_eq!(done[0].entry.commit.as_deref(), Some(pinned.as_str()));
        assert_eq!(done[0].entry.reference.as_deref(), Some("v1"));
        assert_eq!(done[0].entry.source, format!("git:{}@v1", repo.display()));

        // The branch moves; the installed copy still names the commit it was taken at.
        std::fs::write(repo.join("my-skill/notes.txt"), "two\n").unwrap();
        commit(&repo, "two");
        let saved = Ledger::load(&ledger).unwrap();
        assert_eq!(
            saved
                .find(Kind::Skill, "my-skill")
                .unwrap()
                .commit
                .as_deref(),
            Some(pinned.as_str())
        );
        // The tag still names the commit it named, so an update at `v1` finds nothing to do: that
        // is the pinning property, and it is why the commit is recorded rather than the tag alone.
        let changed = update(Kind::Skill, "my-skill", &dest, &ledger).unwrap();
        assert!(matches!(changed, Changed::Same), "{changed:?}");
    }

    /// `#1199`: an edited install is a refusal that names the file, and the edit survives it.
    #[test]
    fn a_dirty_target_is_a_refusal() {
        let root = temp();
        let source = root.0.join("src/my-skill");
        skill(&source, "my-skill");
        let dest = root.0.join("skills");
        let ledger = root.0.join("state/installed.json");
        install(
            &Origin::Path(source.clone()),
            Pick::Root,
            Kind::Skill,
            &dest,
            &ledger,
        )
        .unwrap();

        std::fs::write(dest.join("my-skill/notes.txt"), "edited\n").unwrap();
        let err = update(Kind::Skill, "my-skill", &dest, &ledger).unwrap_err();
        assert!(err.to_string().contains("was edited"), "{err}");
        assert!(
            err.to_string().contains("notes.txt"),
            "names the file: {err}"
        );
        assert_eq!(
            std::fs::read_to_string(dest.join("my-skill/notes.txt")).unwrap(),
            "edited\n"
        );
    }

    /// `#2195`: a skill installed from a nested path is updated from that same path. The ledger
    /// kept only the repo URL and the directory's own name, so `update` looked for `dest/skills`…
    /// missed, fell back to the repository root, and compared the skill against the whole repo.
    #[test]
    fn an_update_reads_a_nested_install_from_the_path_it_came_from() {
        let root = temp();
        let repo = root.0.join("repo");
        let source = repo.join("skills/my-skill");
        skill(&source, "my-skill");
        std::fs::write(repo.join("README.md"), "the repository\n").unwrap();
        let dest = root.0.join("skills");
        let ledger = root.0.join("state/installed.json");

        let done = install(
            &Origin::Path(repo.clone()),
            Pick::Named("skills/my-skill".into()),
            Kind::Skill,
            &dest,
            &ledger,
        )
        .unwrap();
        assert_eq!(
            done[0].entry.subpath.as_deref(),
            Some("skills/my-skill"),
            "the ledger remembers which directory of the source was installed"
        );

        std::fs::write(source.join("notes.txt"), "two\n").unwrap();
        match update(Kind::Skill, "my-skill", &dest, &ledger).unwrap() {
            Changed::Replaced {
                added,
                changed,
                removed,
            } => {
                assert_eq!(changed, vec!["notes.txt".to_string()]);
                assert!(added.is_empty(), "{added:?}");
                assert!(removed.is_empty(), "{removed:?}");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            std::fs::read_to_string(dest.join("my-skill/notes.txt")).unwrap(),
            "two\n"
        );
        assert!(
            !dest.join("my-skill/README.md").exists(),
            "the repository root was not what got updated"
        );
    }

    /// `#1199`: a clean target at the same source is `Same`; one whose source moved is replaced
    /// with a report of what moved.
    #[test]
    fn a_clean_update_reports_what_changed() {
        let root = temp();
        let source = root.0.join("src/my-skill");
        skill(&source, "my-skill");
        let dest = root.0.join("skills");
        let ledger = root.0.join("state/installed.json");
        install(
            &Origin::Path(source.clone()),
            Pick::Root,
            Kind::Skill,
            &dest,
            &ledger,
        )
        .unwrap();
        assert_eq!(
            update(Kind::Skill, "my-skill", &dest, &ledger).unwrap(),
            Changed::Same
        );

        std::fs::write(source.join("notes.txt"), "two\n").unwrap();
        std::fs::write(source.join("extra.md"), "new\n").unwrap();
        match update(Kind::Skill, "my-skill", &dest, &ledger).unwrap() {
            Changed::Replaced {
                added,
                changed,
                removed,
            } => {
                assert_eq!(added, vec!["extra.md".to_string()]);
                assert_eq!(changed, vec!["notes.txt".to_string()]);
                assert!(removed.is_empty());
            }
            other => panic!("expected a replacement, got {other:?}"),
        }
        assert_eq!(
            std::fs::read_to_string(dest.join("my-skill/notes.txt")).unwrap(),
            "two\n"
        );
    }

    /// `#1199`: a directory with no `SKILL.md`, or one that does not parse, fails the install and
    /// leaves nothing behind — a half-written skill directory is the bug this avoids.
    #[test]
    fn a_bad_skill_fails_the_install_and_leaves_nothing() {
        let root = temp();
        let source = root.0.join("src/broken");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("SKILL.md"), "no frontmatter here\n").unwrap();
        let dest = root.0.join("skills");
        let ledger = root.0.join("state/installed.json");
        let err = install(
            &Origin::Path(source),
            Pick::Root,
            Kind::Skill,
            &dest,
            &ledger,
        )
        .unwrap_err();
        assert!(err.to_string().contains("SKILL.md"), "{err}");
        assert!(!dest.join("broken").exists(), "nothing was installed");
        assert!(!dest.join(".broken.installing").exists(), "no staging left");
        assert!(Ledger::load(&ledger).unwrap().installed.is_empty());
    }

    /// `#1386`: everything after the last `place` can still fail, and a skill that is on disk with
    /// no ledger entry is one nobody can install again — the next `install` refuses it as already
    /// installed and `update` refuses it as unmanaged. The ledger write is made to fail here by
    /// pointing it at a directory this process may read but not write.
    #[cfg(unix)]
    #[test]
    fn a_ledger_that_cannot_be_written_leaves_no_skill_behind() {
        use std::os::unix::fs::PermissionsExt;
        let root = temp();
        let source = root.0.join("library/one");
        skill(&source, "one");
        let dest = root.0.join("skills");
        // The lock file has to exist already: `flock` is a write-open of an existing file, which a
        // read-only directory still allows, so the install gets all the way to the ledger write
        // before it fails. That is the window `#1386` is about.
        let state = root.0.join("state");
        std::fs::create_dir_all(&state).unwrap();
        let ledger = state.join("installed.json");
        std::fs::write(state.join("installed.json.lock"), "").unwrap();
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o555)).unwrap();

        let err = install(
            &Origin::Path(source),
            Pick::Root,
            Kind::Skill,
            &dest,
            &ledger,
        )
        .unwrap_err();
        // Put the directory back before asserting, so a failure reports the error and not a
        // `TempDir` that could not clean itself up.
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            err.to_string().contains("installed.json"),
            "the install should have failed on the ledger write: {err}"
        );
        assert!(
            !dest.join("one").exists(),
            "the skill was left in dest with no ledger entry: nobody can install it again"
        );
        assert!(
            !dest.join(".one.installing").exists(),
            "the staging directory was left behind"
        );
    }

    /// `#1199`: a set is one install — what `skills.json` names is copied, and a member that does
    /// not parse takes the whole set with it rather than leaving half a library behind.
    #[test]
    fn a_set_installs_what_it_names_and_rolls_back_a_failure() {
        let root = temp();
        let source = root.0.join("library");
        skill(&source.join("one"), "one");
        skill(&source.join("two"), "two");
        std::fs::write(
            source.join("skills.json"),
            "{\"skills\": [\"one\", \"two\"]}\n",
        )
        .unwrap();
        let dest = root.0.join("skills");
        let ledger = root.0.join("state/installed.json");

        let done = install(
            &Origin::Path(source.clone()),
            Pick::Set,
            Kind::Skill,
            &dest,
            &ledger,
        )
        .unwrap();
        assert_eq!(
            done.iter()
                .map(|d| d.entry.name.as_str())
                .collect::<Vec<_>>(),
            vec!["one", "two"]
        );
        assert_eq!(Ledger::load(&ledger).unwrap().installed.len(), 2);

        // The same set with a broken second member: the first is removed again.
        let broken = root.0.join("library2");
        skill(&broken.join("one"), "one");
        std::fs::create_dir_all(broken.join("two")).unwrap();
        std::fs::write(broken.join("two/SKILL.md"), "no frontmatter\n").unwrap();
        std::fs::write(
            broken.join("skills.json"),
            "{\"skills\": [\"one\", \"two\"]}\n",
        )
        .unwrap();
        let dest2 = root.0.join("skills2");
        let ledger2 = root.0.join("state/installed2.json");
        let err = install(
            &Origin::Path(broken),
            Pick::Set,
            Kind::Skill,
            &dest2,
            &ledger2,
        )
        .unwrap_err();
        assert!(err.to_string().contains("SKILL.md"), "{err}");
        assert!(
            !dest2.join("one").exists(),
            "the first member was rolled back"
        );
        assert!(Ledger::load(&ledger2).unwrap().installed.is_empty());
    }

    /// `#1199`: a plugin is verified by the manifest the loader would read, so a directory that
    /// would be skipped at startup fails the install instead.
    #[test]
    fn a_plugin_is_verified_by_its_manifest() {
        let root = temp();
        let dest = root.0.join("plugins");
        let ledger = root.0.join("state/installed.json");

        let nameless = root.0.join("src/nameless");
        std::fs::create_dir_all(&nameless).unwrap();
        std::fs::write(nameless.join("plugin.toml"), "version = \"0.1.0\"\n").unwrap();
        let err = install(
            &Origin::Path(nameless),
            Pick::Root,
            Kind::Plugin,
            &dest,
            &ledger,
        )
        .unwrap_err();
        assert!(err.to_string().contains("no `name`"), "{err}");

        let good = root.0.join("src/good");
        std::fs::create_dir_all(&good).unwrap();
        std::fs::write(
            good.join("plugin.toml"),
            "name = \"good\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        let done = install(
            &Origin::Path(good),
            Pick::Root,
            Kind::Plugin,
            &dest,
            &ledger,
        )
        .unwrap();
        assert_eq!(done[0].entry.kind, Kind::Plugin);
        assert!(dest.join("good/plugin.toml").is_file());
    }

    /// `#2196`: a plugin's `name` has to be its directory name — `plugins::read_manifest` refuses
    /// any manifest that disagrees, so an install of one "succeeded" and the plugin was reported
    /// broken at the next startup instead.
    #[test]
    fn a_plugin_named_differently_from_its_directory_is_refused() {
        let root = temp();
        let dest = root.0.join("plugins");
        let ledger = root.0.join("state/installed.json");
        let source = root.0.join("src/foo");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(
            source.join("plugin.toml"),
            "name = \"bar\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();

        let err = install(
            &Origin::Path(source),
            Pick::Root,
            Kind::Plugin,
            &dest,
            &ledger,
        )
        .unwrap_err();
        let text = err.to_string();
        assert!(text.contains("`name = \"bar\"`"), "{text}");
        assert!(text.contains("`foo`"), "it names the directory too: {text}");
        assert!(!dest.join("foo").exists(), "nothing was installed");
        assert!(
            Ledger::load(&ledger).unwrap().installed.is_empty(),
            "and nothing was recorded"
        );
    }

    /// `#2197`: discovery keys a skill by its frontmatter `name`, and equal names resolve
    /// last-wins — so a directory of another name declaring an installed skill's `name` was a
    /// silent shadow. The install is refused, and the skill that was there is untouched.
    #[test]
    fn a_skill_that_would_shadow_an_installed_name_is_refused() {
        let root = temp();
        let dest = root.0.join("skills");
        let ledger = root.0.join("state/installed.json");
        std::fs::create_dir_all(&dest).unwrap();
        skill(&dest.join("existing-skill"), "existing-skill");

        let source = root.0.join("src/new-dir");
        skill(&source, "existing-skill");
        let err = install(
            &Origin::Path(source),
            Pick::Root,
            Kind::Skill,
            &dest,
            &ledger,
        )
        .unwrap_err();
        let text = err.to_string();
        assert!(text.contains("`existing-skill`"), "{text}");
        assert!(text.contains("shadow"), "{text}");
        assert!(!dest.join("new-dir").exists(), "nothing was installed");
        assert!(
            dest.join("existing-skill/SKILL.md").is_file(),
            "the skill that was already there is untouched"
        );
    }

    /// `#2271`: discovery loads skills inside category folders (`<dest>/<category>/<skill>/`), and
    /// `shadowed_by` looked only at the direct children of `dest` — so an install that declared a
    /// name already present under a category folder was let through and shadowed it.
    #[test]
    fn a_skill_inside_a_category_folder_is_found_when_a_name_would_shadow_it() {
        let root = temp();
        let dest = root.0.join("skills");
        let ledger = root.0.join("state/installed.json");
        std::fs::create_dir_all(dest.join("ops")).unwrap();
        skill(&dest.join("ops/deploy"), "deploy");

        let source = root.0.join("src/my-deploy");
        skill(&source, "deploy");
        let err = install(
            &Origin::Path(source),
            Pick::Root,
            Kind::Skill,
            &dest,
            &ledger,
        )
        .unwrap_err();
        let text = err.to_string();
        assert!(text.contains("`deploy`"), "{text}");
        assert!(text.contains("shadow"), "{text}");
        assert!(
            text.contains("ops/deploy"),
            "it names the copy it found: {text}"
        );
        assert!(!dest.join("my-deploy").exists(), "nothing was installed");
        assert!(
            dest.join("ops/deploy/SKILL.md").is_file(),
            "the skill that was already there is untouched"
        );
    }

    /// `#1199`: a name that reaches outside the source is refused before anything is read from it.
    #[test]
    fn an_absolute_path_in_the_source_is_refused() {
        let root = temp();
        let base = root.0.join("repo");
        std::fs::create_dir_all(&base).unwrap();
        for bad in ["../../etc", "/etc", "a/../../b"] {
            let err = safe_join(&base, bad).unwrap_err();
            let text = err.to_string();
            assert!(
                text.contains("outside the source") || text.contains("is absolute"),
                "{bad}: {text}"
            );
        }
    }

    /// `#1273`: a ref reaches `git fetch` as an argument, and git parses `--upload-pack=sh` there
    /// as an option — `/bin/echo`-proved remote execution from one pasted `skills install`
    /// argument. The refusal is in the parser, before any process exists.
    #[test]
    fn a_ref_that_looks_like_an_option_is_refused() {
        for bad in [
            "git:github.com/u/r@--upload-pack=sh",
            "git:github.com/u/r@-c",
            "git:https://host/u/r.git@--depth=0",
            "git:ext::sh -c touch /tmp/pwned",
            "git:file::/tmp/repo",
            "git:github.com/u/r@",
        ] {
            let err = parse_origin(bad).unwrap_err();
            let text = err.to_string();
            assert!(
                text.contains("option")
                    || text.contains("`::`")
                    || text.contains("empty")
                    || text.contains("transport"),
                "{bad}: {text}"
            );
        }
        // The backstop as well: an origin built by hand — a ledger written by an older version —
        // is refused before `git init` runs, not after git has parsed the ref.
        let err = fetch(&Origin::Git {
            url: "/nonexistent/repository".to_string(),
            reference: Some("--upload-pack=/bin/echo".to_string()),
        })
        .map(|_| ())
        .unwrap_err();
        assert!(err.to_string().contains("option"), "{err}");
        // A ref that is a name still parses.
        assert!(parse_origin("git:github.com/u/r@v1.2.3").is_ok());
        assert!(parse_origin("git:github.com/u/r@main").is_ok());
    }

    /// `#1285`: the ledger stores `Origin::describe()`, so parsing it back has to give the same
    /// origin — for an SSH spelling, a URL with a user, and one with a ref.
    #[test]
    fn the_origin_a_ledger_records_parses_back_to_itself() {
        for text in [
            "git:git@github.com:u/r",
            "git:https://user@host/r.git",
            "git:https://host/r.git@v1",
        ] {
            let parsed = parse_origin(text).unwrap();
            assert_eq!(parsed.describe(), text, "{text}");
            assert_eq!(origin_of(&entry_from(text)).unwrap(), parsed, "{text}");
        }
        // The defect itself: a first-`@` split turned this into `https://git`.
        let ssh = entry_from("git:git@github.com:u/r@v2");
        match origin_of(&ssh).unwrap() {
            Origin::Git { url, reference } => {
                assert_eq!(url, "git@github.com:u/r");
                assert_eq!(reference.as_deref(), Some("v2"));
            }
            other => panic!("{other:?}"),
        }
    }

    /// The ledger row `text` would have produced, for the round-trip test above.
    fn entry_from(source: &str) -> Installed {
        Installed {
            kind: Kind::Skill,
            name: "r".to_string(),
            dir: "/skills/r".to_string(),
            source: source.to_string(),
            subpath: None,
            reference: None,
            commit: None,
            installed_ms: 0,
            digest: String::new(),
        }
    }

    /// `#1283`: a checkout that ships a symlink is not installed. `is_dir()`/`fs::copy` followed
    /// the link, so `ssh -> ~/.ssh` put key material in the skill and `loop -> ..` recursed; the
    /// entry's own type is what decides now, and the refusal names the path.
    #[test]
    fn a_checkout_that_ships_a_symlink_is_refused() {
        let root = temp();
        let dest = root.0.join("skills");
        let ledger = root.0.join("state/installed.json");
        let outside = root.0.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("id_ed25519"), "PRIVATE KEY\n").unwrap();

        // A directory link that leaves the checkout.
        let source = root.0.join("library/escape");
        skill(&source, "escape");
        std::os::unix::fs::symlink(&outside, source.join("keys")).unwrap();
        let err = install(
            &Origin::Path(source),
            Pick::Root,
            Kind::Skill,
            &dest,
            &ledger,
        )
        .unwrap_err();
        assert!(err.to_string().contains("keys"), "{err}");
        assert!(
            !dest.join("escape").exists() && !dest.join(".escape.installing").exists(),
            "nothing was installed and no staging was left"
        );

        // A link to a file, and a link that loops: both are refused rather than followed or
        // recursed into.
        for (name, target) in [
            ("alias", PathBuf::from("notes.txt")),
            ("loop", PathBuf::from(".")),
        ] {
            let source = root.0.join(format!("library/{name}-skill"));
            skill(&source, name);
            std::os::unix::fs::symlink(&target, source.join(name)).unwrap();
            let err = install(
                &Origin::Path(source),
                Pick::Root,
                Kind::Skill,
                &dest,
                &ledger,
            )
            .unwrap_err();
            assert!(err.to_string().contains(name), "{name}: {err}");
        }
    }

    /// `#1284`: a `skills.json` names `escape`, a symlink out of the checkout — every lexical
    /// check passes and the resolved path is what catches it. A nested real directory still works.
    #[test]
    fn a_name_that_resolves_through_a_symlink_is_refused() {
        let root = temp();
        let base = root.0.join("repo");
        std::fs::create_dir_all(base.join("nested/deeper")).unwrap();
        std::fs::create_dir_all(root.0.join("outside")).unwrap();
        std::os::unix::fs::symlink(root.0.join("outside"), base.join("escape")).unwrap();

        let err = safe_join(&base, "escape").unwrap_err();
        let text = err.to_string();
        assert!(text.contains("outside the source"), "{text}");
        assert!(
            text.contains(&root.0.join("outside").display().to_string()),
            "names the resolved path: {text}"
        );
        assert_eq!(
            safe_join(&base, "nested/deeper").unwrap(),
            base.join("nested/deeper").canonicalize().unwrap()
        );
    }

    /// `#1286`: the ledger is keyed on `(kind, name)`. A skill and a plugin called `x` are two
    /// installs, in two directories, and recording the second must not evict the first — that left
    /// its files on disk with nothing that knew where they came from.
    #[test]
    fn a_skill_and_a_plugin_of_one_name_are_two_entries() {
        let root = temp();
        let skills = root.0.join("skills");
        let plugins = root.0.join("plugins");
        let ledger = root.0.join("state/installed.json");

        let as_skill = root.0.join("src/skill/x");
        skill(&as_skill, "x");
        let as_plugin = root.0.join("src/plugin/x");
        std::fs::create_dir_all(&as_plugin).unwrap();
        std::fs::write(
            as_plugin.join("plugin.toml"),
            "name = \"x\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();

        install(
            &Origin::Path(as_skill),
            Pick::Root,
            Kind::Skill,
            &skills,
            &ledger,
        )
        .unwrap();
        install(
            &Origin::Path(as_plugin),
            Pick::Root,
            Kind::Plugin,
            &plugins,
            &ledger,
        )
        .unwrap();

        let saved = Ledger::load(&ledger).unwrap();
        assert_eq!(saved.installed.len(), 2, "{:?}", saved.installed);
        assert!(saved.find(Kind::Skill, "x").is_some());
        assert!(saved.find(Kind::Plugin, "x").is_some());
        assert_eq!(
            saved.find(Kind::Skill, "x").unwrap().dir,
            skills.join("x").display().to_string()
        );
        assert_eq!(
            saved.find(Kind::Plugin, "x").unwrap().dir,
            plugins.join("x").display().to_string()
        );

        // `update` stays in its lane too: the skill is found under its own kind, and an entry that
        // is only a plugin is not reachable as a skill.
        assert_eq!(
            update(Kind::Skill, "x", &skills, &ledger).unwrap(),
            Changed::Same
        );
        let only_plugin = root.0.join("src/plugin/only-plugin");
        std::fs::create_dir_all(&only_plugin).unwrap();
        std::fs::write(
            only_plugin.join("plugin.toml"),
            "name = \"only-plugin\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        install(
            &Origin::Path(only_plugin),
            Pick::Root,
            Kind::Plugin,
            &plugins,
            &ledger,
        )
        .unwrap();
        let err = update(Kind::Skill, "only-plugin", &skills, &ledger).unwrap_err();
        assert!(
            err.to_string().contains("not installed as a skill"),
            "{err}"
        );
    }

    /// `#1297`: the second rename fails and the installed copy is put back. Proven directly on the
    /// swap, because the failure a person hits — a stage that vanished, a full disk — is not
    /// something a test can arrange through a public entry point.
    #[test]
    fn a_second_rename_that_fails_puts_the_installed_copy_back() {
        let root = temp();
        let dest = root.0.join("skills");
        let target = dest.join("my-skill");
        skill(&target, "my-skill");
        let stage = dest.join(".my-skill.updating");
        let backup = dest.join(".my-skill.previous");
        // No stage on disk: the rename into place fails with ENOENT.
        let err = swap_in(&target, &stage, &backup).unwrap_err();
        assert!(err.to_string().contains("unchanged"), "{err}");
        assert!(
            target.join("SKILL.md").is_file(),
            "the installed copy is back where it was"
        );
        assert!(!backup.exists(), "and nothing is left in `.previous`");
    }

    /// `#1297`: the ledger's read-modify-write is exclusive, so two installs that overlap both
    /// survive in it instead of the second reading a ledger the first has not written yet.
    #[test]
    fn the_ledger_is_locked_across_the_read_modify_write() {
        let root = temp();
        let ledger = root.0.join("state/installed.json");
        let held = LedgerLock::take(&ledger).unwrap();
        assert!(
            ledger.with_file_name("installed.json.lock").exists(),
            "the lock lives beside the ledger"
        );

        let (started, started_rx) = std::sync::mpsc::channel();
        let (added, added_rx) = std::sync::mpsc::channel();
        let path = ledger.clone();
        let skills = root.0.join("skills");
        let source = root.0.join("src/late");
        skill(&source, "late");
        let worker = std::thread::spawn(move || {
            started.send(()).unwrap();
            let done = install(
                &Origin::Path(source),
                Pick::Root,
                Kind::Skill,
                &skills,
                &path,
            );
            added.send(()).unwrap();
            done
        });
        started_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert!(
            added_rx
                .recv_timeout(std::time::Duration::from_millis(500))
                .is_err(),
            "the install must wait for the ledger, not write past it"
        );
        drop(held);
        added_rx
            .recv_timeout(std::time::Duration::from_secs(20))
            .unwrap();
        worker.join().unwrap().unwrap();
        assert_eq!(Ledger::load(&ledger).unwrap().installed.len(), 1);
    }

    /// `#1297`: `http://` and `git://` are unauthenticated, so nothing is installed over them.
    #[test]
    fn only_authenticated_transports_are_accepted() {
        for bad in [
            "git:http://host/u/r",
            "git:git://host/u/r",
            "git:ftp://host/u/r",
        ] {
            let err = parse_origin(bad).unwrap_err();
            let text = err.to_string();
            assert!(
                text.contains("unauthenticated") || text.contains("https://"),
                "{bad}: {text}"
            );
        }
        for good in [
            "git:https://host/u/r",
            "git:ssh://git@host/u/r",
            "git:git@github.com:u/r",
            "git:host/u/r",
        ] {
            assert!(parse_origin(good).is_ok(), "{good}");
        }
    }

    /// `#1297`: a copy stops at its ceiling. The limit is injected small, so the test proves the
    /// refusal without writing a huge file anywhere.
    #[test]
    fn a_copy_past_its_ceiling_is_refused() {
        let root = temp();
        let from = root.0.join("src/plain");
        std::fs::create_dir_all(&from).unwrap();
        std::fs::write(from.join("five.txt"), "12345").unwrap();

        let to = root.0.join("out");
        let tiny = Limits {
            file_bytes: 4,
            ..Limits::default()
        };
        let err = copy_tree_with(&from, &to, tiny).unwrap_err();
        assert!(err.to_string().contains("five.txt"), "{err}");
        assert!(!to.join("five.txt").exists(), "nothing was copied");

        // The same ceiling holds for the digest, which used to read every file whole.
        let err = digest_dir_with(&from, tiny).unwrap_err();
        assert!(err.to_string().contains("five.txt"), "{err}");
    }

    /// `#2008`: a file the digest cannot read is an I/O error naming that file. Hashing it as empty
    /// bytes read as a local edit when the installed copy was not empty, and as untouched when it
    /// was — either way `update` acted on a tree it had not actually measured.
    #[cfg(unix)]
    #[test]
    fn a_digest_of_a_tree_with_an_unreadable_file_fails() {
        use std::os::unix::fs::PermissionsExt;
        let root = temp();
        let dir = root.0.join("src/skill");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SKILL.md"), "# skill\n").unwrap();
        let locked = dir.join("locked.txt");
        std::fs::write(&locked, "text nobody may read").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&locked).is_ok() {
            // Root ignores the mode, so there is no unreadable file to make here and the assertion
            // would be about the runner's uid rather than about the digest.
            return;
        }
        let err = digest_dir(&dir).expect_err("an unreadable file is not hashed as empty");
        assert!(err.to_string().contains("locked.txt"), "{err}");
    }

    /// `#1297`: file count and depth are ceilings too — a tree that is not a skill is refused
    /// instead of walked, copied and digested.
    #[test]
    fn a_tree_past_its_count_or_depth_ceiling_is_refused() {
        let root = temp();
        let flat = root.0.join("src/flat");
        std::fs::create_dir_all(&flat).unwrap();
        for name in ["a.txt", "b.txt"] {
            std::fs::write(flat.join(name), "x").unwrap();
        }
        let one_file = Limits {
            files: 1,
            ..Limits::default()
        };
        let err = walk_with(&flat, one_file).unwrap_err();
        assert!(err.to_string().contains("more than 1 files"), "{err}");

        let deep = root.0.join("src/deep/one/two");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("leaf.txt"), "x").unwrap();
        let shallow = Limits {
            depth: 1,
            ..Limits::default()
        };
        // The checkout is held to the same depth: `install` refuses where it fetched from.
        let err = ensure_within(&root.0.join("src/deep"), shallow).unwrap_err();
        assert!(err.to_string().contains("nested deeper"), "{err}");
        let err = walk_with(&root.0.join("src/deep"), shallow).unwrap_err();
        assert!(err.to_string().contains("nested deeper"), "{err}");
    }

    /// `#1199`: the spelling a person types round-trips, including a URL that carries a user.
    #[test]
    fn a_git_origin_parses_and_expands() {
        match parse_origin("git:github.com/mmhorda/skills@v1").unwrap() {
            Origin::Git { url, reference } => {
                assert_eq!(url, "https://github.com/mmhorda/skills");
                assert_eq!(reference.as_deref(), Some("v1"));
            }
            other => panic!("{other:?}"),
        }
        match parse_origin("git:https://git@example.com/x.git").unwrap() {
            Origin::Git { url, reference } => {
                assert_eq!(url, "https://git@example.com/x.git");
                assert_eq!(reference, None);
            }
            other => panic!("{other:?}"),
        }
        assert!(parse_origin("git:").is_err());
        assert!(parse_origin("/nonexistent/path/here").is_err());
    }
}
