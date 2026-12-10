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

    async fn call(&self, args: Value) -> Result<String, ToolError> {
        let requested = args
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ToolError::InvalidArgs("`path` is required and cannot be empty".into())
            })?;
        let language = args
            .get("language")
            .and_then(Value::as_str)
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
        let bytes = tokio::fs::read(&resolved)
            .await
            .map_err(|e| ToolError::Failed(format!("cannot read `{requested}`: {e}")))?;
        let filename = resolved
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(requested);
        // `#871`: the tool result is the file's words, but the upload is network egress to a
        // third-party endpoint — and the tool runs under the `read_file` policy, so a
        // prompt-injected model could post `.env` or a key to the transcription route and read it
        // back as a "transcript". Only a file the sniffer or the extension names as audio is sent;
        // `mime_for`'s `application/octet-stream` fallback is exactly the case that must not be.
        let mime = crate::audio::mime_for(filename, &bytes);
        if mime == "application/octet-stream" {
            return Err(ToolError::Failed(format!(
                "`{requested}` is not a recognisable audio file (wav, mp3, m4a, ogg, opus, flac,                  webm): transcribing uploads the bytes to the configured endpoint, so nothing that                  is not audio is sent there"
            )));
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
            "Synthesise speech via route `{}` (model `{}`) and write a playable audio file inside \
             the workspace. Returns the written path, byte size and duration.",
            route.route_name, route.model
        );
        Self {
            route,
            root,
            description,
        }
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
    if let Some(p) = path {
        let ext = Path::new(p)
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase);
        match ext.as_deref() {
            Some("wav") => return Ok("wav".into()),
            Some("mp3") => return Ok("mp3".into()),
            Some("opus" | "ogg") => return Ok("opus".into()),
            Some("flac") => return Ok("flac".into()),
            Some("aac" | "m4a") => return Ok("aac".into()),
            Some("pcm") => return Ok("pcm".into()),
            _ => {}
        }
    }
    Ok("mp3".into())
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

    async fn call(&self, args: Value) -> Result<String, ToolError> {
        let text = args
            .get("text")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ToolError::InvalidArgs("`text` is required and cannot be empty".into())
            })?;
        let requested_path = args
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let voice = args
            .get("voice")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let format = infer_format(args.get("format").and_then(Value::as_str), requested_path)?;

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
                let suffix = crate::token::random_hex(4).unwrap_or_else(|_| "0001".into());
                let name = format!("speech-{suffix}.{format}");
                (self.root.join(&name), name)
            }
        };

        let audio_bytes = speak_bytes(&self.route, text, voice, &format)
            .await
            .map_err(ToolError::Failed)?;

        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(|e| {
                ToolError::Failed(format!(
                    "cannot create parent directory for `{display_path}`: {e}"
                ))
            })?;
        }
        // `#878`: `fs::write` truncated whatever was there — a model-chosen `path` such as
        // `src/main.rs` replaced a source file with synthesised audio, and a failure mid-write left
        // it truncated. An existing file is refused (the guard `write_file` already has), and the
        // bytes land through a temp file and a rename, so a crash leaves the old file whole.
        if tokio::fs::symlink_metadata(&dest).await.is_ok() {
            return Err(ToolError::Failed(format!(
                "`{display_path}` already exists: `speak` does not overwrite a file. Pick another \
                 name, or delete it first"
            )));
        }
        let temp = dest.with_extension(format!(
            "part{}",
            crate::token::random_hex(4).unwrap_or_else(|_| "0001".into())
        ));
        land_bytes(&temp, &dest, &audio_bytes, &display_path).await?;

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
            Some(container) if container.eq_ignore_ascii_case(&format) => format!(", {container}"),
            Some(container) => format!(", {container} bytes rather than {format}"),
            None if format == "pcm" => ", pcm (headerless)".to_string(),
            None => ", audio".to_string(),
        };
        Ok(format!(
            "wrote `{display_path}` ({} bytes, {duration_label}{container_note})",
            audio_bytes.len()
        ))
    }
}

/// Write `bytes` to `dest` through `temp`, then rename it into place.
///
/// `#1370`: every way out of this removes `temp`, and it is a guard's job rather than an error
/// arm's. `fs::write` creates the file *before* it can fail — a full disk leaves a truncated
/// `.part<hex>` beside the answer — and a dropped future never reaches an error arm at all. One
/// rule covers the write error, the rename error and a cancel, which is why the rename arm no
/// longer has a removal of its own.
async fn land_bytes(
    temp: &Path,
    dest: &Path,
    bytes: &[u8],
    display: &str,
) -> Result<(), ToolError> {
    let mut part = PartFile {
        path: temp,
        armed: true,
    };
    tokio::fs::write(temp, bytes)
        .await
        .map_err(|e| ToolError::Failed(format!("cannot write `{display}`: {e}")))?;
    if let Err(e) = tokio::fs::rename(temp, dest).await {
        return Err(ToolError::Failed(format!("cannot write `{display}`: {e}")));
    }
    part.armed = false;
    Ok(())
}

/// A `.part<hex>` sibling that is deleted when dropped, unless the bytes landed.
///
/// The unlink is synchronous because a `Drop` cannot await one: it is a single syscall on a file
/// this task has just written, and the alternative — an async cleanup nobody is guaranteed to
/// reach — is the bug it exists to fix.
struct PartFile<'a> {
    path: &'a Path,
    armed: bool,
}

impl Drop for PartFile<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(self.path);
        }
    }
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
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let (tx, rx) = tokio::sync::oneshot::channel();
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
            let head = format!(
                "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            let _ = s.write_all(head.as_bytes()).await;
            let _ = s.write_all(&body).await;
            let _ = tx.send(raw);
        });
        (base, rx)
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

    /// `#1370`: a write that fails leaves no `.part<hex>` sibling behind.
    ///
    /// `fs::write` opens the file before it can fail, so the failure path has to clean up or the
    /// workspace keeps a truncated temp file beside an answer that was never written. `/dev/full` is
    /// the one place a real write really does fail after the open has succeeded — `ENOSPC` on
    /// `write`, which is what a full disk does — and a symlink at the temp path is how this test
    /// reaches it: the name is a random `.part<hex>`, so a caller cannot pre-create the file the
    /// tool is about to pick.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_write_leaves_no_part_file_behind() {
        let ws = tempfile::tempdir().unwrap();
        let temp = ws.path().join("reply.partdeadbeef");
        let dest = ws.path().join("reply.wav");
        std::os::unix::fs::symlink("/dev/full", &temp).unwrap();

        let err = land_bytes(&temp, &dest, b"RIFF....WAVE", "reply.wav")
            .await
            .expect_err("a write to /dev/full does not land");
        assert!(
            err.to_string().contains("cannot write `reply.wav`"),
            "the sentence names the file the caller asked for: {err}"
        );
        assert!(
            std::fs::symlink_metadata(&temp).is_err(),
            "the .part file is gone, not left in the workspace"
        );
        assert!(!dest.exists(), "and nothing was renamed into place");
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
}
