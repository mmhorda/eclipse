//! `#810`: the workspace the agent writes into — five read routes, and two writes behind a key.
//!
//! Every file tool is confined to `Config::workspace_root`, and the confinement is one function —
//! `eclipse_core::tools::confine` — that resolves the requested path against that root and refuses
//! it when the nearest existing ancestor leaves it. This module does not write a second rule for
//! "is this inside the workspace"; it calls that one. A second implementation is how one surface
//! comes to allow what another refuses.
//!
//! What it answers:
//!
//! * `GET /api/fs/list?path=.` — one directory level, with a cap and a count of what was left out.
//! * `GET /api/fs/read-text?path=…` — a bounded read for a preview, or a sentence saying binary.
//! * `GET /api/fs/download?path=…` — the bytes, as an attachment.
//! * `POST /api/fs/put?path=<dir>` — a file in, as a base64 `data:` URL.
//! * `POST /api/fs/remove?path=…` — a file or a confirmed directory out, to `<state>/trash/…`.
//!
//! The two writes are the only ones, they are off unless `[web] files_write = true`, and neither can
//! unlink anything: a remove is a move into the trash, and an upload will not replace a file that is
//! already there unless the caller says so. `#1350` is where they came from, and the reason they are
//! gated is that a page which can write is a new capability rather than a wider read.
//!
//! Two classes of path are refused on top of the confinement, both for the reason the shell's own
//! sandbox refuses them: `.env` and its variants (a secret the agent is not handed either), and
//! everything in `[tools] shell_isolate_hide` — `~/.ssh`, `~/.gnupg`, `~/.aws`, `~/.hermes` by
//! default. A page that could list what the sandbox binds `/dev/null` over would be a wider door to
//! the same directory.
//!
//! The attachments store and the Telegram lane's inbox are reachable, but only by a request that
//! names them: the listing starts at the workspace, and `#1348` added them to the same read roots
//! the file tools use, so a file the turn handed the model can be previewed and downloaded here
//! instead of being a path nothing could open. Reachable for a *read*, and only for a read: both
//! write routes resolve against the workspace alone (`#1434`), because the store holds the person's
//! own original and the inbox is where a bot reads documents.

use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::app::Shared;

/// Entries one listing answers with. A directory over this says how many it left out rather than
/// answering a page that has to render ten thousand rows.
const LIST_CAP: usize = 500;
/// What a text preview reads. A file over this is refused naming its size, not truncated silently:
/// a preview of the first quarter of a document reads like the whole document.
const TEXT_CAP: usize = 256 * 1024;
/// What a download may carry.
const DOWNLOAD_CAP: u64 = 64 * 1024 * 1024;

#[derive(Debug, Deserialize)]
pub struct Ask {
    pub path: Option<String>,
}

/// Where the routes may look, and what they may not.
struct Scope {
    /// The workspace: the listing's base, and the one root a write would use.
    root: PathBuf,
    /// Every directory a read may name — the workspace, the attachments store, the lane inbox
    /// (`#1348`). The pane could not open a file the person had attached; the path the turn gave
    /// the model and the path the page could serve were two different answers.
    roots: Vec<PathBuf>,
    /// Every path a stored reply handed over on a `MEDIA:` line (`#2602`). The marker is the
    /// permission for that one file, so a render lane's clip outside every root — where its skill
    /// told it to write — is servable to the card that drew it and to nothing else.
    delivered: Vec<PathBuf>,
    hidden: Vec<PathBuf>,
}

/// The workspace this process serves and the paths it will not read.
///
/// Both come from the config the process was started with, re-read per request: the same file the
/// settings window edits, so an operator who moves the workspace does not have to restart the
/// dashboard for it to stop reading the old one.
fn scope(st: &Shared) -> Result<Scope, String> {
    let cfg = st.reload_config()?;
    let roots = eclipse_core::tools::ReadRoots::new(
        &cfg.workspace_root(&eclipse_core::config::process_env),
        cfg.read_roots(&eclipse_core::config::process_env),
    );
    let root = roots.write_root().to_path_buf();
    let mut hidden = eclipse_core::config::default_hidden_paths();
    for path in &cfg.tools.shell_isolate_hide {
        if !hidden.contains(path) {
            hidden.push(path.clone());
        }
    }
    Ok(Scope {
        root,
        roots: roots.as_slice().to_vec(),
        // `#2602`: the paths the store recorded when a reply handed them over. Read per request
        // like the config, so a clip delivered a minute ago opens without a dashboard restart.
        delivered: eclipse_core::deliver::delivered(st.store.dir())
            .into_iter()
            .map(PathBuf::from)
            .collect(),
        hidden,
    })
}

/// The file or directory a read names, or the sentence that refuses it.
fn resolve(scope: &Scope, asked: &str) -> Result<PathBuf, String> {
    let asked = asked.trim();
    let asked = if asked.is_empty() { "." } else { asked };
    // The tools' own rule: a path resolves against the root, and the nearest existing ancestor must
    // stay inside it — which is what refuses `../`, an absolute path outside, and a symlink that
    // points out of the tree. `#2602`: a path a stored reply handed over on a `MEDIA:` line is the
    // one exception — the marker is the permission for that file, not a fifth root, so nothing
    // else under its directory becomes readable.
    let path = match eclipse_core::tools::confine_read(&scope.roots, asked) {
        Ok(path) => path,
        Err(refusal) => match delivered_file(scope, asked) {
            Some(path) => path,
            None => return Err(refusal.to_string()),
        },
    };
    if is_secret_file(&path) {
        return Err(format!(
            "`{asked}` is a secret file (`.env` and its variants); the page does not read it"
        ));
    }
    // Every decision below is made on the path the reader will actually open. A workspace link
    // is a second name for a file the page refuses by name — `notes.txt` -> `.env` passed the check
    // above — and a path that cannot be resolved is refused rather than falling back to the name it
    // was asked for (`#943`).
    let real =
        std::fs::canonicalize(&path).map_err(|e| format!("`{asked}` cannot be resolved: {e}"))?;
    if is_secret_file(&real) {
        return Err(format!(
            "`{asked}` is a link to a secret file (`.env` and its variants); the page does not read it"
        ));
    }
    refuse_hidden(scope, &real, asked)?;
    Ok(real)
}

/// The file a stored reply handed over, when `asked` names one (`#2602`).
///
/// Only an absolute path that resolves to a file the store recorded is accepted; everything else
/// keeps the refusal `confine_read` gave it. The comparison is on the canonical path, so a link
/// planted over a delivered file is not a second door to it — it resolves to the same file, and
/// the secret-file and hidden-root refusals in [`resolve`] still run before the file is opened.
fn delivered_file(scope: &Scope, asked: &str) -> Option<PathBuf> {
    let asked = Path::new(asked);
    if !asked.is_absolute() {
        return None;
    }
    let real = std::fs::canonicalize(asked).ok()?;
    let kept = scope.delivered.iter().any(|path| {
        path == &real || std::fs::canonicalize(path).is_ok_and(|canonical| canonical == real)
    });
    kept.then_some(real)
}

/// `#2823`: whether a canonical path is one the reader would actually open — inside a read root, or
/// a `MEDIA:`-delivered file. The listing asks before it classifies a symlink, so an entry `resolve`
/// refuses is never advertised as a usable `"dir"`/`"file"` and its target is never probed.
fn within_a_root(scope: &Scope, real: &Path) -> bool {
    scope.roots.iter().any(|root| real.starts_with(root))
        || scope.delivered.iter().any(|path| {
            path == real || std::fs::canonicalize(path).is_ok_and(|canonical| canonical == real)
        })
}

/// The file or directory a *write* names, or the sentence that refuses it (`#1434`).
///
/// The same rule as [`resolve`] with one difference: the root. A read searches `scope.roots`, which
/// `#1348` filled with the places a run is *handed* files — the attachments store, where an attached
/// picture's original lives, and the Telegram lane's inbox, where a document's path is the only
/// handle a bot-chat turn gets. A write searches `scope.root` alone, because the store is where the
/// person's own originals live and the inbox is where a bot reads documents: a remove that honoured
/// them moved an attachment the turn was holding into `<state>/trash`, and an upload named at the
/// store dropped a file where the turn is told those originals are.
fn resolve_write(scope: &Scope, asked: &str) -> Result<PathBuf, String> {
    let named = confine_write(scope, asked)?;
    let real =
        std::fs::canonicalize(&named).map_err(|e| format!("`{asked}` cannot be resolved: {e}"))?;
    // The reader's own two refusals, applied to the route that destroys: a secret file and a hidden
    // root are not written through the page either.
    if is_secret_file(&real) {
        return Err(format!(
            "`{asked}` is a secret file (`.env` and its variants); the page does not touch it"
        ));
    }
    refuse_hidden(scope, &real, asked)?;
    Ok(real)
}

/// `#2645`: the repository's own metadata is not one person's file — `.git/config` and
/// `.git/hooks/*` are the metadata too, not only the directory. `remove_path` refused any path
/// with a `.git` component (`#1964`); `put_file` had no such check, so a dashboard upload could
/// overwrite `.git/config` or drop a hook. One predicate, both routes, each with its own sentence.
fn inside_git_metadata(root: &Path, target: &Path) -> bool {
    let inside = target.strip_prefix(root).unwrap_or(target);
    inside.components().any(|c| c.as_os_str() == ".git")
}

/// Resolve against the one root a write may use, and refuse anything that leaves it.
///
/// `Scope::root`'s doc says "the one root a write would use"; this is where that sentence is kept.
///
/// `resolve` searches `scope.roots`, which `#1348` filled with the places a run is *handed* files —
/// the attachments store, where an attached picture's original lives, and the Telegram lane's
/// inbox, where a document's path is the only handle a bot-chat turn gets. A remove that honoured
/// them moved an attachment the turn was holding into `<state>/trash`, and an upload named at the
/// store dropped a file where the turn is told the person's originals are. `Scope::root` says "the
/// one root a write would use", and this is where that sentence is kept.
///
/// **The name, not the target** (`#1527`). This answers with the path as it was asked for, after
/// `confine` has proved its nearest existing ancestor is inside the root; it does not
/// `canonicalize` the last component, because a symbolic link is a name of its own. A remove that
/// resolved first moved the file a link pointed at and left the link dangling in the workspace —
/// and could not remove a dangling link at all. A caller that needs the file behind the name
/// resolves it itself and makes its refusals there ([`resolve_write`] is that caller).
fn confine_write(scope: &Scope, asked: &str) -> Result<PathBuf, String> {
    let asked = asked.trim();
    let asked = if asked.is_empty() { "." } else { asked };
    let outside = || {
        format!(
            "`{asked}` is outside the workspace `{}`, the one directory this pane writes into",
            scope.root.display()
        )
    };
    match eclipse_core::tools::confine(&scope.root, asked) {
        Ok(named) => Ok(named),
        Err(why) => {
            // `#1527`: `confine` proves the nearest *existing* ancestor canonicalises inside the
            // root — and for a link whose target is gone, that ancestor is the link itself, so it
            // answers "cannot resolve" and a broken row could never be cleaned up. A link is a name
            // in the workspace whatever it points at, so the directory it sits in is the honest
            // question here; the callers that need the target (the reader, and the upload) resolve
            // it themselves and refuse there.
            let (dir, name) = match asked.rsplit_once('/') {
                Some((dir, name)) if !dir.is_empty() => (dir, name),
                // `#2035`: an absolute path of one component (`/link`) names an entry at the root
                // of the filesystem, not in the workspace. Reading it as `<root>/link` because a
                // link of that name sits here moved an entry a request from outside named, so an
                // empty directory part is a refusal like any other path above the root.
                Some(_) => return Err(outside()),
                // A row at the top of the workspace is a name, not a path: its directory is the
                // root, which is the one thing `confine` never has to resolve.
                None => (".", asked),
            };
            let Ok(parent) = eclipse_core::tools::confine(&scope.root, dir) else {
                return Err(outside());
            };
            let named = parent.join(name);
            match std::fs::symlink_metadata(&named) {
                Ok(meta) if meta.file_type().is_symlink() => Ok(named),
                // Not a link: `confine`'s refusal was about the path, and it stands.
                _ => Err(if why.to_string().contains("outside the workspace") {
                    outside()
                } else {
                    format!("`{asked}` cannot be resolved")
                }),
            }
        }
    }
}

/// Refuse a path under one of the roots the shell's own sandbox hides.
///
/// The comparison is made after resolution, so a symlink inside the workspace that points at
/// `~/.ssh` is refused like the path itself would be (`#982`).
fn refuse_hidden(scope: &Scope, real: &Path, asked: &str) -> Result<(), String> {
    for hidden in &scope.hidden {
        let hidden = std::fs::canonicalize(hidden).unwrap_or_else(|_| hidden.clone());
        if real == hidden || real.starts_with(&hidden) {
            return Err(format!(
                "`{asked}` is under `{}`, which this page does not read",
                hidden.display()
            ));
        }
    }
    Ok(())
}

fn is_secret_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    name == ".env" || name == ".envrc" || name.starts_with(".env.")
}

/// Run one workspace read off the async workers.
///
/// A listing or a 60 MB read on the runtime's own thread would stall every streaming turn that
/// shares it, which is the reason `app::blocking` exists for the store and this is the same shape.
macro_rules! off_thread {
    ($work:expr, $fail:expr) => {
        match tokio::task::spawn_blocking($work).await {
            Ok(Ok(value)) => Json(value).into_response(),
            Ok(Err(sentence)) => error(StatusCode::BAD_REQUEST, sentence),
            Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, $fail),
        }
    };
}

/// One refusal shape for the three routes: `{"error": "…"}`, which is what every other route
/// answers with and what the page already knows how to show.
fn error(status: StatusCode, sentence: impl Into<String>) -> Response {
    (
        status,
        Json(serde_json::json!({ "error": sentence.into() })),
    )
        .into_response()
}

fn no_workspace() -> Response {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "this dashboard has no config, so it does not know a workspace to read",
    )
}

pub async fn list(State(st): State<Shared>, Query(ask): Query<Ask>) -> Response {
    let Ok(scope) = scope(&st) else {
        return no_workspace();
    };
    // `#1350`: whether the pane may write, from the same config the routes read, so the page draws
    // a control only where the server would honour it.
    let writable = st
        .reload_config()
        .map(|cfg| cfg.web.files_write)
        .unwrap_or(false);
    let asked = ask.path.unwrap_or_else(|| ".".into());
    off_thread!(
        move || list_dir(&scope, &asked, writable),
        "the listing did not finish"
    )
}

/// The entries a listing may draw, in the order the directory gave them.
///
/// A listing is a probe: an entry the reader would refuse must not appear usable, so secrets and
/// hidden roots are dropped here rather than in the caller — otherwise the tree advertises a link
/// the download route answers with a sentence (`#943`, `#982`).
///
/// One function for the listing *and* for the remove confirmation (`#1433`). The two counts used to
/// be made differently — the page counted the rows it drew, `remove` counted `read_dir()` — so a
/// directory holding a `.env`, or more than `LIST_CAP` entries, could never be removed through the
/// pane: the page could only ever send a number the server was guaranteed to disagree with.
fn drawable(dir: &Path, hidden: &[PathBuf], asked: &str) -> Result<Vec<std::fs::DirEntry>, String> {
    let read = std::fs::read_dir(dir).map_err(|e| format!("`{asked}` cannot be listed: {e}"))?;
    let mut kept = Vec::new();
    for entry in read.flatten() {
        let path = entry.path();
        let real = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        if is_secret_file(&path) || is_secret_file(&real) {
            continue;
        }
        if hidden
            .iter()
            .any(|h| path.starts_with(h) || path == *h || real.starts_with(h))
        {
            continue;
        }
        kept.push(entry);
    }
    Ok(kept)
}

/// The hidden roots in the form every comparison is made in: canonical where it resolves, as it was
/// named otherwise. A hidden root may itself be a link (`shell_isolate_hide` can name one), and
/// `resolve` refuses what lies behind it because it compares the canonical form; the listing and the
/// remove count have to compare the same form, or they disagree about what the page can see.
fn hidden_roots(scope: &Scope) -> Vec<PathBuf> {
    scope
        .hidden
        .iter()
        .map(|h| std::fs::canonicalize(h).unwrap_or_else(|_| h.clone()))
        .collect()
}

fn list_dir(scope: &Scope, asked: &str, writable: bool) -> Result<serde_json::Value, String> {
    let dir = resolve(scope, asked)?;
    let meta = std::fs::metadata(&dir).map_err(|e| format!("`{asked}` cannot be read: {e}"))?;
    if !meta.is_dir() {
        return Err(format!("`{asked}` is not a directory"));
    }
    let kept = drawable(&dir, &hidden_roots(scope), asked)?;
    // Everything past the cap is counted, not drawn: a directory over `LIST_CAP` says how much it
    // left out rather than answering a page that has to render ten thousand rows.
    let more = kept.len().saturating_sub(LIST_CAP);
    let mut entries = Vec::new();
    for entry in kept.into_iter().take(LIST_CAP) {
        let name = entry.file_name().to_string_lossy().to_string();
        let path = entry.path();
        let kind = match entry.file_type() {
            Ok(t) if t.is_dir() => "dir",
            // `#1006`: the page draws a directory it can open and a file it can read, and has no
            // third row — a symlinked directory rendered as a file and refused to expand. Report
            // what the link resolves to; a broken link keeps its own name.
            Ok(t) if t.is_symlink() => {
                // `#2823`: `std::fs::metadata` followed the link with no confinement check, so a
                // link pointing out of `scope.roots` — and out of `hidden` — was probed and
                // advertised as an ordinary `"dir"` or `"file"`, even though `resolve` refuses to
                // open it via `confine_read`. That is exactly what `drawable`'s doc forbids: "an
                // entry the reader would refuse must not appear usable". A link whose target is
                // not inside a root (or a delivered file) stays a plain `"link"`, unprobed.
                match std::fs::canonicalize(&path) {
                    Ok(real) if within_a_root(scope, &real) => match std::fs::metadata(&real) {
                        Ok(meta) if meta.is_dir() => "dir",
                        Ok(_) => "file",
                        Err(_) => "link",
                    },
                    _ => "link",
                }
            }
            _ => "file",
        };
        // `#1350`: the row's date. `DirEntry::metadata` is the link's own (it does not follow), which
        // is what a listing wants: a row that is about to be refused must not report the target's
        // time. Seconds, not a formatted string — the page turns it into "08:12" or "yesterday" and
        // only it knows the reader's clock.
        let meta = entry.metadata().ok();
        let mtime = meta
            .as_ref()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs());
        entries.push(serde_json::json!({
            "name": name,
            "kind": kind,
            "size": meta.as_ref().map(|m| m.len()).unwrap_or(0),
            "mtime": mtime,
        }));
    }
    entries.sort_by(|a, b| {
        let kind = |v: &serde_json::Value| v["kind"].as_str().unwrap_or("").to_string();
        let name = |v: &serde_json::Value| v["name"].as_str().unwrap_or("").to_string();
        kind(a).cmp(&kind(b)).then_with(|| name(a).cmp(&name(b)))
    });
    Ok(serde_json::json!({
        "path": asked,
        // `#1350`: the pane's header names the directory it is reading. A pane that says only
        // "workspace" cannot answer the first question a person asks it when two installs disagree.
        "root": scope.root.display().to_string(),
        // `#1350`: with the key off the page draws no upload and no remove control at all, rather
        // than drawing one that answers with a refusal.
        "write": writable,
        "entries": entries,
        "more": more,
        "truncated": more > 0,
    }))
}

pub async fn read_text(State(st): State<Shared>, Query(ask): Query<Ask>) -> Response {
    let Ok(scope) = scope(&st) else {
        return no_workspace();
    };
    let asked = ask.path.unwrap_or_default();
    off_thread!(
        move || text_of(&scope, &asked),
        "the preview did not finish"
    )
}

fn text_of(scope: &Scope, asked: &str) -> Result<serde_json::Value, String> {
    let path = resolve(scope, asked)?;
    // `symlink_metadata` and an `is_file` gate: a FIFO inside the workspace blocked a
    // `spawn_blocking` worker on `open` forever, and a device node has no bytes to preview (`#943`).
    let meta =
        std::fs::symlink_metadata(&path).map_err(|e| format!("`{asked}` cannot be read: {e}"))?;
    if meta.is_dir() {
        return Err(format!("`{asked}` is a directory; list it instead"));
    }
    if !meta.is_file() {
        return Err(format!(
            "`{asked}` is not a regular file (a fifo, socket or device), so there are no bytes to preview"
        ));
    }
    if meta.len() > TEXT_CAP as u64 {
        return Err(format!(
            "`{asked}` is {} bytes; the preview reads at most {TEXT_CAP}",
            meta.len()
        ));
    }
    let bytes = read_capped(&path, TEXT_CAP as u64)
        .map_err(|e| format!("`{asked}` cannot be read: {e}"))?;
    if bytes.len() > TEXT_CAP {
        return Err(format!(
            "`{asked}` grew past the {TEXT_CAP}-byte preview limit while it was being read"
        ));
    }
    // A NUL in the first block is the cheapest honest test there is: text files do not carry one,
    // and everything that does would be drawn as mojibake or, worse, as a page that looks like it
    // said something.
    if bytes.contains(&0) {
        return Ok(serde_json::json!({
            "path": asked,
            "binary": true,
            "bytes": bytes.len(),
        }));
    }
    Ok(serde_json::json!({
        "path": asked,
        "binary": false,
        "bytes": bytes.len(),
        "text": String::from_utf8_lossy(&bytes),
    }))
}

pub async fn download(State(st): State<Shared>, Query(ask): Query<Ask>) -> Response {
    let Ok(scope) = scope(&st) else {
        return no_workspace();
    };
    let asked = ask.path.unwrap_or_default();
    let read = tokio::task::spawn_blocking(move || file_of(&scope, &asked)).await;
    let (name, bytes) = match read {
        Ok(Ok(pair)) => pair,
        Ok(Err(sentence)) => return error(StatusCode::BAD_REQUEST, sentence),
        Err(_) => {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "the download did not finish",
            )
        }
    };
    let mut headers = HeaderMap::new();
    // Only a known text type is labelled as one; everything else is bytes the browser must not try
    // to interpret, which is what `nosniff` enforces.
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(content_type(&name)),
    );
    headers.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&disposition(&name))
            .unwrap_or_else(|_| HeaderValue::from_static("attachment")),
    );
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    (headers, bytes).into_response()
}

/// What a media source is served as. Never `text/html`: the page and the bytes it draws share one
/// origin, so a stored `.html` served as HTML is a script wearing the dashboard's cookie. Anything
/// this list does not name falls back to the download route's answer, which is text or opaque.
fn media_type(name: &str) -> &'static str {
    let ext = name
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "wav" => "audio/wav",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "flac" => "audio/flac",
        "ogg" | "opus" => "audio/ogg",
        "weba" => "audio/webm",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "mov" => "video/quicktime",
        "avi" => "video/x-msvideo",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        _ => content_type(name),
    }
}

/// What the bytes are, when they say so. The name is a claim the sender typed, not a fact: the
/// local speech endpoint this repository's own `[audio] speak` route talks to answers PCM in a WAV
/// container whatever `response_format` asked for, so a tool writes `speech-ab12.mp3` that is RIFF
/// inside — and a browser told `audio/mpeg` refuses it outright rather than guessing (`nosniff`, and
/// rightly). Sniffing the header is what makes a player work on the file the tool actually wrote.
fn sniff_media(bytes: &[u8]) -> Option<&'static str> {
    // `#1087`: one table, in `eclipse-core`. This file's copy knew WebM while the core's did not,
    // and both called an ADTS AAC stream `audio/mpeg` — the drift one table prevents. A JPEG is
    // still an image here and not audio: that arm is the reason `#1040` exists at all.
    eclipse_core::audio::sniff_media(bytes).map(|media| media.mime)
}

/// One chunk per response. A media element that asks for no range would otherwise pull a whole
/// gigabyte into memory to draw six seconds of it, and the same bound is what makes `bytes=0-`
/// (which is what Chrome sends first) answerable at all.
const STREAM_CHUNK: u64 = 8 * 1024 * 1024;

/// A window of one file, for a player. `Range` is honoured so a clip can be scrubbed; the rules
/// about *which* file are the download route's, because a second rule is how one surface comes to
/// allow what another refuses.
pub async fn stream(
    State(st): State<Shared>,
    Query(ask): Query<Ask>,
    headers: HeaderMap,
) -> Response {
    let Ok(scope) = scope(&st) else {
        return no_workspace();
    };
    let asked = ask.path.unwrap_or_default();
    let wanted = asked.clone();
    let opened = tokio::task::spawn_blocking(move || {
        let path = resolve(&scope, &wanted)?;
        let meta = std::fs::symlink_metadata(&path)
            .map_err(|e| format!("`{wanted}` cannot be read: {e}"))?;
        if !meta.is_file() {
            return Err(format!("`{wanted}` is not a regular file"));
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "file".to_string());
        // The type comes from the head of the *file*, never from the slice being served: a player
        // probes with two bytes (`bytes=0-1`), which is nowhere near enough to recognise a
        // container, and a decoder that is told `audio/mpeg` on one response and `audio/wav` on the
        // next reports `MEDIA_ERR_DECODE` while the clock still runs. One reading, one type, for
        // every response about this file.
        let mime = std::fs::File::open(&path)
            .and_then(|mut file| {
                let mut head = [0u8; 16];
                let read = std::io::Read::read(&mut file, &mut head)?;
                Ok(head[..read].to_vec())
            })
            .ok()
            .and_then(|head| sniff_media(&head))
            .unwrap_or_else(|| media_type(&name));
        Ok((path, meta.len(), mime))
    })
    .await;
    let (path, len, mime) = match opened {
        Ok(Ok(three)) => three,
        Ok(Err(sentence)) => return error(StatusCode::BAD_REQUEST, sentence),
        Err(_) => return error(StatusCode::INTERNAL_SERVER_ERROR, "the read did not finish"),
    };
    let asked_range = headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let (start, end) = match parse_range(asked_range.as_deref(), len) {
        Ok(window) => window,
        Err(sentence) => {
            // `416` answers with the total length (`bytes */len`) so a player learns where the file
            // ends instead of guessing at the tail (RFC 9110 §14.4).
            let mut resp = error(StatusCode::RANGE_NOT_SATISFIABLE, sentence);
            if let Ok(value) = HeaderValue::from_str(&format!("bytes */{len}")) {
                resp.headers_mut().insert(header::CONTENT_RANGE, value);
            }
            return resp;
        }
    };
    let bytes = if len == 0 {
        Vec::new()
    } else {
        let path = path.clone();
        let slice = tokio::task::spawn_blocking(move || read_slice(&path, start, end)).await;
        match slice {
            Ok(Ok(bytes)) => bytes,
            Ok(Err(e)) => {
                return error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("`{asked}` could not be read: {e}"),
                )
            }
            Err(_) => return error(StatusCode::INTERNAL_SERVER_ERROR, "the read did not finish"),
        }
    };
    let partial = asked_range.is_some() || end.saturating_add(1) < len;
    // The first chunk carries the header, and the header is the better witness. A range deeper into
    // the file falls back to the name, which is all that is left.
    let mut out = HeaderMap::new();
    out.insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    out.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    out.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static("inline"),
    );
    out.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    if partial {
        out.insert(
            header::CONTENT_RANGE,
            HeaderValue::from_str(&format!("bytes {start}-{end}/{len}"))
                .unwrap_or_else(|_| HeaderValue::from_static("bytes 0-0/0")),
        );
    }
    out.insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&bytes.len().to_string())
            .unwrap_or_else(|_| HeaderValue::from_static("0")),
    );
    let status = if partial {
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };
    (status, out, bytes).into_response()
}

/// The window a `Range` header asks for, clamped to the file and to one chunk. No header is the
/// whole file when it fits in a chunk, its first chunk when it does not.
fn parse_range(asked: Option<&str>, len: u64) -> Result<(u64, u64), String> {
    if len == 0 {
        // `#1049`: a byte range of a file with no bytes cannot be satisfied, and `416` with
        // `Content-Range: bytes */0` is the answer that says so. `206` with `bytes 0-0/0` claims a
        // byte that is not there, and a player that probes an empty file learns a length of one.
        return match asked {
            Some(_) => Err("the file is empty, so no byte range can satisfy".to_string()),
            None => Ok((0, 0)),
        };
    }
    let last = len - 1;
    let Some(text) = asked else {
        return Ok((0, last.min(STREAM_CHUNK - 1)));
    };
    let window = text
        .strip_prefix("bytes=")
        .and_then(|rest| rest.split(',').next())
        .ok_or_else(|| format!("`{text}` is not a byte range"))?;
    let (from, to) = window
        .split_once('-')
        .ok_or_else(|| format!("`{text}` is not a byte range"))?;
    let (from, to) = (from.trim(), to.trim());
    // `bytes=-N` is the *last* N bytes, not the first N: a player asks for the tail of a file with
    // exactly this form, to check where it ends, and answering with the head of the file is a lie a
    // decoder notices (`MEDIA_ERR_DECODE`) long after the clock has started moving.
    if from.is_empty() {
        let want = to
            .parse::<u64>()
            .map_err(|_| format!("`{text}` names no byte position"))?;
        if want == 0 {
            return Err(format!("`{text}` asks for nothing", text = text));
        }
        let start = len.saturating_sub(want).min(last);
        return Ok((start, last.min(start + STREAM_CHUNK - 1)));
    }
    let start = from
        .parse::<u64>()
        .map_err(|_| format!("`{text}` names no byte position"))?;
    // A range that begins at or past the end is unsatisfiable, and the answer is `416` with the
    // length, not a one-byte body from the last byte: a player that asks "does anything follow this
    // point" gets the truth and stops asking.
    if start > last {
        return Err(format!(
            "`{text}` begins past the end of {len} bytes",
            len = len
        ));
    }
    let end = match to {
        "" => (start + STREAM_CHUNK - 1).min(last),
        number => number
            .parse::<u64>()
            .map_err(|_| format!("`{text}` names no byte position"))?
            .min(last),
    };
    if end < start {
        return Err(format!("`{text}` ends before it starts"));
    }
    Ok((start, end.min(start + STREAM_CHUNK - 1)))
}

fn read_slice(path: &Path, start: u64, end: u64) -> std::io::Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    file.seek(SeekFrom::Start(start))?;
    let mut buf = vec![0u8; (end - start + 1) as usize];
    file.read_exact(&mut buf)?;
    Ok(buf)
}

fn file_of(scope: &Scope, asked: &str) -> Result<(String, Vec<u8>), String> {
    let path = resolve(scope, asked)?;
    let meta =
        std::fs::symlink_metadata(&path).map_err(|e| format!("`{asked}` cannot be read: {e}"))?;
    if meta.is_dir() {
        return Err(format!("`{asked}` is a directory; a download is one file"));
    }
    if !meta.is_file() {
        return Err(format!(
            "`{asked}` is not a regular file (a fifo, socket or device), so there is nothing to download"
        ));
    }
    if meta.len() > DOWNLOAD_CAP {
        // `#2603`: this route reads the file into memory, so the cap stays; a caller that wants a
        // bigger clip is told where it can get one instead of being left at a dead end.
        return Err(format!(
            "`{asked}` is {} bytes; the page downloads at most {DOWNLOAD_CAP} — `/api/fs/stream` plays it in chunks",
            meta.len()
        ));
    }
    let bytes =
        read_capped(&path, DOWNLOAD_CAP).map_err(|e| format!("`{asked}` cannot be read: {e}"))?;
    if bytes.len() as u64 > DOWNLOAD_CAP {
        return Err(format!(
            "`{asked}` grew past the {DOWNLOAD_CAP}-byte download limit while it was being read"
        ));
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".to_string());
    Ok((name, bytes))
}

/// Read at most `cap` bytes, plus the one byte that proves there were more.
///
/// A length from one `metadata` call and a read in another call are two different facts: a file that
/// grows between them was read unbounded into memory (`#943`).
fn read_capped(path: &Path, cap: u64) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut buf = Vec::new();
    std::fs::File::open(path)?
        .take(cap.saturating_add(1))
        .read_to_end(&mut buf)?;
    Ok(buf)
}

/// `application/octet-stream` unless the name says it is text.
fn content_type(name: &str) -> &'static str {
    let ext = name
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "txt" | "md" | "log" | "csv" | "tsv" | "json" | "toml" | "yaml" | "yml" | "html"
        | "htm" | "css" | "js" | "rs" | "py" | "sh" | "ini" | "cfg" | "conf" | "xml" | "svg" => {
            "text/plain; charset=utf-8"
        }
        _ => "application/octet-stream",
    }
}

/// The header a browser saves the file with: an ASCII name for everyone, and the real name in
/// RFC 5987's form for a browser that can read it.
///
/// A name is a supported thing to have — `résumé 2 "final".txt` is a file a person made — so the
/// header is built to carry it rather than the request being refused. A quote or a newline cannot
/// reach the ASCII half: a newline in a header is a split response, which is the one bug this
/// function exists to make impossible.
fn disposition(name: &str) -> String {
    let ascii: String = name
        .chars()
        .map(|c| {
            if c.is_ascii() && !c.is_ascii_control() && c != '"' && c != '\\' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!(
        "attachment; filename=\"{ascii}\"; filename*=UTF-8''{}",
        rfc5987(name)
    )
}

fn rfc5987(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for byte in name.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// The most one upload may carry, decoded — the composer's own `file` allowance, restated where a
/// second door writes into the same tree (`#1350`).
const UPLOAD_CAP: usize = 16 * 1024 * 1024;

#[derive(Debug, Deserialize)]
pub struct PutBody {
    /// The file's name, as the browser reported it.
    pub name: String,
    /// The bytes, as a base64 `data:` URL — the same shape the composer sends, so there is one
    /// decoder and one cap.
    pub value: String,
    /// Whether a file already at that name may be replaced. Absent is `false`: an upload that
    /// silently overwrote a file is the one mistake this route cannot undo.
    #[serde(default)]
    pub overwrite: bool,
}

/// `#1350`: put a file into a directory of the workspace.
///
/// Behind `[web] files_write` (off by default) and the CSRF guard every POST route already passes.
/// The name is the browser's, so it is checked here as well as in the store: one line, no
/// separators, nothing that would escape the directory or hide the file from the listing.
pub async fn put(
    State(st): State<Shared>,
    Query(ask): Query<Ask>,
    Json(body): Json<PutBody>,
) -> Response {
    let Ok(cfg) = st.reload_config() else {
        return error(StatusCode::BAD_REQUEST, "the config could not be read");
    };
    if !cfg.web.files_write {
        return error(
            StatusCode::BAD_REQUEST,
            "the file pane cannot write: set `[web] files_write = true` and restart the dashboard",
        );
    }
    let Ok(scope) = scope(&st) else {
        return no_workspace();
    };
    let asked = ask.path.unwrap_or_else(|| ".".into());
    off_thread!(
        move || put_file(&scope, &asked, &body),
        "the upload did not finish"
    )
}

fn put_file(scope: &Scope, dir: &str, body: &PutBody) -> Result<serde_json::Value, String> {
    let name = body.name.trim();
    if name.is_empty() || name.chars().count() > 120 {
        return Err("a file needs a name of at most 120 characters".to_string());
    }
    if name.contains(['/', '\\']) || name.chars().any(char::is_control) || name.starts_with('.') {
        return Err(format!(
            "{name:?} is not a file name: no separators, no control characters, and a leading dot \
             is how this build spells a hidden file"
        ));
    }
    // `#1434`: the directory is resolved against the write root, not against every read root — the
    // attachments store and the lane inbox are places a run *reads*, and an upload named at one of
    // them put a file where the turn is told the person's own originals live.
    let target_dir = resolve_write(scope, dir)?;
    if !std::fs::metadata(&target_dir)
        .map(|m| m.is_dir())
        .unwrap_or(false)
    {
        return Err(format!("`{dir}` is not a directory"));
    }
    let (_, bytes) = eclipse_core::attachments::decode_data_url(&body.value, UPLOAD_CAP)
        .map_err(|e| format!("{name}: {e}"))?;
    // `#1432`: the *final* path is confined, not only the directory the name is joined onto.
    // `confine` walks the nearest existing ancestor with `symlink_metadata`, so a link already
    // sitting at this name — `notes.md -> ~/.bashrc`, dangling or not — is refused instead of being
    // written through, which is what `fs::write` did: the bytes landed outside the workspace, on a
    // file the shell's own sandbox refuses to touch, and `restrict_private` then chmodded it 0600.
    let target =
        eclipse_core::tools::confine(&scope.root, &target_dir.join(name).to_string_lossy())
            .map_err(|e| e.to_string())?;
    // `#1528`: `confine` proves the nearest *existing* ancestor is inside the root and answers the
    // joined path, so a link that stays inside the workspace passes it — `notes.md -> .env` — and
    // `OpenOptions` then followed the link: `.env` was truncated and `restrict_private` chmodded it
    // 0600. `#1432` closed the link that leaves the workspace; this closes the one that stays.
    // Nothing this route writes is worth a second name, so a link at the target is refused rather
    // than resolved, and the reader's two refusals are applied to whatever it does resolve to in
    // case a later change lets one through.
    // `#2645`: `.git/config` and `.git/hooks/*` are metadata too — an upload could overwrite the
    // repository's own config or drop a hook into it.
    if inside_git_metadata(&scope.root, &target) {
        return Err(format!(
            "{name} is inside `.git`, the repository's own metadata: this pane will not write there"
        ));
    }
    if std::fs::symlink_metadata(&target)
        .map(|meta| meta.file_type().is_symlink())
        .unwrap_or(false)
    {
        return Err(format!(
            "{name} is a symbolic link: this pane writes files, not through them"
        ));
    }
    if let Ok(real) = std::fs::canonicalize(&target) {
        if is_secret_file(&real) {
            return Err(format!(
                "{name} resolves to a secret file (`.env` and its variants); the page does not \
                 touch it"
            ));
        }
        refuse_hidden(scope, &real, name)?;
    }
    // Created exclusively unless the caller asked to replace. `exists()` followed by a write is a
    // race, and `Path::exists` follows a link — so a *dangling* one answered "nothing here" and the
    // write then created the file it pointed at.
    let mut open = std::fs::OpenOptions::new();
    open.write(true);
    if body.overwrite {
        open.create(true).truncate(true);
    } else {
        open.create_new(true);
    }
    let mut file = open.open(&target).map_err(|e| match e.kind() {
        std::io::ErrorKind::AlreadyExists => {
            format!("{name} already exists here: ask to replace it, or pick another name")
        }
        _ => format!("{name} could not be written: {e}"),
    })?;
    file.write_all(&bytes)
        .map_err(|e| format!("{name} could not be written: {e}"))?;
    drop(file);
    restrict_private(&target);
    Ok(serde_json::json!({
        "path": target.display().to_string(),
        "bytes": bytes.len(),
    }))
}

/// `#1350`: move a file or an empty-or-confirmed directory out of the workspace.
///
/// It never unlinks. The target lands in `<state>/trash/<unix seconds>/<name>` — the same tree, so a
/// restore is a move back, and a misclick costs a search rather than the file. A directory only goes
/// if the page passes the entry count it drew, which is a confirmation rather than a silent `rm -r`.
#[derive(Debug, Default, Deserialize)]
pub struct RemoveBody {
    /// What the row showed: the number of entries in the directory. A file needs none.
    #[serde(default)]
    pub entries: Option<usize>,
    /// Set once the person has been told about the entries the pane cannot draw (`#1526`): a
    /// `.env` and its variants, and anything under a root the shell hides, are never rows, so a
    /// directory holding only those reads as *empty* and would otherwise move with no confirmation
    /// at all. Default false, so an older page — or any client that does not know the field —
    /// cannot take them unasked.
    #[serde(default)]
    pub unseen: bool,
}

pub async fn remove(
    State(st): State<Shared>,
    Query(ask): Query<Ask>,
    Json(body): Json<RemoveBody>,
) -> Response {
    let Ok(cfg) = st.reload_config() else {
        return error(StatusCode::BAD_REQUEST, "the config could not be read");
    };
    if !cfg.web.files_write {
        return error(
            StatusCode::BAD_REQUEST,
            "the file pane cannot remove: set `[web] files_write = true` and restart the dashboard",
        );
    }
    let Ok(scope) = scope(&st) else {
        return no_workspace();
    };
    let Some(path) = ask.path else {
        return error(StatusCode::BAD_REQUEST, "which file? `path` is empty");
    };
    let env = eclipse_core::config::process_env;
    let trash = match cfg.state_dir(&env) {
        Ok(state) => state.join("trash"),
        Err(e) => return error(StatusCode::BAD_REQUEST, e.to_string()),
    };
    off_thread!(
        move || remove_path(&scope, &path, &body, &trash),
        "the remove did not finish"
    )
}

/// One trash slot at a time (`#1784`).
///
/// A destination is chosen by looking for a free `<n>-<name>` and then moved into it. Both halves
/// have to be one critical section: `rename` replaces an existing destination atomically, so two
/// requests that both found the same slot free ended with the second entry taking the first out of
/// the trash.
static TRASH_SLOT: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn remove_path(
    scope: &Scope,
    asked: &str,
    body: &RemoveBody,
    trash: &Path,
) -> Result<serde_json::Value, String> {
    // `#1434`: both writes resolve against the one root a write may use. `resolve` searches every
    // read root, so a `path=` naming an attachment the turn is holding moved it into
    // `<state>/trash` — and the later `view_image`/`read_file` on that path failed against a file
    // the page had just told the person was there.
    //
    // `#1527`: and it is the *row* that moves, not the file behind it. `resolve_write` used to
    // `canonicalize`, so removing a link renamed its target into the trash and left the link
    // dangling in the workspace — and a *dangling* link could not be removed at all, because
    // `canonicalize` answered `NotFound` for it. The refusals below still read the resolved form:
    // a link is a second name for whatever it points at.
    let target = confine_write(scope, asked)?;
    if target == scope.root {
        return Err("that is the workspace itself, not something in it".to_string());
    }
    // The repository's own metadata is not one person's file: moving `.git` costs every branch in
    // the tree, and nothing this pane offers is worth that (`#1350`). `#1964`: every component, not
    // the last one — `.git/HEAD` and `.git/config` are the metadata too, and moving one corrupts
    // the repository just as thoroughly as moving the directory.
    // `#2645`: one predicate, both routes — this is `remove_path`'s own sentence for it.
    if inside_git_metadata(&scope.root, &target) {
        return Err(
            "`.git` is the repository's own metadata, and the pane will not move it".to_string(),
        );
    }
    // The reader's own rules, applied to the one route that can destroy: a secret file and a hidden
    // root are not removable through the page either.
    if is_secret_file(&target) {
        return Err(format!(
            "`{asked}` is a secret file this build will not touch"
        ));
    }
    // `symlink_metadata`: the link's own type and the link's own target, which is what decides
    // whether this row is a directory (the rules below) and whether something refuses it.
    let own =
        std::fs::symlink_metadata(&target).map_err(|e| format!("`{asked}` cannot be read: {e}"))?;
    let real = std::fs::canonicalize(&target).ok();
    if real.as_deref().map(is_secret_file).unwrap_or(false) {
        return Err(format!(
            "`{asked}` is a link to a secret file this build will not touch"
        ));
    }
    // A dangling link has no target to hide behind, but its own name can still sit under a root the
    // shell hides — so the raw path is compared when there is nothing to resolve.
    match real.as_deref() {
        Some(real) => refuse_hidden(scope, real, asked)?,
        None => refuse_hidden(scope, &target, asked)?,
    }
    // A link to a directory is a link: it holds nothing itself, so the entry count does not apply
    // to it and moving it destroys nothing behind it.
    if own.is_dir() {
        // `#1433`: the count the page can send. `read_dir().count()` counted the rows the listing
        // never draws — a `.env`, a hidden root, everything past `LIST_CAP` — so `entries` could
        // never match and a project folder holding a secret was refused for ever; and
        // `unwrap_or(0)` moved a directory it could not even list with no confirmation at all.
        // The cap is part of the answer: the page cannot name more rows than it was given.
        let listed = drawable(&target, &hidden_roots(scope), asked)?;
        let count = listed.len().min(LIST_CAP);
        if count > 0 && body.entries != Some(count) {
            return Err(format!(
                "`{asked}` holds {count} entries: say how many you saw before this removes a \
                 directory that is not empty"
            ));
        }
        // `#1526`: the count above is the count the page *drew*, and an entry the listing refuses
        // to draw was never covered by it. A directory holding only `.env` therefore counted zero
        // and moved with no confirmation at all — the one route that can take a secret out of the
        // workspace, and the `.env` prohibition with it. The unseen entries have to be consented to
        // on their own, which keeps `#1433`'s rule (the count stays the count the page showed)
        // without letting the rows it hides pass unasked.
        let on_disk = std::fs::read_dir(&target)
            .map_err(|e| format!("`{asked}` cannot be listed: {e}"))?
            .flatten()
            .count();
        // `#1785`: `listed` holds every drawable entry, but the page was given `count` rows. Past
        // `LIST_CAP` the extra entries were listed here and never drawn there, so they counted as
        // seen and could be removed without the `unseen` confirmation.
        let unseen = on_disk.saturating_sub(count);
        if unseen > 0 && !body.unseen {
            return Err(format!(
                "`{asked}` also holds {unseen} entries this pane never draws (a `.env` and its \
                 variants, a path the shell hides): they are not rows, so that confirmation cannot \
                 cover them — ask again with `unseen: true` to move the directory whole"
            ));
        }
    }
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .ok_or_else(|| format!("`{asked}` has no name to move"))?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs().to_string())
        .unwrap_or_else(|_| "now".to_string());
    let into = trash.join(&stamp);
    std::fs::create_dir_all(&into)
        .map_err(|e| format!("could not make {}: {e}", into.display()))?;
    let mut dest = into.join(&name);
    // Two files of one name in one second: keep both rather than replacing the one already there.
    // `#1692`: `exists()` follows the link and answers false for a dangling symlink, so two removals
    // of same-named dangling links in one second both chose `1-<name>` — the second overwrote the
    // first in the trash, and across filesystems it failed with `AlreadyExists`. The link's own
    // metadata is the question.
    //
    // `#1784`: looking for a free slot and then moving into it is two steps, and two requests could
    // both see the same slot free — `rename` replaces the destination atomically, so the second
    // removal quietly took the first out of the trash. The choice and the move go together under
    // one lock; nothing else in this process writes to a trash directory.
    let _slot = TRASH_SLOT.lock().unwrap_or_else(|e| e.into_inner());
    let mut n = 1;
    while dest.symlink_metadata().is_ok() {
        dest = into.join(format!("{n}-{name}"));
        n += 1;
    }
    move_into_trash(&target, &dest).map_err(|e| format!("`{asked}` could not be moved: {e}"))?;
    Ok(serde_json::json!({
        "path": asked,
        "moved": dest.display().to_string(),
    }))
}

/// Move a row into the trash, across filesystems when there are two of them (`#1512`).
///
/// The trash lives under `<state>`, and the workspace is wherever the person's files are — `/mnt`, a
/// USB disk, a repo on another pool. `rename` answers `EXDEV` across those, so the pane's only
/// destructive verb was dead exactly where a workspace is most likely to be. Copy-then-remove is
/// the same outcome at a different cost, which is why it is the fallback and not the rule.
fn move_into_trash(from: &Path, to: &Path) -> std::io::Result<()> {
    match std::fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {
            copy_tree(from, to)?;
            remove_tree(from)
        }
        Err(e) => Err(e),
    }
}

/// Copy a file, a directory tree or a link, without following the links inside it.
///
/// A link is copied as a link: following it would duplicate the bytes of a file the row only names,
/// and — for a link out of the workspace — copy something this pane cannot read.
fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(from)?;
    if meta.file_type().is_symlink() {
        #[cfg(unix)]
        {
            return std::os::unix::fs::symlink(std::fs::read_link(from)?, to);
        }
        #[cfg(not(unix))]
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "a symbolic link cannot be copied on this host",
            ));
        }
    }
    if meta.is_dir() {
        std::fs::create_dir_all(to)?;
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            copy_tree(&entry.path(), &to.join(entry.file_name()))?;
        }
        // Permissions last: a directory copied `r-x` would refuse the entries still to come.
        std::fs::set_permissions(to, meta.permissions())?;
        return Ok(());
    }
    std::fs::copy(from, to)?;
    Ok(())
}

/// Remove what [`copy_tree`] copied — the link itself, never what it points at.
fn remove_tree(path: &Path) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    }
}

/// 0600 on a file this route created: the workspace is the person's, but a page that can write is a
/// page whose output should not be readable by every account on the machine.
fn restrict_private(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_reaches_the_header_with_its_bytes_intact_and_its_punctuation_neutralised() {
        let d = disposition("résumé 2 \"final\".txt");
        assert!(
            d.starts_with("attachment; filename=\"r_sum_ 2 _final_.txt\";"),
            "{d}"
        );
        assert!(
            d.contains("filename*=UTF-8''r%C3%A9sum%C3%A9%202%20%22final%22.txt"),
            "{d}"
        );

        // A newline would split the response; it never reaches the header.
        let d = disposition("a\nb.txt");
        assert!(!d.contains('\n') && !d.contains('\r'), "{d:?}");
        assert!(d.contains("filename=\"a_b.txt\""), "{d}");
    }

    #[test]
    fn only_a_text_extension_is_labelled_as_text() {
        assert!(content_type("notes.md").starts_with("text/plain"));
        assert_eq!(content_type("archive.tar.gz"), "application/octet-stream");
        assert_eq!(content_type("photo.png"), "application/octet-stream");
        assert_eq!(content_type("no-extension"), "application/octet-stream");
        // A dotfile is not an extension: `.env` is a name, and it is refused before this is asked.
        assert_eq!(content_type(".env"), "application/octet-stream");
    }

    fn scope_for(dir: &Path) -> Scope {
        // Canonical, as `ReadRoots::new` leaves it: `confine` is documented to want a canonical root,
        // and a test that handed it a temp path with a link in it would be testing the link.
        let real = std::fs::canonicalize(dir).unwrap();
        Scope {
            root: real.clone(),
            roots: vec![real],
            delivered: Vec::new(),
            hidden: Vec::new(),
        }
    }

    /// `#2602`: a file a stored reply handed over is servable wherever its lane wrote it, and
    /// nothing else in that directory is — the marker is the permission for one file, not a fifth
    /// read root. The secret-file refusal and the workspace-only write root are unchanged.
    #[test]
    fn a_file_a_reply_handed_over_is_servable_wherever_its_lane_wrote_it() {
        let ws = tempfile::tempdir().unwrap();
        let render = tempfile::tempdir().unwrap();
        let clip = render.path().join("clip.mp4");
        std::fs::write(&clip, b"ftypisom").unwrap();
        let next_to_it = render.path().join("not-delivered.mp4");
        std::fs::write(&next_to_it, b"ftypisom").unwrap();
        std::fs::write(render.path().join(".env"), "TOKEN=secret\n").unwrap();
        let scope = Scope {
            root: std::fs::canonicalize(ws.path()).unwrap(),
            roots: vec![std::fs::canonicalize(ws.path()).unwrap()],
            delivered: vec![clip.clone(), render.path().join(".env")],
            hidden: Vec::new(),
        };

        assert_eq!(
            resolve(&scope, &clip.display().to_string()).unwrap(),
            std::fs::canonicalize(&clip).unwrap(),
            "the delivered file is what the card asked for"
        );
        let why = resolve(&scope, &next_to_it.display().to_string())
            .expect_err("a sibling nobody delivered is still outside every root");
        assert!(why.contains("outside every directory"), "{why}");
        let why = resolve(&scope, &render.path().join(".env").display().to_string())
            .expect_err("a secret stays a secret, delivered or not");
        assert!(why.contains("secret file"), "{why}");
        let why = confine_write(&scope, &clip.display().to_string())
            .expect_err("a delivered path is readable, never writable through the pane");
        assert!(why.contains("outside"), "{why}");
    }

    /// `#2603`: the download route reads the whole file into memory, so a file over the cap is
    /// refused with its size and the streaming route named — the cap is not a dead end.
    #[test]
    fn a_download_past_the_cap_names_the_streaming_route() {
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("big.mp4");
        let file = std::fs::File::create(&big).unwrap();
        file.set_len(DOWNLOAD_CAP + 1).unwrap();
        let scope = scope_for(dir.path());

        let why = file_of(&scope, "big.mp4").expect_err("the download route refuses past its cap");
        assert!(
            why.contains(&(DOWNLOAD_CAP + 1).to_string()),
            "the sentence carries the size: {why}"
        );
        assert!(
            why.contains("/api/fs/stream"),
            "the refusal names the route that can serve it: {why}"
        );
    }

    /// `#1350`: a row's date, and the root the header names. The page draws "08:12" or "yesterday"
    /// from a number of seconds, so the listing has to carry one — and the exact bytes stay beside
    /// it, because a humanised size is a summary and the tooltip is where the figure is proved.
    #[test]
    fn a_listing_carries_each_rows_mtime_and_the_root_it_read() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("note.txt"), "hello\n").unwrap();
        let scope = scope_for(dir.path());
        let before = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        let listing = list_dir(&scope, ".", false).expect("a listing");
        let entry = listing["entries"]
            .as_array()
            .expect("entries")
            .iter()
            .find(|e| e["name"] == "note.txt")
            .expect("the file is listed");

        let mtime = entry["mtime"].as_u64().expect("a mtime in seconds");
        assert!(
            mtime >= before - 5 && mtime <= before + 5,
            "the row's date is the file's, not the build's: {mtime} against {before}"
        );
        assert_eq!(entry["size"], 6, "and the exact size is still there");
        assert_eq!(
            listing["root"].as_str(),
            Some(dir.path().display().to_string().as_str()),
            "the header can name the directory it is reading"
        );
    }

    /// `#1348`: a request may name a file under the attachments store — the pane could not open the
    /// picture whose path the turn had just handed the model — and a `.env` living there is still a
    /// secret. The store is a read root, not a second workspace.
    #[test]
    fn a_request_may_name_a_file_under_the_attachments_store() {
        let ws = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let kept = store.path().join("37ce0a3b-image.png");
        std::fs::write(&kept, b"\x89PNG\r\n\x1a\n").unwrap();
        std::fs::write(store.path().join(".env"), "TOKEN=secret\n").unwrap();
        let scope = Scope {
            root: ws.path().to_path_buf(),
            roots: vec![ws.path().to_path_buf(), store.path().to_path_buf()],
            delivered: Vec::new(),
            hidden: Vec::new(),
        };

        assert!(
            resolve(&scope, &kept.display().to_string()).is_ok(),
            "the original is readable through the same rule the file tools use"
        );
        let why = resolve(&scope, &store.path().join(".env").display().to_string())
            .expect_err("a secret in the store is still a secret");
        assert!(why.contains("secret file"), "{why}");
        assert!(
            resolve(&scope, "/etc/passwd").is_err(),
            "a third root is still not a root"
        );
    }

    /// `#1350`: an upload lands where it was asked to, refuses a name that could leave the
    /// directory, and will not replace a file without being told twice.
    #[test]
    fn an_upload_lands_in_the_directory_and_does_not_replace_a_file_unasked() {
        let dir = tempfile::tempdir().unwrap();
        let scope = scope_for(dir.path());
        std::fs::create_dir_all(dir.path().join("sub")).unwrap();
        let put = |name: &str, text: &str, overwrite: bool| {
            put_file(
                &scope,
                "sub",
                &PutBody {
                    name: name.into(),
                    value: format!("data:text/markdown;base64,{}", base64(text)),
                    overwrite,
                },
            )
        };

        let said = put("notes.md", "# hi\n", false).expect("a file goes in");
        assert!(
            said["path"].as_str().unwrap().ends_with("notes.md"),
            "{said}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("sub/notes.md")).unwrap(),
            "# hi\n"
        );

        // Twice is a refusal, not a silent replace: an upload that overwrote a file is the one
        // mistake this route cannot undo.
        let why = put("notes.md", "clobbered", false).expect_err("no overwrite");
        assert!(why.contains("already exists"), "{why}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("sub/notes.md")).unwrap(),
            "# hi\n"
        );
        put("notes.md", "replaced", true).expect("asked to replace");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("sub/notes.md")).unwrap(),
            "replaced"
        );

        // A name is a name: no separators, no hidden files, nothing that could leave the directory.
        for bad in ["../../etc/passwd", ".env", "a/b", ""] {
            let why = put(bad, "x", false).expect_err(bad);
            assert!(
                why.contains("not a file name") || why.contains("at most"),
                "{bad}: {why}"
            );
        }
    }

    /// `#1350`: a remove moves the file into the trash — it never unlinks — and the workspace root,
    /// `.git` and anything outside the root are refused.
    #[test]
    fn a_remove_moves_the_file_to_the_trash_and_refuses_the_roots() {
        let dir = tempfile::tempdir().unwrap();
        let scope = scope_for(dir.path());
        let trash = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("gone.txt"), "still here").unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        std::fs::write(dir.path().join("sub.txt"), "x").unwrap();

        let said = remove_path(&scope, "gone.txt", &RemoveBody::default(), trash.path())
            .expect("a remove");
        assert!(
            !dir.path().join("gone.txt").exists(),
            "it is out of the workspace"
        );
        let moved = std::path::PathBuf::from(said["moved"].as_str().unwrap());
        assert!(moved.starts_with(trash.path()), "{moved:?}");
        assert_eq!(
            std::fs::read_to_string(&moved).unwrap(),
            "still here",
            "the bytes are in the trash, which is what makes a misclick cheap"
        );

        // Three refusals: the workspace itself, the repository's own metadata, and a path above it.
        let why =
            remove_path(&scope, "", &RemoveBody::default(), trash.path()).expect_err("the root");
        assert!(why.contains("workspace itself"), "{why}");
        let why =
            remove_path(&scope, ".git", &RemoveBody::default(), trash.path()).expect_err(".git");
        assert!(why.contains(".git"), "{why}");
        assert!(
            remove_path(&scope, "../outside", &RemoveBody::default(), trash.path()).is_err(),
            "a path above the root is not removable"
        );

        // A directory with entries only goes when the page says how many it saw.
        std::fs::create_dir_all(dir.path().join("full")).unwrap();
        std::fs::write(dir.path().join("full/one.txt"), "x").unwrap();
        let why = remove_path(
            &scope,
            "full",
            &RemoveBody {
                entries: Some(0),
                unseen: false,
            },
            trash.path(),
        )
        .expect_err("not confirmed");
        assert!(why.contains("1 entries"), "{why}");
        remove_path(
            &scope,
            "full",
            &RemoveBody {
                entries: Some(1),
                unseen: false,
            },
            trash.path(),
        )
        .expect("confirmed");
        assert!(!dir.path().join("full").exists());
    }

    fn base64(text: &str) -> String {
        // Small enough that the three-byte groups are easy to spell out rather than adding a crate.
        const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let bytes = text.as_bytes();
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let b = [
                chunk[0],
                *chunk.get(1).unwrap_or(&0),
                *chunk.get(2).unwrap_or(&0),
            ];
            let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
            out.push(T[(n >> 18) as usize & 63] as char);
            out.push(T[(n >> 12) as usize & 63] as char);
            out.push(if chunk.len() > 1 {
                T[(n >> 6) as usize & 63] as char
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                T[n as usize & 63] as char
            } else {
                '='
            });
        }
        out
    }

    /// `#943`: the page refuses `.env` by name, so it has to refuse a link that carries the same
    /// bytes — and refuse it in the listing too, or the tree advertises a path the reader answers
    /// with a sentence.
    #[cfg(unix)]
    #[test]
    fn a_workspace_link_to_a_secret_is_refused_by_the_reader_and_the_listing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".env"), "TOKEN=secret\n").unwrap();
        std::fs::write(dir.path().join("real.txt"), "hello\n").unwrap();
        std::os::unix::fs::symlink(".env", dir.path().join("notes.txt")).unwrap();
        let scope = scope_for(dir.path());

        let why = resolve(&scope, "notes.txt").expect_err("a link to a secret is a secret");
        assert!(why.contains("link to a secret file"), "{why}");
        assert!(text_of(&scope, "notes.txt").is_err());
        assert!(file_of(&scope, "notes.txt").is_err());

        let listing = list_dir(&scope, ".", false).expect("a listing");
        let names: Vec<&str> = listing["entries"]
            .as_array()
            .expect("entries")
            .iter()
            .filter_map(|entry| entry["name"].as_str())
            .collect();
        assert!(!names.contains(&"notes.txt"), "{names:?}");
        assert!(
            names.contains(&"real.txt"),
            "the ordinary file is still there: {names:?}"
        );
    }

    /// `#982`: a hidden root can itself be a link — `~/.ssh` pointing at `~/dots/ssh` is the shape
    /// `shell_isolate_hide` allows. `resolve` canonicalises the root, so it refuses the target; the
    /// listing compared the raw name only, and so offered a directory the page could not open.
    #[cfg(unix)]
    #[test]
    fn a_symlinked_hidden_root_hides_its_target_from_the_listing_as_the_reader_refuses_it() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("real.txt"), "hello\n").unwrap();
        std::fs::create_dir(dir.path().join("dots")).unwrap();
        std::fs::create_dir(dir.path().join("dots/ssh")).unwrap();
        std::fs::write(dir.path().join("dots/ssh/id_ed25519"), "PRIVATE\n").unwrap();
        // The hidden root is the link, not the directory it points at.
        std::os::unix::fs::symlink("dots/ssh", dir.path().join(".ssh")).unwrap();
        let scope = Scope {
            root: dir.path().to_path_buf(),
            roots: vec![dir.path().to_path_buf()],
            delivered: Vec::new(),
            hidden: vec![dir.path().join(".ssh")],
        };

        // The reader refuses the target through either name, because it resolves first.
        let why =
            resolve(&scope, "dots/ssh/id_ed25519").expect_err("the target is under a hidden root");
        assert!(why.contains("which this page does not read"), "{why}");
        assert!(text_of(&scope, ".ssh/id_ed25519").is_err());

        // The listing agrees: `dots` shows its ordinary entries and not the hidden target.
        let listing = list_dir(&scope, "dots", false).expect("a listing");
        let names: Vec<&str> = listing["entries"]
            .as_array()
            .expect("entries")
            .iter()
            .filter_map(|entry| entry["name"].as_str())
            .collect();
        assert!(!names.contains(&"ssh"), "{names:?}");
        // The root still lists the link itself, under the name the config hides.
        let root_listing = list_dir(&scope, ".", false).expect("a root listing");
        let root_names: Vec<&str> = root_listing["entries"]
            .as_array()
            .expect("entries")
            .iter()
            .filter_map(|entry| entry["name"].as_str())
            .collect();
        assert!(!root_names.contains(&".ssh"), "{root_names:?}");
        assert!(
            root_names.contains(&"dots"),
            "the parent is not hidden: {root_names:?}"
        );
        assert!(root_names.contains(&"real.txt"), "{root_names:?}");
    }

    /// `#2823`: `list_dir` classified a symlink with a plain `std::fs::metadata(&path)` — following
    /// it with no confinement check — so a link pointing out of `scope.roots` (and out of `hidden`)
    /// was probed outside the workspace and advertised as an ordinary `"dir"` or `"file"`, though
    /// `resolve` refuses to open it. `drawable`'s own doc: "an entry the reader would refuse must
    /// not appear usable".
    #[cfg(unix)]
    #[test]
    fn a_symlink_that_leaves_the_read_roots_is_listed_as_a_link_and_not_probed() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("passwd"), "root:x:0:0\n").unwrap();
        std::fs::create_dir(outside.path().join("etc")).unwrap();
        std::fs::write(dir.path().join("ordinary.txt"), "hello\n").unwrap();
        std::os::unix::fs::symlink(outside.path().join("passwd"), dir.path().join("escape.txt"))
            .unwrap();
        std::os::unix::fs::symlink(outside.path().join("etc"), dir.path().join("out")).unwrap();
        // A link that stays inside the workspace must still be classified by what it points at
        // (`#1006`: a symlinked directory expands in the pane).
        std::fs::create_dir(dir.path().join("inner")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("inner"), dir.path().join("inside")).unwrap();

        let scope = Scope {
            root: dir.path().to_path_buf(),
            roots: vec![dir.path().to_path_buf()],
            delivered: Vec::new(),
            hidden: Vec::new(),
        };
        let listing = list_dir(&scope, ".", false).expect("a listing");
        let kind_of = |name: &str| -> String {
            listing["entries"]
                .as_array()
                .expect("entries")
                .iter()
                .find(|e| e["name"].as_str() == Some(name))
                .and_then(|e| e["kind"].as_str())
                .unwrap_or_default()
                .to_string()
        };

        assert_eq!(
            kind_of("escape.txt"),
            "link",
            "a link out of the roots must not be advertised as a readable file"
        );
        assert_eq!(
            kind_of("out"),
            "link",
            "nor a link to a directory outside as a `dir`"
        );
        assert_eq!(
            kind_of("inside"),
            "dir",
            "a link inside the root still expands"
        );
        assert_eq!(kind_of("ordinary.txt"), "file");
        // And the reader really does refuse the escaping link, which is why it must not be drawn
        // as usable.
        assert!(resolve(&scope, "escape.txt").is_err());
        assert!(resolve(&scope, "out").is_err());
    }

    /// `#943`: a FIFO in the workspace used to hold a `spawn_blocking` worker in `open` forever.
    #[cfg(unix)]
    #[test]
    fn a_fifo_is_refused_rather_than_opened() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("pipe");
        let made = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
        if !made {
            return;
        }
        let scope = scope_for(dir.path());
        let why = text_of(&scope, "pipe").expect_err("a fifo has no bytes to read");
        assert!(why.contains("not a regular file"), "{why}");
        assert!(file_of(&scope, "pipe").is_err());
    }

    /// `#943`: the read is bounded by the cap, not by the length one `metadata` call reported.
    #[test]
    fn a_read_stops_at_the_cap_whatever_the_file_does_next() {
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("big.bin");
        std::fs::write(&big, vec![b'x'; 1024 + 10]).unwrap();
        let bytes = read_capped(&big, 1024).unwrap();
        assert_eq!(
            bytes.len(),
            1025,
            "the cap, plus the one byte that proves there was more"
        );
    }

    /// `#1432`: the upload confined the *directory* and then joined the browser's name onto it, so a
    /// link already sitting at that name was written through — and `fs::write` follows a dangling
    /// one without ever asking whether there was a file there.
    #[cfg(unix)]
    #[test]
    fn an_upload_is_refused_when_a_link_sits_at_its_name() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let victim = outside.path().join("authorized_keys");
        std::fs::write(&victim, "the person's own key\n").unwrap();
        symlink(&victim, root.path().join("notes.md")).unwrap();
        let scope = scope_for(root.path());

        for overwrite in [false, true] {
            let why = put_file(
                &scope,
                ".",
                &PutBody {
                    name: "notes.md".into(),
                    value: format!("data:text/plain;base64,{}", base64("owned")),
                    overwrite,
                },
            )
            .expect_err("a link out of the workspace is not a file to write");
            assert!(why.contains("outside the workspace"), "{why}");
            assert_eq!(
                std::fs::read_to_string(&victim).unwrap(),
                "the person's own key\n",
                "the bytes landed outside the workspace (overwrite: {overwrite})"
            );
        }

        // A *dangling* link is the second half: `Path::exists` follows the link, answered `false`,
        // and the write then created the file it pointed at.
        let dangling = outside.path().join("created-outside");
        symlink(&dangling, root.path().join("fresh.md")).unwrap();
        assert!(
            put_file(
                &scope,
                ".",
                &PutBody {
                    name: "fresh.md".into(),
                    value: format!("data:text/plain;base64,{}", base64("owned")),
                    overwrite: false,
                },
            )
            .is_err(),
            "a dangling link is not a free name"
        );
        assert!(!dangling.exists(), "the upload created a file outside");

        // And the directory itself: `..` and an absolute path both leave the workspace.
        for dir in ["..", "/etc"] {
            let why = put_file(
                &scope,
                dir,
                &PutBody {
                    name: "notes.md".into(),
                    value: format!("data:text/plain;base64,{}", base64("x")),
                    overwrite: false,
                },
            )
            .expect_err(dir);
            assert!(why.contains("outside the workspace"), "{dir}: {why}");
        }
    }

    /// `#1434`: `remove_path` resolved against every *read* root, so a `path=` naming an attachment
    /// the turn was holding moved it into the trash — and the later `view_image` on that path failed
    /// against a file the page had just said was there.
    #[test]
    fn the_write_routes_cannot_reach_a_read_root() {
        let root = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let attachment = store.path().join("shot.png");
        std::fs::write(&attachment, "png").unwrap();
        let mut scope = scope_for(root.path());
        scope.roots.push(store.path().to_path_buf());
        let trash = tempfile::tempdir().unwrap();
        let asked = attachment.display().to_string();

        // A read still reaches it: that is what `#1348` added the store for.
        assert!(
            resolve(&scope, &asked).is_ok(),
            "the preview still opens it"
        );

        let why = remove_path(&scope, &asked, &RemoveBody::default(), trash.path())
            .expect_err("a read root");
        assert!(why.contains("outside the workspace"), "{why}");
        assert!(
            attachment.exists(),
            "an attachment the turn was handed was moved to the trash"
        );

        let why = put_file(
            &scope,
            &store.path().display().to_string(),
            &PutBody {
                name: "dropped.md".into(),
                value: format!("data:text/plain;base64,{}", base64("x")),
                overwrite: false,
            },
        )
        .expect_err("a read root is not a place to write");
        assert!(why.contains("outside the workspace"), "{why}");
        assert!(
            !store.path().join("dropped.md").exists(),
            "the upload landed in the attachments store"
        );
    }

    /// `#1433`: the confirmation compared the browser's row count with a raw `read_dir().count()`,
    /// which is not the set the listing drew — so a folder holding a `.env` could never be removed
    /// through the pane, and one that could not be listed at all counted as empty.
    #[test]
    fn a_directory_is_removed_with_the_count_the_page_could_see() {
        let root = tempfile::tempdir().unwrap();
        let scope = scope_for(root.path());
        let trash = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("project")).unwrap();
        std::fs::write(root.path().join("project/main.rs"), "fn main() {}").unwrap();
        // Never drawn by the listing, so never counted by the page.
        std::fs::write(root.path().join("project/.env"), "KEY=value\n").unwrap();

        let listed = list_dir(&scope, "project", false).expect("a listing");
        let drawn = listed["entries"].as_array().unwrap().len();
        assert_eq!(drawn, 1, "the `.env` is not a row: {listed}");

        let why = remove_path(
            &scope,
            "project",
            &RemoveBody {
                entries: Some(2),
                unseen: false,
            },
            trash.path(),
        )
        .expect_err("a count the page cannot send");
        assert!(why.contains("holds 1 entries"), "{why}");

        // `#1526`: that count is the rows the page *drew*, and the `.env` was not one of them — so
        // the person has never seen it and a "1 entries" yes cannot cover it. Refused once, in
        // words that say what is being asked, and moved only when the caller says it knows.
        let why = remove_path(
            &scope,
            "project",
            &RemoveBody {
                entries: Some(drawn),
                unseen: false,
            },
            trash.path(),
        )
        .expect_err("the rows the pane never draws need their own word");
        assert!(
            why.contains("1 entries this pane never draws"),
            "a directory holding a `.env` moved on the count alone: {why}"
        );
        assert!(
            root.path().join("project/.env").exists(),
            "the refused remove moved the directory anyway"
        );

        remove_path(
            &scope,
            "project",
            &RemoveBody {
                entries: Some(drawn),
                unseen: true,
            },
            trash.path(),
        )
        .expect("the count the page drew is the count it is asked for");
        assert!(!root.path().join("project").exists());
    }

    /// `#1526`, the shape the count could not see: a directory holding *only* what the listing
    /// refuses to draw counted zero, so it was "empty" — moved with no confirmation at all, and the
    /// `.env` prohibition bypassed by putting the secret in a folder.
    #[test]
    fn a_directory_holding_only_what_the_listing_hides_is_not_called_empty() {
        let root = tempfile::tempdir().unwrap();
        let scope = scope_for(root.path());
        let trash = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("secrets")).unwrap();
        std::fs::write(root.path().join("secrets/.env"), "TOKEN=secret\n").unwrap();

        let listed = list_dir(&scope, "secrets", false).expect("a listing");
        assert_eq!(
            listed["entries"].as_array().unwrap().len(),
            0,
            "the `.env` is not a row: {listed}"
        );

        for entries in [None, Some(0)] {
            let why = remove_path(
                &scope,
                "secrets",
                &RemoveBody {
                    entries,
                    unseen: false,
                },
                trash.path(),
            )
            .expect_err("an unseen entry is not an empty directory");
            assert!(why.contains("never draws"), "{entries:?}: {why}");
            assert!(root.path().join("secrets/.env").exists(), "{entries:?}");
        }

        remove_path(
            &scope,
            "secrets",
            &RemoveBody {
                entries: None,
                unseen: true,
            },
            trash.path(),
        )
        .expect("told about them, the person may still move the folder");
        assert!(!root.path().join("secrets").exists());
    }

    /// `#1692`: two same-named dangling links removed in one second are two things in the trash, not
    /// one. `Path::exists()` follows the link and answers `false` for a dangling one, so the second
    /// remove reused the slot the first had just filled and renamed over it.
    #[test]
    fn two_dangling_links_of_one_name_both_reach_the_trash() {
        let root = tempfile::tempdir().unwrap();
        let scope = scope_for(root.path());
        let trash = tempfile::tempdir().unwrap();
        for dir in ["a", "b"] {
            std::fs::create_dir(root.path().join(dir)).unwrap();
            std::os::unix::fs::symlink("gone", root.path().join(dir).join("link")).unwrap();
        }
        for dir in ["a", "b"] {
            remove_path(
                &scope,
                &format!("{dir}/link"),
                &RemoveBody::default(),
                trash.path(),
            )
            .unwrap_or_else(|e| panic!("{dir}/link: {e}"));
        }
        let mut kept = 0;
        for stamp in std::fs::read_dir(trash.path()).unwrap().flatten() {
            for row in std::fs::read_dir(stamp.path()).unwrap().flatten() {
                assert!(
                    row.path()
                        .symlink_metadata()
                        .unwrap()
                        .file_type()
                        .is_symlink(),
                    "a link is what moved: {}",
                    row.path().display()
                );
                kept += 1;
            }
        }
        assert_eq!(kept, 2, "the second link overwrote the first in the trash");
    }

    /// `#1784`: the slot was chosen by looking and then moved into, so two removals of one name in
    /// one second could both see `1-<name>` free and the second `rename` replaced the first entry.
    #[test]
    fn two_removals_of_one_name_in_one_second_keep_both_entries() {
        let root = tempfile::tempdir().unwrap();
        let trash = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("a")).unwrap();
        std::fs::create_dir_all(root.path().join("b")).unwrap();
        std::fs::write(root.path().join("a/notes.txt"), "from a").unwrap();
        std::fs::write(root.path().join("b/notes.txt"), "from b").unwrap();

        let (one, two) = (scope_for(root.path()), scope_for(root.path()));
        let (first_trash, second_trash) = (trash.path().to_path_buf(), trash.path().to_path_buf());
        let first = std::thread::spawn(move || {
            remove_path(&one, "a/notes.txt", &RemoveBody::default(), &first_trash)
        });
        // A start line, so both requests pick their slot in the same second as often as possible —
        // which is the window the defect lived in.
        let second = std::thread::spawn(move || {
            remove_path(&two, "b/notes.txt", &RemoveBody::default(), &second_trash)
        });
        first.join().unwrap().expect("a");
        second.join().unwrap().expect("b");

        let mut found: Vec<String> = Vec::new();
        for stamp in std::fs::read_dir(trash.path()).unwrap() {
            for entry in std::fs::read_dir(stamp.unwrap().path()).unwrap() {
                found.push(std::fs::read_to_string(entry.unwrap().path()).unwrap());
            }
        }
        found.sort();
        assert_eq!(
            found,
            ["from a".to_string(), "from b".to_string()],
            "one removal replaced the other in the trash"
        );
    }

    /// `#1527`: the remove resolved the row through `canonicalize`, so a link's *target* went to the
    /// trash and the row stayed behind as a dangling link — and a row that was already dangling
    /// could not be removed at all, because there was nothing to resolve.
    #[cfg(unix)]
    #[test]
    fn a_remove_moves_the_link_and_never_the_file_behind_it() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let scope = scope_for(root.path());
        let trash = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join(".env"), "TOKEN=secret\n").unwrap();
        std::fs::write(root.path().join("real.txt"), "the file itself").unwrap();
        symlink("real.txt", root.path().join("link.txt")).unwrap();

        let said = remove_path(&scope, "link.txt", &RemoveBody::default(), trash.path())
            .expect("the row goes");
        assert!(
            std::fs::symlink_metadata(root.path().join("link.txt")).is_err(),
            "the link is still in the workspace"
        );
        assert_eq!(
            std::fs::read_to_string(root.path().join("real.txt")).unwrap(),
            "the file itself",
            "the file the link named was moved instead of the link"
        );
        let moved = std::path::PathBuf::from(said["moved"].as_str().unwrap());
        assert!(
            std::fs::symlink_metadata(&moved)
                .expect("the trash entry")
                .file_type()
                .is_symlink(),
            "the trash got the link, not what it pointed at: {moved:?}"
        );

        // A dangling link names nothing, so there is nothing to refuse — and before this it could
        // not be removed at all.
        symlink("nowhere-at-all.txt", root.path().join("dead.txt")).unwrap();
        remove_path(&scope, "dead.txt", &RemoveBody::default(), trash.path())
            .expect("a dangling link is a row like any other");
        assert!(std::fs::symlink_metadata(root.path().join("dead.txt")).is_err());

        // The refusals still read the resolved form: a link to a secret is a secret (`#943`).
        symlink(".env", root.path().join("sneaky.txt")).unwrap();
        let why = remove_path(&scope, "sneaky.txt", &RemoveBody::default(), trash.path())
            .expect_err("a link to a secret");
        assert!(why.contains("link to a secret file"), "{why}");
        assert!(
            root.path().join(".env").exists()
                && std::fs::symlink_metadata(root.path().join("sneaky.txt")).is_ok(),
            "the refused remove took something with it"
        );
    }

    /// `#1964`: the metadata is the directory *and* everything under it. A remove that named
    /// `.git/HEAD` had a `file_name` of `HEAD`, slipped past the check and moved a repository file
    /// into the trash.
    #[test]
    fn a_remove_refuses_a_file_inside_the_git_directory() {
        let dir = tempfile::tempdir().unwrap();
        let scope = scope_for(dir.path());
        let trash = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        std::fs::write(dir.path().join(".git/HEAD"), "ref: refs/heads/develop\n").unwrap();

        let why = remove_path(&scope, ".git/HEAD", &RemoveBody::default(), trash.path())
            .expect_err("a repository file");
        assert!(why.contains(".git"), "{why}");
        assert!(
            dir.path().join(".git/HEAD").exists(),
            "the repository is still a repository"
        );
    }

    /// `#2035`: an absolute path of one component names the root of the filesystem, not a row of
    /// this workspace — `/link` used to remove the same-named link here when `confine` refused it
    /// and the empty directory part was read as `.`.
    #[cfg(unix)]
    #[test]
    fn an_absolute_path_of_one_component_does_not_name_a_workspace_link() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let scope = scope_for(root.path());
        let trash = tempfile::tempdir().unwrap();
        symlink("nowhere-at-all.txt", root.path().join("link")).unwrap();

        let why = remove_path(&scope, "/link", &RemoveBody::default(), trash.path())
            .expect_err("a path above the root");
        assert!(why.contains("outside the workspace"), "{why}");
        assert!(
            std::fs::symlink_metadata(root.path().join("link")).is_ok(),
            "the workspace link named by a path from outside was moved"
        );
    }

    /// `#1512`: the trash lives under `<state>` and the workspace is wherever the person's files
    /// are, so `rename` answered `EXDEV` — and the pane's only destructive verb was dead exactly
    /// where a workspace most often is. The fallback is a copy, then a removal.
    #[cfg(unix)]
    #[test]
    fn a_remove_across_filesystems_copies_instead_of_failing() {
        use std::os::unix::fs::MetadataExt;

        // A second filesystem is the trigger, and one filesystem cannot be made to answer `EXDEV`.
        // Where the host has only one — a container with `/dev/shm` on the same mount — there is no
        // case to make here, which is the same rule the fifo test follows.
        let elsewhere = std::path::Path::new("/dev/shm");
        let root = tempfile::tempdir().unwrap();
        let here = std::fs::metadata(root.path()).unwrap().dev();
        let Some(there) = std::fs::metadata(elsewhere).ok().map(|m| m.dev()) else {
            return;
        };
        if here == there {
            return;
        }
        let trash = tempfile::tempdir_in(elsewhere).unwrap();
        let scope = scope_for(root.path());
        std::fs::create_dir(root.path().join("work")).unwrap();
        std::fs::write(root.path().join("work/one.txt"), "one").unwrap();
        std::fs::create_dir(root.path().join("work/deep")).unwrap();
        std::fs::write(root.path().join("work/deep/two.txt"), "two").unwrap();

        let said = remove_path(
            &scope,
            "work",
            &RemoveBody {
                entries: Some(2),
                unseen: false,
            },
            trash.path(),
        )
        .expect("a cross-device move is a move");
        assert!(!root.path().join("work").exists(), "the original stayed");
        let moved = std::path::PathBuf::from(said["moved"].as_str().unwrap());
        assert_eq!(
            std::fs::read_to_string(moved.join("one.txt")).unwrap(),
            "one"
        );
        assert_eq!(
            std::fs::read_to_string(moved.join("deep/two.txt")).unwrap(),
            "two",
            "the tree went across whole"
        );
    }

    /// The half of `#1512` a single filesystem can still prove: the copy keeps the tree's shape and
    /// copies a link *as* a link, because following one would duplicate bytes the row only names.
    #[cfg(unix)]
    #[test]
    fn the_cross_device_copy_keeps_the_tree_and_the_links_it_finds() {
        use std::os::unix::fs::symlink;

        let from = tempfile::tempdir().unwrap();
        let to = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(from.path().join("a/b")).unwrap();
        std::fs::write(from.path().join("a/b/f.txt"), "bytes").unwrap();
        symlink("../b/f.txt", from.path().join("a/link")).unwrap();
        let dest = to.path().join("a");

        copy_tree(&from.path().join("a"), &dest).unwrap();
        assert_eq!(
            std::fs::read_to_string(dest.join("b/f.txt")).unwrap(),
            "bytes"
        );
        let link = dest.join("link");
        assert!(
            std::fs::symlink_metadata(&link)
                .expect("the link")
                .file_type()
                .is_symlink(),
            "the copy followed the link instead of copying it"
        );
        assert_eq!(
            std::fs::read_link(&link).unwrap(),
            std::path::Path::new("../b/f.txt")
        );
    }

    /// The mirror image of the same bug: a directory whose entries cannot be read is not an empty
    /// one, and the old `unwrap_or(0)` moved it with no confirmation at all.
    #[cfg(unix)]
    #[test]
    fn a_directory_that_cannot_be_listed_is_not_called_empty() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let scope = scope_for(root.path());
        let trash = tempfile::tempdir().unwrap();
        let dir = root.path().join("locked");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("inside.txt"), "x").unwrap();
        // `r-x` gone: the entries cannot be read, but the directory is still renameable.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o300)).unwrap();
        if std::fs::read_dir(&dir).is_ok() {
            // Running as root: the mode proves nothing, so there is no case to make here.
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            return;
        }

        let why = remove_path(&scope, "locked", &RemoveBody::default(), trash.path())
            .expect_err("it cannot be read");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(why.contains("cannot be listed"), "{why}");
        assert!(
            dir.exists(),
            "an unreadable directory was moved as if it were empty"
        );
    }

    /// `#1785`: the page is given `LIST_CAP` rows, so an entry past the cap was never drawn — and
    /// the remove compared against every entry the listing *could* draw, so it counted as seen.
    #[test]
    fn an_entry_past_the_listing_cap_is_unseen() {
        let dir = tempfile::tempdir().unwrap();
        let scope = scope_for(dir.path());
        let trash = tempfile::tempdir().unwrap();
        let many = dir.path().join("many");
        std::fs::create_dir_all(&many).unwrap();
        for n in 0..(LIST_CAP + 1) {
            std::fs::write(many.join(format!("f{n}.txt")), "x").unwrap();
        }
        let why = remove_path(
            &scope,
            "many",
            &RemoveBody {
                entries: Some(LIST_CAP),
                unseen: false,
            },
            trash.path(),
        )
        .expect_err("the 501st entry was never a row on the page");
        assert!(why.contains("1 entries"), "{why}");
    }
}

#[cfg(test)]
mod range_tests {
    use super::{parse_range, sniff_media};

    /// `#1040`: the table, not one container. A `.jpg` is `FF D8 FF`, which matched an MP3 arm
    /// whose whole test was "first byte is `FF`" — that arm returned before the image arms below it,
    /// so `image/jpeg` was unreachable and a delivered JPEG was served as `audio/mpeg`.
    #[test]
    fn every_signature_the_sniff_claims_to_know_is_read_in_its_own_name() {
        assert_eq!(
            sniff_media(b"RIFF\x00\x00\x00\x00WAVEfmt "),
            Some("audio/wav")
        );
        assert_eq!(sniff_media(b"ID3\x04\x00"), Some("audio/mpeg"));
        assert_eq!(
            sniff_media(&[0xFF, 0xFB, 0x90, 0x00]),
            Some("audio/mpeg"),
            "a frame sync: `FF`, then the top three bits of the next byte"
        );
        assert_eq!(sniff_media(&[0xFF, 0xD8, 0xFF, 0xE0]), Some("image/jpeg"));
        assert_eq!(sniff_media(b"\x89PNG\r\n\x1a\n"), Some("image/png"));
        assert_eq!(sniff_media(b"GIF89a"), Some("image/gif"));
        assert_eq!(sniff_media(b"OggS\x00\x02"), Some("audio/ogg"));
        assert_eq!(sniff_media(b"fLaC\x00\x00"), Some("audio/flac"));
        assert_eq!(sniff_media(b"\x1aE\xdf\xa3"), Some("video/webm"));
        // `#1877`: an `isom`/`mp42` brand cannot say whether the tracks are audio, so a head with no
        // `moov` in it answers nothing and the name decides; a short file with one does say.
        let mut mp4 = vec![0u8, 0, 0, 0x20];
        mp4.extend_from_slice(b"ftypisom");
        assert_eq!(
            sniff_media(&mp4),
            None,
            "a head cannot say, so the name does"
        );
        let mut m4v = vec![0u8, 0, 0, 0x20];
        m4v.extend_from_slice(b"ftypM4V ");
        assert_eq!(sniff_media(&m4v), Some("video/mp4"));
        let mut m4a = vec![0u8, 0, 0, 0x20];
        m4a.extend_from_slice(b"ftypM4A ");
        assert_eq!(sniff_media(&m4a), Some("audio/mp4"));
        assert_eq!(sniff_media(b"just words"), None);
    }

    /// `#1877`: one table, two readers — this crate reads `eclipse_core::audio::sniff_media`, so the
    /// drift that once made a UTF-16 text file `audio/mpeg` here cannot come back unnoticed.
    #[test]
    fn the_web_sniffer_and_the_core_table_agree() {
        let cases: Vec<&[u8]> = vec![
            b"RIFF\x00\x00\x00\x00WAVEfmt ",
            b"ID3\x04\x00",
            &[0xFF, 0xFB, 0x90, 0x00],
            &[0xFF, 0xF1, 0x50, 0x80],
            &[0xFF, 0xFE, b'h', 0x00],
            b"OggS\x00\x02",
            b"fLaC\x00\x00",
            &[0x1A, 0x45, 0xDF, 0xA3],
            &[0xFF, 0xD8, 0xFF, 0xE0],
            b"just words",
        ];
        for bytes in cases {
            assert_eq!(
                sniff_media(bytes),
                eclipse_core::audio::sniff_media(bytes).map(|media| media.mime),
                "{bytes:?}"
            );
        }
    }

    /// `#1049`: a range of an empty file is unsatisfiable; a plain GET of one is still `200`.
    #[test]
    fn an_empty_file_cannot_answer_a_byte_range() {
        assert_eq!(
            parse_range(None, 0),
            Ok((0, 0)),
            "no header: a `200` with no body, which is what the route sends"
        );
        assert!(
            parse_range(Some("bytes=0-"), 0).is_err(),
            "`206` with `bytes 0-0/0` claims a byte the file does not have"
        );
        assert!(parse_range(Some("bytes=-1"), 0).is_err());
    }

    /// `#1033`: a player asks three questions of a file — where does it start (`bytes=0-`), where
    /// does it end (`bytes=-N`), and is there anything past this point (`bytes=len-`). The third is
    /// why a range past the end is unsatisfiable: answering with the last byte of the file is a
    /// claim that something is there, and a decoder that believes it reports `MEDIA_ERR_DECODE`
    /// while the clock runs on. The second is a suffix: the *tail* of the file, not its head.
    #[test]
    fn a_suffix_is_the_tail_and_past_the_end_is_unsatisfiable() {
        assert_eq!(parse_range(Some("bytes=-100"), 1000), Ok((900, 999)));
        assert_eq!(parse_range(Some("bytes=0-"), 1000), Ok((0, 999)));
        assert_eq!(parse_range(Some("bytes=100-199"), 1000), Ok((100, 199)));
        assert_eq!(
            parse_range(None, 1000),
            Ok((0, 999)),
            "no range is the head"
        );
        assert!(
            parse_range(Some("bytes=1000-"), 1000).is_err(),
            "one past the end asks a question the file can answer with `416`"
        );
        assert!(parse_range(Some("bytes=999999-"), 1000).is_err());
        assert!(
            parse_range(Some("bytes=-0"), 1000).is_err(),
            "nothing asked"
        );
        assert_eq!(
            parse_range(Some("bytes=0-"), 40_000_000).map(|(s, e)| (s, e - s + 1)),
            Ok((0, 8 * 1024 * 1024)),
            "and a response is still one bounded chunk"
        );
    }
}
