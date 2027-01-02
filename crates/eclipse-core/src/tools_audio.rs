//! Built-in audio tools: `transcribe` (speech-to-text) and `speak` (text-to-speech) (`#648`).
//!
//! Each tool is registered only when its `[audio]` key names a route:
//! - `[audio] transcribe` -> registers `transcribe {path, language?}`
//! - `[audio] speak` -> registers `speak {text, path?, voice?, format?}`
//!
//! `transcribe` reads through the run's read roots (`#1348`) — the workspace, and the store an
//! audio attachment landed in — while `speak` writes inside the workspace alone, through the one
//! `tools::confine` every writer uses. There is no second copy of the rule here. `transcribe` checks byte and duration caps before
//! upload and returns a labelled block (`transcript of <file>, written by <model>`) so the turn
//! model and persisted session never pretend the model listened directly.

use crate::audio::{
    duration_seconds, speak_bytes, transcribe_bytes, transcript_block, AudioRoute, MAX_AUDIO_BYTES,
};
use crate::config::Config;
use crate::tools::{ReadRoots, Tool, ToolError, ToolRegistry};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The `transcribe` tool: upload a workspace audio file to `<route>/audio/transcriptions`.
pub struct TranscribeTool {
    route: AudioRoute,
    roots: ReadRoots,
    max_bytes: usize,
    max_seconds: u64,
    max_output_bytes: usize,
    description: String,
}

impl TranscribeTool {
    pub fn new(
        route: AudioRoute,
        roots: ReadRoots,
        max_seconds: u64,
        max_output_bytes: usize,
    ) -> Self {
        let description = format!(
            "Transcribe an audio file this run may read — in the workspace, or an attachment whose \
             path the turn names — using route `{}` (model `{}`). Checks size (<= {} bytes) and \
             duration (<= {max_seconds}s) before uploading and returns a labelled transcript block.",
            route.route_name, route.model, MAX_AUDIO_BYTES
        );
        Self {
            route,
            roots,
            max_bytes: MAX_AUDIO_BYTES,
            max_seconds,
            max_output_bytes,
            description,
        }
    }

    /// Override the upload byte cap (for testing over-cap refusal without allocating 25 MiB).
    #[cfg(test)]
    pub(crate) fn with_max_bytes(mut self, max_bytes: usize) -> Self {
        self.max_bytes = max_bytes;
        self
    }
}

#[async_trait]
impl Tool for TranscribeTool {
    fn name(&self) -> &str {
        "transcribe"
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to an audio file inside the workspace (e.g. memo.m4a, clip.wav)."
                },
                "language": {
                    "type": "string",
                    "description": "Optional ISO-639-1 language code hint (e.g. \"en\")."
                }
            },
            "required": ["path"]
        })
    }

    fn describe_call(&self, args: &Value) -> String {
        let path = args["path"].as_str().unwrap_or("?");
        format!("transcribe {path}")
    }

    /// `#1888`: the smart approver is told which paths a call touches, as the file tools already
    /// do — a `transcribe` call reads a file and sends its bytes off the machine, which is exactly
    /// the decision that needs a fact line rather than a description.
    fn facts(&self, args: &Value) -> Vec<String> {
        crate::tools::path_facts_in(self.roots.as_slice(), args.get("path"))
    }

    async fn call(&self, args: Value) -> Result<String, ToolError> {
        let requested = args
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ToolError::InvalidArgs("`path` is required and cannot be empty".into())
            })?;
        // `#2845`: a wrong-typed `language` was read with `and_then(Value::as_str)`, so a number
        // or a boolean was silently treated as omitted and the audio went out with no hint. The
        // sibling `SpeakTool` below already reads its arguments through `opt_str_arg`.
        let language = crate::tools::opt_str_arg(&args, "language")?
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let resolved = crate::tools::confine_read(self.roots.as_slice(), requested)?;
        let meta = tokio::fs::metadata(&resolved)
            .await
            .map_err(|e| ToolError::Failed(format!("cannot read `{requested}`: {e}")))?;
        if !meta.is_file() {
            return Err(ToolError::Failed(format!(
                "`{requested}` is not a regular file"
            )));
        }
        if meta.len() == 0 {
            return Err(ToolError::Failed(format!(
                "`{requested}` is empty (0 bytes) — nothing to transcribe"
            )));
        }
        if meta.len() > self.max_bytes as u64 {
            return Err(ToolError::Failed(format!(
                "`{requested}` is {} bytes, over the {}-byte upload limit — refused before upload",
                meta.len(),
                self.max_bytes
            )));
        }
        let bytes = {
            // `#2659`: the file can grow between the metadata check and the read; bound the read
            // itself instead of trusting `meta.len()`, as `ViewImage` already does.
            use tokio::io::AsyncReadExt;
            let mut bytes = Vec::new();
            tokio::fs::File::open(&resolved)
                .await
                .map_err(|e| ToolError::Failed(format!("cannot read `{requested}`: {e}")))?
                .take(self.max_bytes as u64 + 1)
                .read_to_end(&mut bytes)
                .await
                .map_err(|e| ToolError::Failed(format!("cannot read `{requested}`: {e}")))?;
            if bytes.len() > self.max_bytes {
                return Err(ToolError::Failed(format!(
                    "`{requested}` is {} bytes, over the {}-byte upload limit — refused before upload",
                    bytes.len(),
                    self.max_bytes
                )));
            }
            bytes
        };
        let filename = resolved
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(requested);
        // `#871`: the tool result is the file's words, but the upload is network egress to a
        // third-party endpoint — and the tool runs under the `read_file` policy, so a
        // prompt-injected model could post `.env` or a key to the transcription route and read it
        // back as a "transcript".
        //
        // `#1887`: the gate used to be `mime_for`, which sniffs the bytes and *falls back to the
        // extension* — so it read "the bytes are audio, or you called it `.wav`", and a PNG or a
        // plain-text file named `notes.wav` was uploaded. It is `sniff_media` that must answer an
        // audio container now, and a headerless body is acceptable only when the extension is
        // `pcm` (the one format with no header to sniff).
        let ext_is_pcm = Path::new(filename)
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("pcm"));
        match crate::audio::sniff_media(&bytes) {
            Some(media) if media.mime.starts_with("audio/") || media.mime == "video/webm" => {}
            Some(media) => {
                return Err(ToolError::Failed(format!(
                    "`{requested}` is {}, not audio: transcribing uploads the bytes to the \
                     configured endpoint, so nothing that is not audio is sent there",
                    media.name
                )));
            }
            None if crate::audio::is_iso_bmff(&bytes) || ext_is_pcm => {}
            None => {
                return Err(ToolError::Failed(format!(
                    "`{requested}` has neither an audio header nor a `.pcm` name: transcribing \
                     uploads the bytes to the configured endpoint, so nothing that is not audio \
                     is sent there"
                )));
            }
        }

        let transcript = transcribe_bytes(
            &self.route,
            filename,
            &bytes,
            language,
            self.max_bytes,
            self.max_seconds,
            self.max_output_bytes,
        )
        .await
        .map_err(ToolError::Failed)?;

        Ok(transcript_block(
            &transcript.filename,
            &transcript.model,
            &transcript.text,
        ))
    }
}

/// The `speak` tool: synthesise text via `<route>/audio/speech` and write a playable file inside
/// the workspace.
pub struct SpeakTool {
    route: AudioRoute,
    root: PathBuf,
    description: String,
}

impl SpeakTool {
    pub fn new(route: AudioRoute, workspace: PathBuf) -> Self {
        let root = std::fs::canonicalize(&workspace).unwrap_or(workspace);
        let description = format!(
            "Synthesise speech via route `{}` (model `{}`), write a playable audio file inside the \
             workspace, and deliver it to the person. The answer ends with a `MEDIA:<absolute path>` \
             line, which is what attaches the file to the chat or the dashboard — do not drop it. \
             Says the written path, byte size and duration.",
            route.route_name, route.model
        );
        Self {
            route,
            root,
            description,
        }
    }

    /// Refuse a destination that already exists (`#1884`: this runs before the request, and again
    /// under the path lock when the bytes arrive).
    async fn refuse_existing(&self, dest: &Path, display: &str) -> Result<(), ToolError> {
        if tokio::fs::symlink_metadata(dest).await.is_ok() {
            return Err(ToolError::Failed(format!(
                "`{display}` already exists: `speak` does not overwrite a file. Pick another \
                 name, or delete it first"
            )));
        }
        Ok(())
    }
}

fn infer_format(requested_format: Option<&str>, path: Option<&str>) -> Result<String, ToolError> {
    const ALLOWED: &[&str] = &["mp3", "wav", "opus", "flac", "aac", "pcm"];
    if let Some(fmt) = requested_format.map(str::trim).filter(|s| !s.is_empty()) {
        let lower = fmt.to_ascii_lowercase();
        if ALLOWED.contains(&lower.as_str()) {
            return Ok(lower);
        }
        return Err(ToolError::InvalidArgs(format!(
            "`format` must be one of {}, not `{fmt}`",
            ALLOWED.join(", ")
        )));
    }
    // `#1886`: every unrecognised extension used to become mp3, so `reply.txt` was written with
    // mp3 bytes — the tool's contract is that the extension names what the bytes are, and a silent
    // guess widens the gap instead of closing it. `.m4a` also mapped to `aac`, which is raw ADTS
    // rather than an MP4 container, under a name that promises ISO BMFF. Both are refused now.
    if let Some(p) = path {
        let ext = Path::new(p)
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase);
        return match ext.as_deref() {
            Some("wav") => Ok("wav".into()),
            Some("mp3") => Ok("mp3".into()),
            Some("opus" | "ogg") => Ok("opus".into()),
            Some("flac") => Ok("flac".into()),
            Some("aac") => Ok("aac".into()),
            Some("pcm") => Ok("pcm".into()),
            Some(other) => Err(ToolError::InvalidArgs(format!(
                "`.{other}` is not an audio format Eclipse writes: name the file `.{}`, or pass \
                 `format`",
                ALLOWED.join("`, `.`")
            ))),
            None => Err(ToolError::InvalidArgs(format!(
                "`{p}` has no extension, so the format cannot be inferred: pass `format` (one of {}) \
                 or name the file with one",
                ALLOWED.join(", ")
            ))),
        };
    }
    Ok("mp3".into())
}

/// Whether the container the bytes are answers the format that was asked for.
///
/// `#2223`: `sniff_media` names an Ogg stream `Ogg`, while `infer_format` speaks codec names — so
/// a valid Ogg Opus reply, exactly what `format = "opus"` asks for, was reported as ", Ogg bytes
/// rather than opus".
fn container_answers_format(container: &str, format: &str) -> bool {
    container.eq_ignore_ascii_case(format)
        || (container.eq_ignore_ascii_case("ogg") && format.eq_ignore_ascii_case("opus"))
}

#[async_trait]
impl Tool for SpeakTool {
    fn name(&self) -> &str {
        "speak"
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "text": {
                    "type": "string",
                    "description": "The text to synthesise into speech."
                },
                "path": {
                    "type": "string",
                    "description": "Optional output file path inside the workspace (e.g. out/reply.wav). Defaults to a new file in the workspace root."
                },
                "voice": {
                    "type": "string",
                    "description": "Optional voice name (default \"alloy\")."
                },
                "format": {
                    "type": "string",
                    "enum": ["mp3", "wav", "opus", "flac", "aac", "pcm"],
                    "description": "Optional audio format; inferred from `path` extension when omitted, else `mp3`."
                }
            },
            "required": ["text"]
        })
    }

    fn describe_call(&self, args: &Value) -> String {
        match args.get("path").and_then(Value::as_str).map(str::trim) {
            Some(p) if !p.is_empty() => format!("speak -> {p}"),
            _ => {
                let len = args
                    .get("text")
                    .and_then(Value::as_str)
                    .map(|s| s.chars().count())
                    .unwrap_or(0);
                format!("speak ({len} chars)")
            }
        }
    }

    /// `#1888`: `speak` writes a file, and the approver's card used to name no path at all.
    fn facts(&self, args: &Value) -> Vec<String> {
        crate::tools::path_facts(&self.root, args.get("path"))
    }

    async fn call(&self, args: Value) -> Result<String, ToolError> {
        // `#1888`: a field read with `as_str()` treated a number or a list as *omitted*, so
        // `{"path": 123}` quietly wrote to a generated name. The shared readers refuse it by type.
        let text = crate::tools::str_arg(&args, "text")?.trim();
        if text.is_empty() {
            return Err(ToolError::InvalidArgs(
                "`text` is required and cannot be empty".into(),
            ));
        }
        let requested_path = crate::tools::opt_str_arg(&args, "path")?
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let voice = crate::tools::opt_str_arg(&args, "voice")?
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let format = infer_format(crate::tools::opt_str_arg(&args, "format")?, requested_path)?;
        if let Some(p) = requested_path {
            // The answer carries the path on a `MEDIA:` line, so a newline in it would forge one.
            if p.contains('\n') || p.contains('\r') {
                return Err(ToolError::InvalidArgs(
                    "`path` must be a single line — a newline in it would break the `MEDIA:` line \
                     the answer carries"
                        .into(),
                ));
            }
        }

        // Check workspace confinement BEFORE calling the TTS endpoint so out-of-workspace writes
        // fail immediately without sending text over the network.
        let (dest, display_path) = match requested_path {
            Some(p) => {
                let confined = crate::tools::confine(&self.root, p)?;
                if confined.is_dir() {
                    return Err(ToolError::Failed(format!(
                        "`{p}` is a directory inside workspace `{}`; pass a file path",
                        self.root.display()
                    )));
                }
                let rel = confined
                    .strip_prefix(&self.root)
                    .unwrap_or(&confined)
                    .display()
                    .to_string();
                (confined, rel)
            }
            None => {
                let suffix = unique_suffix();
                let name = format!("speech-{suffix}.{format}");
                (self.root.join(&name), name)
            }
        };

        // `#1884`: an existing destination used to be refused *after* the synthesis request had
        // transmitted the prompt and downloaded up to 25 MiB. The common case — a model reusing a
        // name — now costs nothing and the endpoint hears nothing.
        self.refuse_existing(&dest, &display_path).await?;

        let audio_bytes = speak_bytes(&self.route, text, voice, &format)
            .await
            .map_err(ToolError::Failed)?;

        // `#1883`: `write_file` and `patch` both take `lock_for_edit(path)` and hold it across the
        // stat-then-rename; `speak` took none, so two calls in one turn both passed the existence
        // check and the second rename silently replaced the first. The lock is taken here, after
        // the request, because holding it across the network call would serialise the endpoint.
        let _edit = crate::tools::lock_for_edit(&dest).await;
        // The first check cannot be trusted by the time the bytes arrive.
        self.refuse_existing(&dest, &display_path).await?;

        let parent = dest
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.root.clone());
        // `#1885`, `#2120`: `confine` ran while the arguments were parsed, and the parent
        // directory is created and the file renamed into place after the network call returns. A
        // symlink swapped into the path during that call — by a concurrent tool call, or by
        // anything else with write access to the workspace — used to be followed *twice*: once by
        // `create_dir_all`, which put the new subdirectories on the far side, and once by the
        // rename. The create now proves the ground it builds on is inside the workspace, and the
        // resolved parent is checked again, under the lock, immediately before the write.
        crate::tools::create_dir_all_confined(&parent, &self.root)
            .await
            .map_err(|e| {
                ToolError::Failed(format!(
                    "cannot create parent directory for `{display_path}`: {e}"
                ))
            })?;
        let resolved_parent = tokio::fs::canonicalize(&parent).await.map_err(|e| {
            ToolError::Failed(format!(
                "cannot resolve parent directory for `{display_path}`: {e}"
            ))
        })?;
        if !resolved_parent.starts_with(&self.root) {
            return Err(ToolError::Failed(format!(
                "`{display_path}` now resolves outside workspace `{}` (its parent is `{}`); \
                 `speak` writes inside the workspace only",
                self.root.display(),
                resolved_parent.display()
            )));
        }
        let landed = match dest.file_name() {
            Some(name) => resolved_parent.join(name),
            None => {
                return Err(ToolError::Failed(format!(
                    "`{display_path}` has no file name to write"
                )))
            }
        };
        let temp = landed.with_extension(format!("part{}", unique_suffix()));
        land_bytes(
            temp,
            landed.clone(),
            audio_bytes.clone(),
            display_path.clone(),
        )
        .await?;

        let duration_label = match duration_seconds(&audio_bytes) {
            Some(secs) => format!("{secs:.1}s"),
            None => "duration unknown".to_string(),
        };
        // Name the container the bytes actually are. The speech endpoint this repository's own
        // route talks to answers WAV whatever `response_format` asked for, so a reply that only
        // echoes the requested extension describes a file that is not on disk (#1071).
        //
        // `#1154`: raw `pcm` has no header for the sniffer to find, so a missing container is the
        // format, not a contradiction of it — the tool used to complain "audio bytes rather than
        // pcm" about exactly the reply `#1087` taught it to accept.
        let container_note = match crate::audio::container_of(&audio_bytes) {
            Some(container) if container_answers_format(container, &format) => {
                format!(", {container}")
            }
            Some(container) => format!(", {container} bytes rather than {format}"),
            None if crate::audio::is_iso_bmff(&audio_bytes) => {
                format!(", MP4 bytes rather than {format}")
            }
            None if format == "pcm" => ", pcm (headerless)".to_string(),
            None => ", audio".to_string(),
        };
        // `#1870`: the answer used to be prose only, and `deliver::files` attaches a file from a
        // `MEDIA:/absolute/path` line alone — which the model could not write, because it was never
        // given an absolute path. Every other media tool appends the same marker; a person asking
        // the agent to say something out loud got text and an unreachable file.
        let absolute = tokio::fs::canonicalize(&landed).await.unwrap_or(landed);
        let abs = absolute.display().to_string();
        if abs.contains('\n') || abs.contains('\r') {
            return Err(ToolError::Failed(format!(
                "`{display_path}` resolved to a path that cannot be written on one `MEDIA:` line"
            )));
        }
        Ok(format!(
            "wrote `{display_path}` ({} bytes, {duration_label}{container_note})\nMEDIA:{abs}",
            audio_bytes.len()
        ))
    }
}

/// A suffix for a generated or temporary name, unique even when the token generator fails
/// (`#1883`: two calls both picked `0001`).
fn unique_suffix() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    match crate::token::random_hex(4) {
        Ok(hex) => hex,
        Err(_) => format!(
            "{:08x}{:04x}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ),
    }
}

/// Write `bytes` to `dest` through `temp`, then rename it into place.
///
/// `#1889`: the create-exclusive write, the rename and the failure cleanup all run inside one
/// `spawn_blocking` closure, as `tools::replace_file` does. `tokio::fs` runs these on the blocking
/// pool, so a cancelled future reached `PartFile::drop` before the queued write ran — the guard
/// found nothing, the blocking thread then created the file, and the workspace kept a `.part<hex>`
/// the tool documents as impossible. `create_new` also means a symlink planted at the temporary path
/// is not followed.
async fn land_bytes(
    temp: PathBuf,
    dest: PathBuf,
    bytes: Vec<u8>,
    display: String,
) -> Result<(), ToolError> {
    use std::io::Write;
    let label = display.clone();
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        let cleanup = |temp: &Path| {
            let _ = std::fs::remove_file(temp);
        };
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .map_err(|e| format!("cannot write `{display}`: {e}"))?;
        if let Err(e) = file.write_all(&bytes) {
            drop(file);
            cleanup(&temp);
            return Err(format!("cannot write `{display}`: {e}"));
        }
        drop(file);
        if let Err(e) = std::fs::rename(&temp, &dest) {
            cleanup(&temp);
            return Err(format!("cannot write `{display}`: {e}"));
        }
        Ok(())
    })
    .await
    .map_err(|e| ToolError::Failed(format!("cannot write `{label}`: {e}")))?
    .map_err(ToolError::Failed)
}

/// Register `transcribe` and/or `speak` when their `[audio]` keys name routes.
/// Empty keys leave the corresponding tool unregistered rather than advertising a broken tool.
pub fn register(
    registry: &mut ToolRegistry,
    cfg: &Config,
    roots: ReadRoots,
    problems: &mut Vec<String>,
) {
    if !cfg.audio.transcribe.trim().is_empty() {
        match AudioRoute::transcribe_from(cfg) {
            Some(route) => registry.register(
                Arc::new(TranscribeTool::new(
                    route,
                    roots.clone(),
                    cfg.audio.max_seconds,
                    cfg.tools.max_output_bytes,
                )),
                // `transcribe` reads a file, so it sits under the policy the model reads with:
                // registering it `Allow` meant `[tools] read_file = "deny"` still let the model
                // read any workspace file through this tool (#780).
                cfg.tools.read_file,
            ),
            None => problems.push(format!(
                "`[audio] transcribe` names `{}`, which is not a declared route",
                cfg.audio.transcribe.trim()
            )),
        }
    }
    if !cfg.audio.speak.trim().is_empty() {
        match AudioRoute::speak_from(cfg) {
            Some(route) => registry.register(
                Arc::new(SpeakTool::new(route, roots.write_root().to_path_buf())),
                // `speak` writes a file, so it sits under the write policy — the same one that
                // guards `write_file` and `patch` (#780).
                cfg.tools.write_file,
            ),
            None => problems.push(format!(
                "`[audio] speak` names `{}`, which is not a declared route",
                cfg.audio.speak.trim()
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::{silent_wav_one_second, silent_wav_seconds, test_m4a_bytes};
    use crate::config::{Policy, ProviderConfig, RouteConfig};
    use crate::tools::{DenyAll, ToolOutcome};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn mock_http(
        status: &'static str,
        content_type: &'static str,
        body: Vec<u8>,
    ) -> (String, tokio::sync::oneshot::Receiver<Vec<u8>>) {
        let server = mock_http_held(status, content_type, body).await;
        // Answer at once, as a real endpoint does: this is the shape every test but `#2120`'s wants.
        let _ = server.release.send(());
        (server.base, server.seen)
    }

    /// The same stand-in endpoint, but it answers only when the test releases it — after the
    /// request has fully arrived, so the test can rearrange the workspace while one call is in
    /// flight. A sleep would prove the same thing less reliably.
    struct Held {
        base: String,
        arrived: tokio::sync::oneshot::Receiver<()>,
        release: tokio::sync::oneshot::Sender<()>,
        seen: tokio::sync::oneshot::Receiver<Vec<u8>>,
    }

    async fn mock_http_held(
        status: &'static str,
        content_type: &'static str,
        body: Vec<u8>,
    ) -> Held {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let (tx, rx) = tokio::sync::oneshot::channel();
        let (arrived_tx, arrived_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let mut content_len: Option<usize> = None;
            let mut header_end: Option<usize> = None;
            loop {
                let n = s.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
                if header_end.is_none() {
                    if let Some(idx) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = Some(idx + 4);
                        let headers = String::from_utf8_lossy(&raw[..idx]);
                        for line in headers.lines() {
                            if let Some((k, v)) = line.split_once(':') {
                                if k.eq_ignore_ascii_case("content-length") {
                                    content_len = v.trim().parse().ok();
                                }
                            }
                        }
                    }
                }
                if let (Some(hend), Some(clen)) = (header_end, content_len) {
                    if raw.len() >= hend + clen {
                        break;
                    }
                }
            }
            let _ = arrived_tx.send(());
            if release_rx.await.is_err() {
                return;
            }
            let head = format!(
                "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            let _ = s.write_all(head.as_bytes()).await;
            let _ = s.write_all(&body).await;
            let _ = tx.send(raw);
        });
        Held {
            base,
            arrived: arrived_rx,
            release: release_tx,
            seen: rx,
        }
    }

    async fn dispatch(tool: Arc<dyn Tool>, name: &str, args: Value) -> ToolOutcome {
        let mut r = ToolRegistry::new(64 * 1024);
        r.register(tool, Policy::Allow);
        r.dispatch(name, &args.to_string(), &DenyAll).await
    }

    #[tokio::test]
    async fn transcribe_uploads_real_wav_and_m4a_multipart_and_labels_file_and_model() {
        let ws = tempfile::tempdir().unwrap();
        let wav_bytes = silent_wav_one_second();
        let m4a_bytes = test_m4a_bytes(3);
        std::fs::write(ws.path().join("note.wav"), &wav_bytes).unwrap();
        std::fs::write(ws.path().join("memo.m4a"), &m4a_bytes).unwrap();

        // 1. WAV
        let (base, req_rx) = mock_http(
            "200 OK",
            "application/json",
            br#"{"text":"meet at three"}"#.to_vec(),
        )
        .await;
        let route = AudioRoute {
            route_name: "aux-audio".into(),
            base_url: base,
            model: "whisper-large-v3".into(),
            api_key: None,
            timeout: Duration::from_secs(5),
        };
        let tool = Arc::new(TranscribeTool::new(
            route,
            ReadRoots::new(ws.path(), []),
            600,
            32 * 1024,
        ));
        let out = dispatch(tool, "transcribe", json!({"path": "note.wav"})).await;
        assert!(!out.is_error, "{}", out.output);
        assert!(
            out.output
                .contains("transcript of note.wav, written by whisper-large-v3"),
            "{}",
            out.output
        );
        assert!(out.output.contains("meet at three"), "{}", out.output);
        assert!(!out.output.to_ascii_lowercase().contains("i heard"));
        let raw = req_rx.await.unwrap();
        let raw_str = String::from_utf8_lossy(&raw);
        assert!(raw_str.contains("filename=\"note.wav\""), "{raw_str}");
        assert!(raw_str.contains("Content-Type: audio/wav"), "{raw_str}");
        assert!(raw
            .windows(wav_bytes.len())
            .any(|w| w == wav_bytes.as_slice()));

        // 2. M4A
        let (base, req_rx) = mock_http(
            "200 OK",
            "application/json",
            br#"{"text":"buy oat milk"}"#.to_vec(),
        )
        .await;
        let route = AudioRoute {
            route_name: "aux-audio".into(),
            base_url: base,
            model: "whisper-large-v3".into(),
            api_key: None,
            timeout: Duration::from_secs(5),
        };
        let tool = Arc::new(TranscribeTool::new(
            route,
            ReadRoots::new(ws.path(), []),
            600,
            32 * 1024,
        ));
        let out = dispatch(tool, "transcribe", json!({"path": "memo.m4a"})).await;
        assert!(!out.is_error, "{}", out.output);
        assert!(
            out.output
                .contains("transcript of memo.m4a, written by whisper-large-v3"),
            "{}",
            out.output
        );
        assert!(out.output.contains("buy oat milk"), "{}", out.output);
        let raw = req_rx.await.unwrap();
        let raw_str = String::from_utf8_lossy(&raw);
        assert!(raw_str.contains("filename=\"memo.m4a\""), "{raw_str}");
        assert!(raw_str.contains("Content-Type: audio/mp4"), "{raw_str}");
        assert!(raw
            .windows(m4a_bytes.len())
            .any(|w| w == m4a_bytes.as_slice()));
    }

    #[tokio::test]
    async fn an_over_cap_file_is_refused_before_any_upload_reaches_the_endpoint() {
        let ws = tempfile::tempdir().unwrap();
        std::fs::write(ws.path().join("long.m4a"), test_m4a_bytes(900)).unwrap();
        std::fs::write(ws.path().join("heavy.wav"), silent_wav_one_second()).unwrap();

        let hits = Arc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let hits_bg = Arc::clone(&hits);
        tokio::spawn(async move {
            while let Ok((_s, _)) = listener.accept().await {
                hits_bg.fetch_add(1, Ordering::SeqCst);
            }
        });

        let route = AudioRoute {
            route_name: "aux-audio".into(),
            base_url: base,
            model: "whisper-1".into(),
            api_key: None,
            timeout: Duration::from_secs(2),
        };

        // Duration over max_seconds refused before upload.
        let tool = Arc::new(TranscribeTool::new(
            route.clone(),
            ReadRoots::new(ws.path(), []),
            600,
            32 * 1024,
        ));
        let out = dispatch(tool, "transcribe", json!({"path": "long.m4a"})).await;
        assert!(out.is_error, "{}", out.output);
        assert!(out.output.contains("max_seconds"), "{}", out.output);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "must not upload over-duration file"
        );

        // Size over byte cap refused before upload.
        let small_cap = Arc::new(
            TranscribeTool::new(route, ReadRoots::new(ws.path(), []), 600, 32 * 1024)
                .with_max_bytes(1024),
        );
        let out = dispatch(small_cap, "transcribe", json!({"path": "heavy.wav"})).await;
        assert!(out.is_error, "{}", out.output);
        assert!(out.output.contains("1024-byte"), "{}", out.output);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "must not upload over-byte-cap file"
        );
    }

    #[tokio::test]
    async fn a_dead_or_hanging_endpoint_is_a_tool_error_naming_url_and_key_within_timeout() {
        let ws = tempfile::tempdir().unwrap();
        std::fs::write(ws.path().join("clip.wav"), silent_wav_one_second()).unwrap();

        // Accept the TCP connection and never reply — verifies timeout fires with no retry storm.
        let hits = Arc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}/v1");
        let hits_bg = Arc::clone(&hits);
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((s, _)) = listener.accept().await {
                hits_bg.fetch_add(1, Ordering::SeqCst);
                held.push(s);
            }
        });

        let route = AudioRoute {
            route_name: "aux-audio".into(),
            base_url: base.clone(),
            model: "whisper-1".into(),
            api_key: None,
            timeout: Duration::from_secs(1),
        };
        let tool = Arc::new(TranscribeTool::new(
            route,
            ReadRoots::new(ws.path(), []),
            600,
            32 * 1024,
        ));
        let started = Instant::now();
        let out = dispatch(tool, "transcribe", json!({"path": "clip.wav"})).await;
        let elapsed = started.elapsed();

        assert!(out.is_error, "{}", out.output);
        assert!(
            out.output.contains("[audio] transcribe"),
            "must name the config key: {}",
            out.output
        );
        assert!(
            out.output.contains(&format!("{base}/audio/transcriptions")),
            "must name the URL: {}",
            out.output
        );
        assert!(
            elapsed < Duration::from_secs(4),
            "must return promptly within timeout, took {elapsed:?}"
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "single attempt only — no retry storm"
        );
    }

    #[tokio::test]
    async fn speak_writes_a_playable_file_inside_the_workspace_and_reports_bytes_and_duration() {
        let ws = tempfile::tempdir().unwrap();
        let wav = silent_wav_seconds(2);
        let (base, req_rx) = mock_http("200 OK", "audio/wav", wav.clone()).await;

        let route = AudioRoute {
            route_name: "tts".into(),
            base_url: base,
            model: "kokoro".into(),
            api_key: None,
            timeout: Duration::from_secs(5),
        };
        let tool = Arc::new(SpeakTool::new(route, ws.path().to_path_buf()));
        let out = dispatch(
            tool,
            "speak",
            json!({"text": "hello world", "path": "out/reply.wav"}),
        )
        .await;
        assert!(!out.is_error, "{}", out.output);
        assert!(out.output.contains("out/reply.wav"), "{}", out.output);
        assert!(
            out.output.contains(&format!("{} bytes", wav.len())),
            "{}",
            out.output
        );
        assert!(out.output.contains("2.0s"), "{}", out.output);

        let written = std::fs::read(ws.path().join("out/reply.wav")).unwrap();
        assert_eq!(written, wav);

        let raw = req_rx.await.unwrap();
        let req_str = String::from_utf8_lossy(&raw);
        assert!(
            req_str.starts_with("POST /v1/audio/speech HTTP/1.1"),
            "{req_str}"
        );
        assert!(req_str.contains("\"model\":\"kokoro\""), "{req_str}");
        assert!(req_str.contains("\"input\":\"hello world\""), "{req_str}");
        assert!(req_str.contains("\"response_format\":\"wav\""), "{req_str}");
    }

    /// `#2120`: `speak` creates the parent directory *after* the synthesis request returns, and the
    /// path was only confined while the arguments were parsed. A directory in that path swapped for
    /// a symlink while the request was in flight used to have the new subdirectories created on the
    /// far side — `create_dir_all` followed the link, and the `canonicalize` that came after it only
    /// reported the escape. The create is refused now, and nothing appears outside the workspace.
    #[cfg(unix)]
    #[tokio::test]
    async fn speak_creates_nothing_under_a_directory_swapped_for_a_symlink_mid_call() {
        let ws = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(ws.path()).unwrap();
        let wav = silent_wav_seconds(1);
        let server = mock_http_held("200 OK", "audio/wav", wav).await;

        let route = AudioRoute {
            route_name: "tts".into(),
            base_url: server.base.clone(),
            model: "kokoro".into(),
            api_key: None,
            timeout: Duration::from_secs(5),
        };
        let tool = Arc::new(SpeakTool::new(route, root.clone()));
        let call = tokio::spawn(async move {
            dispatch(
                tool,
                "speak",
                json!({"text": "hello", "path": "out/deep/reply.wav"}),
            )
            .await
        });
        // The request has arrived; the directory the path is anchored on becomes a link out of the
        // workspace while the call is still waiting for its answer.
        server.arrived.await.unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("out")).unwrap();
        server.release.send(()).unwrap();

        let out = call.await.unwrap();
        assert!(out.is_error, "the write is refused: {}", out.output);
        assert!(
            !outside.path().join("deep").exists(),
            "no directory was created outside the workspace: {:?}",
            outside.path()
        );
        assert!(
            !root.join("out").join("deep").exists(),
            "and none through the link"
        );
    }

    /// `#1370`: a write that fails leaves no `.part<hex>` sibling behind.
    ///
    /// `fs::write` opens the file before it can fail, so the failure path has to clean up or the
    /// workspace keeps a truncated temp file beside an answer that was never written. `/dev/full` is
    /// the one place a real write really does fail after the open has succeeded — `ENOSPC` on
    /// `write`, which is what a full disk does — and a symlink at the temp path is how this test
    /// reaches it: the name is a random `.part<hex>`, so a caller cannot pre-create the file the
    /// tool is about to pick.
    /// `#1889`: the write is `create_new`, so a symlink planted at the temporary path is refused
    /// rather than followed — and it is refused by the same blocking call that owns the cleanup, so
    /// there is no window in which a cancelled future can leave a `.part` behind.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_symlink_at_the_temp_path_is_not_followed_and_nothing_lands() {
        let ws = tempfile::tempdir().unwrap();
        let temp = ws.path().join("reply.partdeadbeef");
        let dest = ws.path().join("reply.wav");
        std::os::unix::fs::symlink("/dev/full", &temp).unwrap();

        let err = land_bytes(
            temp.clone(),
            dest.clone(),
            b"RIFF....WAVE".to_vec(),
            "reply.wav".to_string(),
        )
        .await
        .expect_err("`create_new` refuses a path that already exists, symlink or not");
        assert!(
            err.to_string().contains("cannot write `reply.wav`"),
            "the sentence names the file the caller asked for: {err}"
        );
        assert!(
            std::fs::symlink_metadata(&temp).is_ok(),
            "the caller's symlink was left where it was, unread and unwritten"
        );
        assert!(!dest.exists(), "and nothing was renamed into place");
    }

    /// `#1889`: a rename that fails removes the temporary file inside the same blocking call, so a
    /// failure cannot leave a `.part<hex>` beside the answer.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_rename_removes_the_part_file_in_the_same_blocking_call() {
        use std::os::unix::fs::PermissionsExt;
        let ws = tempfile::tempdir().unwrap();
        let locked = ws.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        let temp = ws.path().join("reply.partdeadbeef");
        let dest = locked.join("reply.wav");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();

        let err = land_bytes(
            temp.clone(),
            dest.clone(),
            b"RIFF....WAVE".to_vec(),
            "reply.wav".to_string(),
        )
        .await
        .expect_err("a read-only directory refuses the rename");
        assert!(
            err.to_string().contains("cannot write `reply.wav`"),
            "{err}"
        );
        assert!(
            std::fs::symlink_metadata(&temp).is_err(),
            "the .part file was removed by the failing call itself"
        );
        assert!(!dest.exists(), "and nothing was renamed into place");

        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[tokio::test]
    async fn speak_refuses_a_path_outside_the_workspace_naming_both_paths() {
        let ws = tempfile::tempdir().unwrap();
        let canon_ws = std::fs::canonicalize(ws.path()).unwrap();
        let outside = tempfile::tempdir().unwrap();
        let escape_abs = outside.path().join("escape.wav");
        let escape_str = escape_abs.display().to_string();

        let route = AudioRoute {
            route_name: "tts".into(),
            base_url: "http://127.0.0.1:9/v1".into(),
            model: "kokoro".into(),
            api_key: None,
            timeout: Duration::from_secs(2),
        };
        let tool = Arc::new(SpeakTool::new(route, ws.path().to_path_buf()));

        for bad in ["../escape.wav", escape_str.as_str()] {
            let out = dispatch(
                Arc::clone(&tool) as Arc<dyn Tool>,
                "speak",
                json!({"text": "nope", "path": bad}),
            )
            .await;
            assert!(out.is_error, "{bad}: {}", out.output);
            assert!(
                out.output.contains(bad),
                "must name requested path `{bad}`: {}",
                out.output
            );
            assert!(
                out.output.contains(&canon_ws.display().to_string()),
                "must name workspace path `{}`: {}",
                canon_ws.display(),
                out.output
            );
        }
        assert!(
            !escape_abs.exists(),
            "must not create file outside workspace"
        );
    }

    #[tokio::test]
    async fn speak_refuses_a_200_ok_html_error_page_instead_of_writing_it_as_audio() {
        let ws = tempfile::tempdir().unwrap();
        let page = b"<!DOCTYPE html><html><body>502 Bad Gateway</body></html>".to_vec();
        let (base, _req_rx) = mock_http("200 OK", "text/html; charset=utf-8", page).await;

        let route = AudioRoute {
            route_name: "tts".into(),
            base_url: base,
            model: "kokoro".into(),
            api_key: None,
            timeout: Duration::from_secs(5),
        };
        let tool = Arc::new(SpeakTool::new(route, ws.path().to_path_buf()));
        let out = dispatch(tool, "speak", json!({"text": "hello world"})).await;

        assert!(
            out.is_error,
            "a success status with an HTML body is not audio: {}",
            out.output
        );
        assert!(out.output.contains("HTML"), "{}", out.output);
        assert!(
            !out.output.contains("wrote"),
            "nothing may be reported as written: {}",
            out.output
        );
        assert_eq!(
            std::fs::read_dir(ws.path()).unwrap().count(),
            0,
            "no file may be left behind"
        );
    }

    #[tokio::test]
    async fn speak_names_the_container_received_when_the_endpoint_ignores_the_requested_format() {
        let ws = tempfile::tempdir().unwrap();
        let wav = silent_wav_seconds(1);
        let (base, _req_rx) = mock_http("200 OK", "audio/wav", wav).await;

        let route = AudioRoute {
            route_name: "tts".into(),
            base_url: base,
            model: "kokoro".into(),
            api_key: None,
            timeout: Duration::from_secs(5),
        };
        let tool = Arc::new(SpeakTool::new(route, ws.path().to_path_buf()));
        let out = dispatch(tool, "speak", json!({"text": "hello", "format": "mp3"})).await;

        assert!(!out.is_error, "{}", out.output);
        assert!(
            out.output.contains("WAV bytes rather than mp3"),
            "the reply must name the container that arrived: {}",
            out.output
        );
    }

    /// `#2223`: `sniff_media` names an Ogg stream `Ogg` while the caller asked for `opus`, so a
    /// valid Ogg Opus reply was reported as ", Ogg bytes rather than opus" — a mismatch sentence
    /// about a file that matched the request.
    #[tokio::test]
    async fn an_ogg_opus_reply_is_not_reported_as_a_mismatch() {
        let ws = tempfile::tempdir().unwrap();
        // One Ogg page (`OggS`, version 0, BOS) whose first packet is an `OpusHead`.
        let mut ogg = b"OggS\0\x02".to_vec();
        ogg.extend_from_slice(&[0u8; 20]);
        ogg.push(1);
        ogg.push(19);
        ogg.extend_from_slice(b"OpusHead\x01\x02\x38\x01\x80\xbb\x00\x00\x00\x00\x00");
        let (base, _req_rx) = mock_http("200 OK", "audio/ogg", ogg).await;

        let route = AudioRoute {
            route_name: "tts".into(),
            base_url: base,
            model: "kokoro".into(),
            api_key: None,
            timeout: Duration::from_secs(5),
        };
        let tool = Arc::new(SpeakTool::new(route, ws.path().to_path_buf()));
        let out = dispatch(tool, "speak", json!({"text": "hello", "format": "opus"})).await;

        assert!(!out.is_error, "{}", out.output);
        assert!(out.output.contains(", Ogg"), "{}", out.output);
        assert!(
            !out.output.contains("rather than"),
            "a valid Ogg Opus reply matches the format that was asked for: {}",
            out.output
        );
    }

    /// `#1154`: a `pcm` reply is headerless by definition, so the sniffer finds nothing — and the
    /// old note read that as a disagreement: "audio bytes rather than pcm" about the one format that
    /// cannot carry a header.
    #[tokio::test]
    async fn a_headerless_pcm_reply_is_reported_as_pcm_not_as_a_contradiction() {
        let ws = tempfile::tempdir().unwrap();
        let pcm: Vec<u8> = (0..2048u32).map(|i| (i % 251) as u8).collect();
        let (base, _req_rx) = mock_http("200 OK", "audio/pcm", pcm).await;

        let route = AudioRoute {
            route_name: "tts".into(),
            base_url: base,
            model: "kokoro".into(),
            api_key: None,
            timeout: Duration::from_secs(5),
        };
        let tool = Arc::new(SpeakTool::new(route, ws.path().to_path_buf()));
        let out = dispatch(tool, "speak", json!({"text": "hello", "format": "pcm"})).await;

        assert!(!out.is_error, "{}", out.output);
        assert!(
            out.output.contains("pcm (headerless)"),
            "the reply must name the format it wrote: {}",
            out.output
        );
        assert!(
            !out.output.contains("rather than"),
            "and must not call the format a mismatch: {}",
            out.output
        );
    }

    #[test]
    fn audio_tools_are_registered_only_when_their_routes_are_configured() {
        let ws = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        let mut registry = ToolRegistry::from_config(&cfg.tools, ws.path().to_path_buf());
        let mut problems = Vec::new();

        register(
            &mut registry,
            &cfg,
            ReadRoots::new(ws.path(), []),
            &mut problems,
        );
        assert!(!registry.names().iter().any(|n| n == "transcribe"));
        assert!(!registry.names().iter().any(|n| n == "speak"));
        assert!(problems.is_empty());

        cfg.provider.route.push(RouteConfig {
            name: "aux-audio".into(),
            max_parallel: None,
            group: None,
            config: ProviderConfig {
                base_url: "http://127.0.0.1:18001/v1".into(),
                model: "whisper-1".into(),
                ..Default::default()
            },
        });
        cfg.provider.route.push(RouteConfig {
            name: "tts".into(),
            max_parallel: None,
            group: None,
            config: ProviderConfig {
                base_url: "http://127.0.0.1:10203/v1".into(),
                model: "kokoro".into(),
                ..Default::default()
            },
        });
        cfg.audio.transcribe = "aux-audio".into();
        cfg.audio.speak = "tts".into();

        register(
            &mut registry,
            &cfg,
            ReadRoots::new(ws.path(), []),
            &mut problems,
        );
        assert!(registry.names().iter().any(|n| n == "transcribe"));
        assert!(registry.names().iter().any(|n| n == "speak"));
        assert!(problems.is_empty());
    }

    // ---- tools-audio audit batch (`#1870`, `#1884`–`#1889`) -----------------------------------

    /// A server that answers nothing and counts connections, so a test can prove a tool did *not*
    /// reach the network (`#1884`, `#1887`).
    async fn counting_http() -> (String, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let seen = hits.clone();
        tokio::spawn(async move {
            loop {
                if listener.accept().await.is_ok() {
                    seen.fetch_add(1, Ordering::SeqCst);
                }
            }
        });
        (base, hits)
    }

    fn route_at(base: String) -> AudioRoute {
        AudioRoute {
            route_name: "tts".into(),
            base_url: base,
            model: "tts-1".into(),
            api_key: None,
            timeout: Duration::from_secs(5),
        }
    }

    /// `#1870`: `deliver::files` attaches a file from a `MEDIA:/absolute/path` line alone, and the
    /// answer used to carry no marker and no absolute path at all.
    #[tokio::test]
    async fn speak_answers_with_a_media_line_naming_an_absolute_path_inside_the_workspace() {
        let ws = tempfile::tempdir().unwrap();
        let (base, _rx) = mock_http("200 OK", "audio/wav", silent_wav_one_second()).await;
        let tool = Arc::new(SpeakTool::new(route_at(base), ws.path().to_path_buf()));

        let out = dispatch(
            tool,
            "speak",
            json!({"text": "hello", "path": "out/reply.wav"}),
        )
        .await;
        assert!(!out.is_error, "{}", out.output);
        let line = out
            .output
            .lines()
            .find(|line| line.starts_with("MEDIA:"))
            .unwrap_or_else(|| panic!("the answer carries no delivery marker: {}", out.output));
        let path = Path::new(line.trim_start_matches("MEDIA:"));
        assert!(path.is_absolute(), "{} is not absolute", path.display());
        assert!(
            path.starts_with(std::fs::canonicalize(ws.path()).unwrap()),
            "{} is outside the workspace",
            path.display()
        );
        assert!(path.exists(), "{} was not written", path.display());
    }

    /// `#1884`: the refusal of an existing destination used to arrive after the synthesis request
    /// had transmitted the prompt.
    #[tokio::test]
    async fn speak_to_an_existing_path_makes_no_request() {
        let ws = tempfile::tempdir().unwrap();
        std::fs::write(ws.path().join("reply.wav"), b"old").unwrap();
        let (base, hits) = counting_http().await;
        let tool = Arc::new(SpeakTool::new(route_at(base), ws.path().to_path_buf()));

        let out = dispatch(
            tool,
            "speak",
            json!({"text": "say this", "path": "reply.wav"}),
        )
        .await;
        assert!(out.is_error, "{}", out.output);
        assert!(out.output.contains("already exists"), "{}", out.output);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "the prompt was sent before the refusal"
        );
    }

    /// `#1886`: an unrecognised extension used to become mp3 silently, and `.m4a` asked the server
    /// for raw ADTS under a name that promises an MP4 container.
    #[tokio::test]
    async fn speak_refuses_an_extension_it_cannot_write_and_no_longer_maps_m4a_to_adts() {
        let ws = tempfile::tempdir().unwrap();
        let tool = Arc::new(SpeakTool::new(
            route_at("http://127.0.0.1:1/v1".into()),
            ws.path().to_path_buf(),
        ));

        let out = dispatch(
            tool.clone(),
            "speak",
            json!({"text": "hello", "path": "reply.txt"}),
        )
        .await;
        assert!(out.is_error, "{}", out.output);
        assert!(
            out.output.contains("`.txt` is not an audio format"),
            "{}",
            out.output
        );

        let out = dispatch(tool, "speak", json!({"text": "hello", "path": "reply.m4a"})).await;
        assert!(out.is_error, "{}", out.output);
        assert!(
            out.output.contains("`.m4a` is not an audio format"),
            "{}",
            out.output
        );
    }

    /// `#1887`: the egress gate was `mime_for`, which falls back to the extension — so a text file
    /// named `.wav` was uploaded to the transcription endpoint.
    #[tokio::test]
    async fn a_text_file_named_wav_is_refused_before_the_request() {
        let ws = tempfile::tempdir().unwrap();
        std::fs::write(ws.path().join("notes.wav"), b"just words, no header").unwrap();
        let (base, hits) = counting_http().await;
        let tool = Arc::new(TranscribeTool::new(
            route_at(base),
            ReadRoots::new(ws.path(), []),
            600,
            32 * 1024,
        ));

        let out = dispatch(tool, "transcribe", json!({"path": "notes.wav"})).await;
        assert!(out.is_error, "{}", out.output);
        assert!(
            out.output.contains("neither an audio header"),
            "{}",
            out.output
        );
        assert_eq!(hits.load(Ordering::SeqCst), 0, "the bytes were sent anyway");
    }

    /// `#1888`: arguments read with `as_str()` treated a wrong type as omitted, and the approver's
    /// card for `speak` named no path at all.
    #[tokio::test]
    async fn speak_refuses_a_non_string_path_and_the_approver_sees_the_file() {
        let ws = tempfile::tempdir().unwrap();
        let tool = Arc::new(SpeakTool::new(
            route_at("http://127.0.0.1:1/v1".into()),
            ws.path().to_path_buf(),
        ));

        let out = dispatch(tool.clone(), "speak", json!({"text": "hello", "path": 123})).await;
        assert!(out.is_error, "{}", out.output);
        assert!(
            out.output.contains("`path` must be a string"),
            "{}",
            out.output
        );

        let facts = tool.facts(&json!({"text": "hello", "path": "out/reply.wav"}));
        assert_eq!(facts.len(), 1, "{facts:?}");
        assert!(facts[0].contains("reply.wav"), "{facts:?}");
    }

    /// `#2845`: `transcribe` read `language` with `and_then(Value::as_str)`, so a wrong-typed one
    /// was silently dropped and the audio went out with no hint. The sibling `speak` above already
    /// refuses these through `opt_str_arg`.
    #[tokio::test]
    async fn transcribe_refuses_a_non_string_language() {
        let ws = tempfile::tempdir().unwrap();
        let route = route_at("http://127.0.0.1:1/v1".into());
        let tool = Arc::new(TranscribeTool::new(
            route,
            ReadRoots::new(ws.path(), []),
            600,
            32 * 1024,
        ));
        for bad in [json!(123), json!(true), json!(["en"])] {
            let out = dispatch(
                tool.clone(),
                "transcribe",
                json!({"path": "memo.wav", "language": bad}),
            )
            .await;
            assert!(out.is_error, "{bad} was accepted: {}", out.output);
            assert!(
                out.output.contains("`language` must be a string"),
                "{bad}: {}",
                out.output
            );
        }
        // A string one still passes the typed reader — this is not a refusal for every call.
        let args = json!({"language": " en "});
        let ok = crate::tools::opt_str_arg(&args, "language").unwrap();
        assert_eq!(ok.map(str::trim), Some("en"));
    }
}
