//! `#810`: the workspace the agent writes into, read-only, behind three routes.
//!
//! Every file tool is confined to `Config::workspace_root`, and the confinement is one function —
//! `eclipse_core::tools::confine` — that resolves the requested path against that root and refuses
//! it when the nearest existing ancestor leaves it. This module does not write a second rule for
//! "is this inside the workspace"; it calls that one. A second implementation is how one surface
//! comes to allow what another refuses.
//!
//! Three verbs, and no write:
//!
//! * `GET /api/fs/list?path=.` — one directory level, with a cap and a count of what was left out.
//! * `GET /api/fs/read-text?path=…` — a bounded read for a preview, or a sentence saying binary.
//! * `GET /api/fs/download?path=…` — the bytes, as an attachment.
//!
//! Two classes of path are refused on top of the confinement, both for the reason the shell's own
//! sandbox refuses them: `.env` and its variants (a secret the agent is not handed either), and
//! everything in `[tools] shell_isolate_hide` — `~/.ssh`, `~/.gnupg`, `~/.aws`, `~/.hermes` by
//! default. A page that could list what the sandbox binds `/dev/null` over would be a wider door to
//! the same directory.
//!
//! Nothing here reads the attachments store: pictures the reader sent live under
//! `<sessions>/<session>/…`, deliberately outside the workspace, and this route cannot reach them.

use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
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
    root: PathBuf,
    hidden: Vec<PathBuf>,
}

/// The workspace this process serves and the paths it will not read.
///
/// Both come from the config the process was started with, re-read per request: the same file the
/// settings window edits, so an operator who moves the workspace does not have to restart the
/// dashboard for it to stop reading the old one.
fn scope(st: &Shared) -> Result<Scope, String> {
    let cfg = st.reload_config()?;
    let root = cfg.workspace_root(&eclipse_core::config::process_env);
    let root = std::fs::canonicalize(&root).unwrap_or(root);
    let mut hidden = eclipse_core::config::default_hidden_paths();
    for path in &cfg.tools.shell_isolate_hide {
        if !hidden.contains(path) {
            hidden.push(path.clone());
        }
    }
    Ok(Scope { root, hidden })
}

/// The file or directory a request names, or the sentence that refuses it.
fn resolve(scope: &Scope, asked: &str) -> Result<PathBuf, String> {
    let asked = asked.trim();
    let asked = if asked.is_empty() { "." } else { asked };
    // The tools' own rule: a path resolves against the root, and the nearest existing ancestor must
    // stay inside it — which is what refuses `../`, an absolute path outside, and a symlink that
    // points out of the tree.
    let path = eclipse_core::tools::confine(&scope.root, asked).map_err(|e| e.to_string())?;
    if is_secret_file(&path) {
        return Err(format!(
            "`{asked}` is a secret file (`.env` and its variants); the page does not read it"
        ));
    }
    // Hidden roots are compared after resolution, so a symlink inside the workspace that points at
    // `~/.ssh` is refused like the path itself would be.
    let real = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
    for hidden in &scope.hidden {
        let hidden = std::fs::canonicalize(hidden).unwrap_or_else(|_| hidden.clone());
        if real == hidden || real.starts_with(&hidden) {
            return Err(format!(
                "`{asked}` is under `{}`, which this page does not read",
                hidden.display()
            ));
        }
    }
    Ok(path)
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
    let asked = ask.path.unwrap_or_else(|| ".".into());
    off_thread!(
        move || list_dir(&scope, &asked),
        "the listing did not finish"
    )
}

fn list_dir(scope: &Scope, asked: &str) -> Result<serde_json::Value, String> {
    let dir = resolve(scope, asked)?;
    let meta = std::fs::metadata(&dir).map_err(|e| format!("`{asked}` cannot be read: {e}"))?;
    if !meta.is_dir() {
        return Err(format!("`{asked}` is not a directory"));
    }
    let mut entries = Vec::new();
    let mut more = 0usize;
    let read = std::fs::read_dir(&dir).map_err(|e| format!("`{asked}` cannot be listed: {e}"))?;
    for entry in read.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let path = entry.path();
        if is_secret_file(&path) {
            continue;
        }
        if scope
            .hidden
            .iter()
            .any(|h| path.starts_with(h) || path == *h)
        {
            continue;
        }
        let kind = match entry.file_type() {
            Ok(t) if t.is_dir() => "dir",
            Ok(t) if t.is_symlink() => "link",
            _ => "file",
        };
        if entries.len() >= LIST_CAP {
            more += 1;
            continue;
        }
        entries.push(serde_json::json!({
            "name": name,
            "kind": kind,
            "size": entry.metadata().map(|m| m.len()).unwrap_or(0),
        }));
    }
    entries.sort_by(|a, b| {
        let kind = |v: &serde_json::Value| v["kind"].as_str().unwrap_or("").to_string();
        let name = |v: &serde_json::Value| v["name"].as_str().unwrap_or("").to_string();
        kind(a).cmp(&kind(b)).then_with(|| name(a).cmp(&name(b)))
    });
    Ok(serde_json::json!({
        "path": asked,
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
    let meta = std::fs::metadata(&path).map_err(|e| format!("`{asked}` cannot be read: {e}"))?;
    if meta.is_dir() {
        return Err(format!("`{asked}` is a directory; list it instead"));
    }
    if meta.len() > TEXT_CAP as u64 {
        return Err(format!(
            "`{asked}` is {} bytes; the preview reads at most {TEXT_CAP}",
            meta.len()
        ));
    }
    let bytes = std::fs::read(&path).map_err(|e| format!("`{asked}` cannot be read: {e}"))?;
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

fn file_of(scope: &Scope, asked: &str) -> Result<(String, Vec<u8>), String> {
    let path = resolve(scope, asked)?;
    let meta = std::fs::metadata(&path).map_err(|e| format!("`{asked}` cannot be read: {e}"))?;
    if meta.is_dir() {
        return Err(format!("`{asked}` is a directory; a download is one file"));
    }
    if meta.len() > DOWNLOAD_CAP {
        return Err(format!(
            "`{asked}` is {} bytes; the page downloads at most {DOWNLOAD_CAP}",
            meta.len()
        ));
    }
    let bytes = std::fs::read(&path).map_err(|e| format!("`{asked}` cannot be read: {e}"))?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".to_string());
    Ok((name, bytes))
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
}
