//! Audio lane: speech-to-text (`/audio/transcriptions`) and text-to-speech (`/audio/speech`)
//! (`#648`).
//!
//! Input enters the turn as a labelled transcript — never as a wire audio part — so every model
//! can read it, the session store persists it verbatim, and the model is told plainly that it is
//! reading a transcript rather than having listened. Output writes a playable audio file inside
//! the workspace and reports bytes and duration.
//!
//! Every call is bounded: file size and duration caps are checked **before** upload, each request
//! runs with a single timeout and no retry storm, and every transcript passes through
//! `redact-secrets` and the output cap.

use crate::config::{find_route, Config, DEFAULT_ROUTE};
use crate::vision::is_local_url;
use serde::Deserialize;
use std::time::Duration;

/// Maximum audio payload size accepted for upload or download (25 MiB, OpenAI Whisper ceiling).
pub const MAX_AUDIO_BYTES: usize = 25 * 1024 * 1024;
/// Maximum input characters accepted by `speak` in one call.
pub const MAX_SPEECH_CHARS: usize = 16_384;
/// Ceiling on the JSON response body returned by `/audio/transcriptions`.
const TRANSCRIPT_READ_CAP: usize = 2 * 1024 * 1024;
/// Default OpenAI-compatible voice sent to `/audio/speech` when the caller omits `voice`.
pub const DEFAULT_VOICE: &str = "alloy";
/// Maximum characters kept in a sanitized audio filename label.
const MAX_FILENAME_CHARS: usize = 100;
/// Ceiling on `clean_filename`'s answer in UTF-8 bytes, below the 255-byte `NAME_MAX` that ext4 and
/// APFS enforce, so a caller that uses the result as a path component never fails at the filesystem
/// (`#1880`).
const MAX_FILENAME_BYTES: usize = 200;

/// Resolved route settings for one audio half (`transcribe` or `speak`).
#[derive(Debug, Clone)]
pub struct AudioRoute {
    pub route_name: String,
    pub base_url: String,
    pub model: String,
    pub api_key: Option<String>,
    pub timeout: Duration,
}

impl AudioRoute {
    /// Resolve `[audio] transcribe` against the routes declared in `cfg`.
    pub fn transcribe_from(cfg: &Config) -> Option<Self> {
        resolve_route(cfg, cfg.audio.transcribe.trim())
    }

    /// Resolve `[audio] speak` against the routes declared in `cfg`.
    pub fn speak_from(cfg: &Config) -> Option<Self> {
        resolve_route(cfg, cfg.audio.speak.trim())
    }

    /// `<base_url>/audio/transcriptions`
    ///
    /// `#1881`: appending to the string is only correct when the base is a bare path. A route may
    /// carry `?token=…` (`redact_url` exists for exactly that), and `…/v1?token=…/audio/x` puts the
    /// whole endpoint in the query value while the path stays `/v1`. The endpoint is joined onto the
    /// parsed path and the query and fragment are kept.
    pub fn transcriptions_url(&self) -> String {
        self.endpoint_url("audio/transcriptions")
    }

    /// `<base_url>/audio/speech`
    pub fn speech_url(&self) -> String {
        self.endpoint_url("audio/speech")
    }

    /// Join `endpoint` onto the base URL's path, keeping its query and fragment.
    fn endpoint_url(&self, endpoint: &str) -> String {
        let base = self.base_url.trim();
        match reqwest::Url::parse(base) {
            Ok(mut url) => {
                let path = format!("{}/{endpoint}", url.path().trim_end_matches('/'));
                url.set_path(&path);
                url.to_string()
            }
            Err(_) => format!("{}/{endpoint}", base.trim_end_matches('/')),
        }
    }
}

/// The endpoint as a failure sentence may print it (`#1702`).
///
/// A `[audio]` route's `base_url` can carry a userinfo (`https://user:pw@gw.internal/v1`) or a
/// secret-named query parameter, and these sentences are read in a terminal, a dashboard pane or a
/// bug report pasted from either. The redactor takes a string, so a sentence is redacted the same
/// way a config printout is: the shape stays, the credential does not.
fn shown_url(url: &str) -> String {
    crate::config::redact_url(url).unwrap_or_else(|| url.to_string())
}

/// reqwest's own message, with any credential in it taken out (`#1700`, `#1702`).
///
/// The endpoint is redacted by the caller, but a transport error carries the URL it failed on in
/// its own sentence — `error sending request for url (…)` — so redacting only the placeholder left
/// the secret one clause later, in the same line.
fn redacted_error(e: &reqwest::Error) -> String {
    let said = e.to_string();
    crate::config::redact_url(&said).unwrap_or(said)
}

fn resolve_route(cfg: &Config, name: &str) -> Option<AudioRoute> {
    if name.is_empty() {
        return None;
    }
    let found = cfg.route_named(name)?;
    Some(AudioRoute {
        route_name: found.name,
        base_url: found
            .config
            .base_url
            .trim()
            .trim_end_matches('/')
            .to_string(),
        model: found.config.model.trim().to_string(),
        api_key: found.config.api_key.filter(|k| !k.trim().is_empty()),
        timeout: Duration::from_secs(found.config.timeout_secs.max(1)),
    })
}

/// One route warning from [`check_routes`], shared by `eclipse config check` and `eclipse doctor`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteWarning {
    pub key: &'static str,
    pub detail: String,
    pub fix: String,
}

/// Hosts that only serve chat/completion APIs and do not serve OpenAI `/audio/*` endpoints.
const CHAT_ONLY_HOSTS: &[&str] = &[
    "api.anthropic.com",
    "openrouter.ai",
    "api.deepseek.com",
    "ollama.com",
    "generativelanguage.googleapis.com",
];

/// Hosts known to serve chat and OpenAI `/audio/*` from the same `/v1` base URL.
const MULTI_ENDPOINT_HOSTS: &[&str] = &["api.openai.com", "api.groq.com"];

/// Inspect `[audio] transcribe` and `[audio] speak` routes for shapes that do not look like
/// audio endpoints (e.g. pointing at a chat endpoint, `[provider] aux`, or `llamacpp`).
pub fn check_routes(cfg: &Config) -> Vec<RouteWarning> {
    let mut warnings = Vec::new();
    let declared = cfg.declared_routes();
    let default_base = cfg.provider.base_url.trim().trim_end_matches('/');
    let aux_name = cfg.provider.aux.as_deref().map(str::trim);
    let aux_base = aux_name.and_then(|name| {
        find_route(&declared, name)
            .map(|r| r.config.base_url.trim().trim_end_matches('/').to_string())
    });

    for (key, route_name, expected_path, wrong_audio_path) in [
        (
            "audio.transcribe",
            cfg.audio.transcribe.trim(),
            "/audio/transcriptions",
            "/audio/speech",
        ),
        (
            "audio.speak",
            cfg.audio.speak.trim(),
            "/audio/speech",
            "/audio/transcriptions",
        ),
    ] {
        if route_name.is_empty() {
            continue;
        }
        // `#1882`: `resolve_route` and `Config::validate_routes` both go through `find_route`, which
        // matches a route's `name` *or* its `label`. This lookup knew about names only, so a lane
        // naming a label found nothing and every warning below was skipped — and `doctor` then
        // printed `ok` for a route pointed at a chat endpoint.
        let Some(route) = find_route(&declared, route_name) else {
            continue;
        };
        let declared_name = route.name.as_str();
        let raw_base = route.config.base_url.trim();
        // `#1788`: every sentence below may be read in a terminal, a dashboard pane or a bug
        // report, and a `base_url` can carry a userinfo or a secret query parameter.
        let shown_base = shown_url(raw_base);
        let trimmed_base = raw_base.trim_end_matches('/');
        let parsed = match reqwest::Url::parse(raw_base) {
            Ok(u) if matches!(u.scheme(), "http" | "https") => u,
            _ => {
                warnings.push(RouteWarning {
                    key,
                    detail: format!(
                        "`[{key}]` route `{route_name}` has `base_url = {shown_base:?}`, which is not an http(s) URL serving `{expected_path}`"
                    ),
                    fix: format!(
                        "set `base_url` on route `{route_name}` to an OpenAI-compatible audio endpoint (e.g. `http://127.0.0.1:18001/v1`)"
                    ),
                });
                continue;
            }
        };

        let path = parsed.path().trim_end_matches('/').to_ascii_lowercase();
        let host = parsed
            .host_str()
            .unwrap_or_default()
            .trim_end_matches('.')
            .to_ascii_lowercase();

        if path.ends_with("/chat/completions")
            || path.ends_with("/completions")
            || path.ends_with("/responses")
            || path.ends_with("/messages")
            || path.ends_with("/api/chat")
            || path.ends_with("/api/generate")
        {
            warnings.push(RouteWarning {
                key,
                detail: format!(
                    "`[{key}]` route `{route_name}` (`{shown_base}`) looks like a chat endpoint, not a base URL serving `{expected_path}`"
                ),
                fix: format!(
                    "point `[{key}]` at a dedicated route whose `base_url` serves `{expected_path}`"
                ),
            });
            continue;
        }

        if path.ends_with(wrong_audio_path) {
            warnings.push(RouteWarning {
                key,
                detail: format!(
                    "`[{key}]` route `{route_name}` (`{shown_base}`) points at `{wrong_audio_path}` instead of a base URL serving `{expected_path}`"
                ),
                fix: format!(
                    "set `base_url` on route `{route_name}` to the prefix up to `/v1` of an endpoint serving `{expected_path}`"
                ),
            });
            continue;
        }

        if path.ends_with(expected_path) {
            warnings.push(RouteWarning {
                key,
                detail: format!(
                    "`[{key}]` route `{route_name}` (`{shown_base}`) already ends with `{expected_path}`; Eclipse appends `{expected_path}` to `base_url`"
                ),
                fix: format!(
                    "strip `{expected_path}` from `base_url` on route `{route_name}` so it ends at the prefix (e.g. `/v1`)"
                ),
            });
            continue;
        }

        if CHAT_ONLY_HOSTS.contains(&host.as_str()) {
            warnings.push(RouteWarning {
                key,
                detail: format!(
                    "`[{key}]` route `{route_name}` (`{shown_base}`) points at `{host}`, which is a chat provider and does not serve `{expected_path}`"
                ),
                fix: format!(
                    "point `[{key}]` at a dedicated route serving `{expected_path}`"
                ),
            });
            continue;
        }

        if route
            .config
            .profile
            .as_deref()
            .is_some_and(|p| p.eq_ignore_ascii_case("llamacpp"))
        {
            warnings.push(RouteWarning {
                key,
                detail: format!(
                    "`[{key}]` route `{route_name}` (`{shown_base}`) uses wire profile `llamacpp`, which is a chat server and does not serve `{expected_path}`"
                ),
                fix: format!(
                    "declare a dedicated audio route for `[{key}]` pointing at an endpoint that serves `{expected_path}`"
                ),
            });
            continue;
        }

        let is_multi_endpoint = MULTI_ENDPOINT_HOSTS.contains(&host.as_str());
        let shares_chat_role = declared_name == DEFAULT_ROUTE
            || aux_name == Some(declared_name)
            || (!is_multi_endpoint
                && is_local_url(raw_base)
                && ((!default_base.is_empty() && trimmed_base == default_base)
                    || aux_base.as_deref() == Some(trimmed_base)));

        if shares_chat_role {
            warnings.push(RouteWarning {
                key,
                detail: format!(
                    "`[{key}]` route `{route_name}` (`{shown_base}`) points at a chat/aux route; an audio endpoint is its own route serving `{expected_path}` (not `[provider]` or `[provider] aux`)"
                ),
                fix: format!(
                    "declare a dedicated `[[provider.route]]` for `[{key}]` whose `base_url` serves `{expected_path}`"
                ),
            });
        }
    }

    warnings
}

/// The result of one transcription request.
#[derive(Debug, Clone, PartialEq)]
pub struct Transcript {
    pub filename: String,
    pub model: String,
    pub text: String,
    pub duration_secs: Option<f64>,
}

/// Clean a filename so it is safe in a single-line transcript label and multipart header.
///
/// `#1880`: `Path::file_name` answers `None` for `.`, `..` and `dir/..`, so the old `unwrap_or(raw)`
/// handed the raw string straight back — traversal survived cleaning. The cap was counted in
/// characters, so a 100-character Cyrillic name could exceed the 255-byte `NAME_MAX`. The last
/// non-empty segment is taken, `.`/`..`/empty answer `audio`, and the cap is applied in bytes on a
/// char boundary, keeping the extension.
pub fn clean_filename(raw: &str) -> String {
    let base = raw
        .rsplit(['/', '\\'])
        .find(|segment| !segment.is_empty())
        .unwrap_or("audio");
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '"' | '\\' | '/' | '\r' | '\n') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return "audio".to_string();
    }
    truncate_filename(trimmed)
}

/// Cap a filename in characters and in UTF-8 bytes without splitting a character, keeping its
/// extension — the extension is split off first so neither cap can eat it (`#1880`).
fn truncate_filename(name: &str) -> String {
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 && name.len() - i <= 16 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    let stem: String = stem.chars().take(MAX_FILENAME_CHARS).collect();
    let budget = MAX_FILENAME_BYTES.saturating_sub(ext.len());
    if stem.len() <= budget {
        return format!("{stem}{ext}");
    }
    let mut end = 0;
    for (i, c) in stem.char_indices() {
        let next = i + c.len_utf8();
        if next > budget {
            break;
        }
        end = next;
    }
    format!("{}{ext}", &stem[..end])
}

/// Format a transcript as a labelled block that enters the turn and is persisted in the session
/// store. Names the file and the model explicitly and never claims the turn model heard the audio.
pub fn transcript_block(filename: &str, model: &str, transcript: &str) -> String {
    let file = clean_filename(filename);
    let who = if model.trim().is_empty() {
        "unknown"
    } else {
        model.trim()
    };
    format!(
        "[transcript of {file}, written by {who} — you did not hear the audio yourself; this is a transcript.]\n\n{transcript}"
    )
}

/// Redact secrets and cap the transcript text to `max_output_bytes`.
pub fn sanitize_transcript(raw: &str, max_output_bytes: usize) -> String {
    let redacted = crate::redact::redact(raw.trim(), &[]).text;
    crate::tools::truncate(redacted, max_output_bytes)
}

/// Guess the audio MIME type from magic bytes first, then filename extension.
///
/// `#1405`: this carries the audio-only table and `sniff_media` carries the containers, and the two
/// had drifted — ADTS AAC (`FF F1` / `FF F9`) was labelled `audio/mpeg`, and RF64/WAVE64 WAV and
/// WebM were recognised only by extension, so an extensionless or data-URL clip of either was
/// refused as "not a recognisable audio file". A container that is *not* audio deliberately keeps
/// falling through to the extension arm: this answer decides egress (`transcribe` sends nothing
/// whose type is `application/octet-stream`), so naming a PNG here would post a screenshot to the
/// endpoint (`#871`).
pub fn mime_for(filename: &str, bytes: &[u8]) -> &'static str {
    match sniff_media(bytes) {
        Some(media) if media.mime.starts_with("audio/") => return media.mime,
        // The sniffer names the container, and the extension arm already called this one audio.
        Some(media) if media.mime == "video/webm" => return "audio/webm",
        _ => {}
    }
    // `ftyp` is audio/mp4 either way here: the brand cannot be trusted to say whether the track is
    // audio, and the caller already chose to upload it (`#1153` reads the brand where it matters,
    // in `sniff_media`).
    if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        return "audio/mp4";
    }
    let ext = std::path::Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("wav") => "audio/wav",
        Some("m4a" | "mp4" | "m4b") => "audio/mp4",
        Some("mp3" | "mpeg" | "mpga") => "audio/mpeg",
        Some("ogg") => "audio/ogg",
        Some("opus") => "audio/opus",
        Some("flac") => "audio/flac",
        Some("webm") => "audio/webm",
        _ => "application/octet-stream",
    }
}

/// The largest number of bytes one second of a compressed speech recording can take: 512 kbit/s,
/// above Opus at 256k and above MP3 at 320k (`#863`, `#1872`). Enforced unconditionally before
/// `duration_seconds` so a spoofed header cannot smuggle a huge compressed file past `max_seconds`.
const BYTES_PER_SECOND_CEILING: u64 = 512_000 / 8;

/// Uncompressed PCM WAV ceiling (`#3201`): 48 kHz × 32-bit × 2 channels = 384,000 B/s. Normal
/// uncompressed PCM WAVs (e.g. 44.1 kHz 16-bit mono = 88,200 B/s, 48 kHz 16-bit stereo =
/// 192,000 B/s, 48 kHz 24-bit stereo = 288,000 B/s) exceed the 512 kbit/s compressed ceiling even
/// when well under `max_seconds`, while forged 25 MiB payloads claiming 1 s under 60 s (`#1872`)
/// are still caught.
const PCM_BYTES_PER_SECOND_CEILING: u64 = 384_000;

fn is_wav_container(bytes: &[u8]) -> bool {
    (bytes.len() >= 12
        && (&bytes[..4] == b"RIFF" || &bytes[..4] == b"RF64")
        && &bytes[8..12] == b"WAVE")
        || (bytes.len() >= 16
            && &bytes[..16] == b"riff\x2e\x91\xcf\x11\xa5\xd6\x28\xdb\x04\xc1\x00\x00")
}

/// Check size and duration caps before uploading any bytes to a transcription endpoint.
pub fn check_upload_caps(
    filename: &str,
    bytes: &[u8],
    max_bytes: usize,
    max_seconds: u64,
) -> Result<Option<f64>, String> {
    let name = clean_filename(filename);
    if bytes.is_empty() {
        return Err(format!(
            "`{name}` is empty (0 bytes) — nothing to transcribe"
        ));
    }
    if bytes.len() > max_bytes {
        return Err(format!(
            "`{name}` is {} bytes, over the {max_bytes}-byte upload limit — trim or split the file before transcribing",
            bytes.len()
        ));
    }
    // `#1872`, `#3201`: size bounds duration from above without trusting the container header.
    // Uncompressed WAV containers use the PCM ceiling so 44.1/48 kHz WAVs under `max_seconds` are
    // not rejected ahead of `duration_seconds`.
    let wav = is_wav_container(bytes);
    let per_sec = if wav {
        PCM_BYTES_PER_SECOND_CEILING
    } else {
        BYTES_PER_SECOND_CEILING
    };
    let ceiling = max_seconds.saturating_mul(per_sec);
    if bytes.len() as u64 > ceiling {
        let advice = if wav {
            "Trim or split it."
        } else {
            "Convert it to WAV or split it."
        };
        return Err(format!(
            "`{name}` is {} bytes — over the size that `[audio] max_seconds` ({max_seconds}s) could \
             hold even at the highest bitrate a recording uses ({ceiling} bytes), so it is refused \
             before upload. {advice}",
            bytes.len()
        ));
    }
    let dur = duration_seconds(bytes);
    if let Some(secs) = dur {
        if secs > max_seconds as f64 {
            return Err(format!(
                "`{name}` is {secs:.1}s long, over `[audio] max_seconds` ({max_seconds}s) — refused before upload"
            ));
        }
    }
    Ok(dur)
}

/// Decode a browser `data:` URL carrying audio bytes (`#648`).
///
/// `#1878`: `MAX_AUDIO_BYTES` used to be consulted only inside `transcribe_bytes`, after the base64
/// had been decoded — the dashboard body cap was the only bound, so ~33 MiB was allocated for a
/// 25 MiB refusal. `max_bytes` is checked against the payload length before any decode.
/// `#1879`: the declared type was accepted whenever it merely started with `audio/`, and was then
/// formatted straight into a `Content-Type:` header — a `\r\n` in it injected header lines into the
/// request to the STT endpoint. Only `audio/[a-z0-9.+-]` is accepted now.
pub fn decode_audio_data_url(
    name: &str,
    url: &str,
    max_bytes: usize,
) -> Result<(String, String, Vec<u8>), String> {
    let clean = clean_filename(name);
    let trimmed = url.trim();
    let Some(rest) = trimmed.strip_prefix("data:") else {
        return Err(format!(
            "{clean}: an audio attachment has to be a base64 data: URL"
        ));
    };
    let Some((meta, payload)) = rest.split_once(',') else {
        return Err(format!("{clean}: that data URL has no body"));
    };
    let mut bits = meta.split(';');
    let declared_mime = bits.next().unwrap_or("").trim().to_ascii_lowercase();
    if !bits.any(|bit| bit.eq_ignore_ascii_case("base64")) {
        return Err(format!("{clean}: only base64 data URLs are accepted"));
    }
    // Three bytes per four base64 characters; the `+ 3` absorbs padding so an honest payload at
    // exactly the limit is not refused.
    if payload.len() / 4 * 3 > max_bytes.saturating_add(3) {
        return Err(format!(
            "{clean}: that audio attachment is about {} bytes, over the {max_bytes}-byte audio limit",
            payload.len() / 4 * 3
        ));
    }
    let decoded = crate::message::decode_base64(payload)
        .ok_or_else(|| format!("{clean}: that data URL is not valid base64"))?;
    if decoded.is_empty() {
        return Err(format!("{clean}: that audio attachment is empty"));
    }
    // The pre-decode estimate is a bound on the allocation, not on the payload: padding and the
    // `+ 3` slack let three bytes past `max_bytes` through, which is what every other caller
    // trusting `max_bytes` would then have to re-check (`#1985`).
    if decoded.len() > max_bytes {
        return Err(format!(
            "{clean}: that audio attachment is {} bytes, over the {max_bytes}-byte audio limit",
            decoded.len()
        ));
    }
    let mime = if declared_mime.starts_with("audio/") {
        if !is_safe_audio_mime(&declared_mime) {
            return Err(format!(
                "{clean}: the declared type carries characters outside `audio/[a-z0-9.+-]`, which a \
                 multipart part header cannot hold — the attachment is refused rather than sanitised"
            ));
        }
        declared_mime
    } else {
        mime_for(&clean, &decoded).to_string()
    };
    Ok((clean, mime, decoded))
}

/// Whether a declared `audio/…` type is safe to place in a multipart part header (`#1879`).
fn is_safe_audio_mime(mime: &str) -> bool {
    match mime.strip_prefix("audio/") {
        Some(rest) if !rest.is_empty() => rest
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '+' | '-')),
        _ => false,
    }
}

/// Build an RFC 7578 `multipart/form-data` body for `/audio/transcriptions`.
pub fn build_transcription_multipart(
    boundary: &str,
    model: &str,
    filename: &str,
    mime: &str,
    bytes: &[u8],
    language: Option<&str>,
) -> Vec<u8> {
    let safe_name = clean_filename(filename);
    let mut body = Vec::with_capacity(bytes.len() + 512);
    if !model.trim().is_empty() {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(b"Content-Disposition: form-data; name=\"model\"\r\n\r\n");
        body.extend_from_slice(model.trim().as_bytes());
        body.extend_from_slice(b"\r\n");
    }
    if let Some(lang) = language.map(str::trim).filter(|s| !s.is_empty()) {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(b"Content-Disposition: form-data; name=\"language\"\r\n\r\n");
        body.extend_from_slice(lang.as_bytes());
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        format!("Content-Disposition: form-data; name=\"file\"; filename=\"{safe_name}\"\r\n")
            .as_bytes(),
    );
    body.extend_from_slice(format!("Content-Type: {mime}\r\n\r\n").as_bytes());
    body.extend_from_slice(bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

#[derive(Debug, Deserialize)]
struct TranscriptionAnswer {
    text: String,
}

/// Upload audio bytes to `<route>/audio/transcriptions` with byte/duration caps checked up front,
/// a single timeout (no retry storm), secret redaction, and output capping.
#[allow(clippy::too_many_arguments)]
pub async fn transcribe_bytes(
    route: &AudioRoute,
    filename: &str,
    bytes: &[u8],
    language: Option<&str>,
    max_bytes: usize,
    max_seconds: u64,
    max_output_bytes: usize,
) -> Result<Transcript, String> {
    let duration_secs = check_upload_caps(filename, bytes, max_bytes, max_seconds)?;
    let mime = mime_for(filename, bytes);
    let raw_text = post_transcription(route, filename, mime, bytes, language, false).await?;
    let clean_text = sanitize_transcript(&raw_text, max_output_bytes);
    if clean_text.trim().is_empty() {
        return Err(format!(
            "`[audio] transcribe` ({}) returned an empty transcript for `{}`",
            shown_url(&route.transcriptions_url()),
            clean_filename(filename)
        ));
    }
    Ok(Transcript {
        filename: clean_filename(filename),
        model: route.model.clone(),
        text: clean_text,
        duration_secs,
    })
}

/// Probe a transcription endpoint with a one-second silent WAV clip (`setup` and `doctor`).
/// Succeeds when the endpoint answers HTTP 2xx with valid JSON containing `"text"` (empty text is
/// expected for silence).
pub async fn probe_transcribe(
    base_url: &str,
    model: &str,
    api_key: Option<&str>,
    timeout: Duration,
) -> Result<String, String> {
    let base = base_url.trim().trim_end_matches('/');
    if base.is_empty() {
        return Err("`[audio] transcribe` base_url is empty".into());
    }
    let parsed = reqwest::Url::parse(base)
        // `#1702`: the probe prints the endpoint too, and a probe is what `setup` and `doctor` run
        // — the one place a wrong `base_url` with a key in it gets pasted into a bug report.
        .map_err(|e| {
            format!(
                "`[audio] transcribe` ({}) is not a valid URL: {e}",
                shown_url(base)
            )
        })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!(
            "`[audio] transcribe` ({}) must be http:// or https://",
            shown_url(base)
        ));
    }
    let route = AudioRoute {
        route_name: "probe".to_string(),
        base_url: base.to_string(),
        model: model.trim().to_string(),
        api_key: api_key.map(str::to_string).filter(|k| !k.trim().is_empty()),
        timeout: timeout.max(Duration::from_secs(1)),
    };
    let clip = silent_wav_one_second();
    post_transcription(&route, "probe.wav", "audio/wav", &clip, None, true).await
}

async fn post_transcription(
    route: &AudioRoute,
    filename: &str,
    mime: &str,
    bytes: &[u8],
    language: Option<&str>,
    allow_empty: bool,
) -> Result<String, String> {
    let url = route.transcriptions_url();
    let shown = shown_url(&url);
    let parsed = reqwest::Url::parse(&url)
        .map_err(|e| format!("`[audio] transcribe` ({shown}) is not a valid URL: {e}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!(
            "`[audio] transcribe` ({shown}) must use http:// or https://"
        ));
    }
    // `#1879`: this used to fall back to the fixed string `boundary0123456789` when `random_hex`
    // failed — with attacker-chosen bytes that makes a forged part reachable. A boundary that cannot
    // be made at random, or that already occurs in the audio, refuses the request instead.
    let boundary = {
        let mut chosen = None;
        for _ in 0..4 {
            let Ok(hex) = crate::token::random_hex(12) else {
                continue;
            };
            let candidate = format!("eclipse-audio-{hex}");
            if !bytes
                .windows(candidate.len())
                .any(|window| window == candidate.as_bytes())
            {
                chosen = Some(candidate);
                break;
            }
        }
        match chosen {
            Some(b) => b,
            None => {
                return Err(format!(
                    "`[audio] transcribe` ({shown}) could not build a multipart boundary that is absent \
                     from the audio bytes, so nothing was uploaded"
                ));
            }
        }
    };
    let body =
        build_transcription_multipart(&boundary, &route.model, filename, mime, bytes, language);

    // Single attempt, bounded timeout, no redirects, no retry storm.
    let client = reqwest::Client::builder()
        .timeout(route.timeout)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| format!("`[audio] transcribe` ({shown}) client error: {e}"))?;

    let mut req = client
        .post(parsed)
        .header(
            reqwest::header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .header(reqwest::header::ACCEPT, "application/json")
        .body(body);
    if let Some(key) = &route.api_key {
        req = req.bearer_auth(key);
    }

    let mut resp = req
        .send()
        .await
        .map_err(|e| unreachable_error("transcribe", &shown, route.timeout, &e))?;
    let status = resp.status();
    let mut raw_body = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| {
        format!(
            "`[audio] transcribe` ({shown}) cut the response mid-transfer: {}",
            redacted_error(&e)
        )
    })? {
        raw_body.extend_from_slice(&chunk);
        if raw_body.len() > TRANSCRIPT_READ_CAP {
            return Err(format!(
                "`[audio] transcribe` ({shown}) returned more than {TRANSCRIPT_READ_CAP} bytes"
            ));
        }
    }
    if !status.is_success() {
        let snippet: String = String::from_utf8_lossy(&raw_body)
            .chars()
            .take(240)
            .collect();
        let snippet = crate::redact::redact(snippet.trim(), &[]).text;
        return Err(if snippet.is_empty() {
            format!("`[audio] transcribe` ({shown}) answered {status}")
        } else {
            format!("`[audio] transcribe` ({shown}) answered {status}: {snippet}")
        });
    }
    let answer: TranscriptionAnswer = serde_json::from_slice(&raw_body).map_err(|e| {
        format!(
            "`[audio] transcribe` ({shown}) answered {status}, but not JSON with a `text` field: {e}"
        )
    })?;
    if !allow_empty && answer.text.trim().is_empty() {
        return Err(format!(
            "`[audio] transcribe` ({}) returned an empty transcript for `{}`",
            shown_url(&route.transcriptions_url()),
            clean_filename(filename)
        ));
    }
    Ok(answer.text)
}

/// What a first chunk of bytes actually is, when the bytes say so: the name to print and the type
/// a browser has to be told.
pub struct Container {
    /// What the bytes are, in the words a tool says them in.
    pub name: &'static str,
    /// The `Content-Type` for the same bytes.
    pub mime: &'static str,
}

/// The 16-byte GUID a WAVE64 file starts with: `riff` and the rest of the Wave64 GUID. The container
/// is RIFF-shaped, but the magic is a GUID rather than the four letters `RIFF` (`#1153`).
const WAVE64_GUID: [u8; 16] = [
    0x72, 0x69, 0x66, 0x66, 0x2E, 0x91, 0xCF, 0x11, 0xA5, 0xD6, 0x28, 0xDB, 0x04, 0xC1, 0x00, 0x00,
];

/// The MPEG audio frame-header validation `mp3_duration` uses (`#1877`).
///
/// Eleven set bits is only the sync; the version, layer, bitrate and sample-rate fields have to be
/// legal too. Layer III only, which is what an `.mp3` is — `FF FE` (a UTF-16LE text file's BOM) has
/// layer bits `11` and is refused.
fn is_mpeg_layer3_frame(bytes: &[u8], pos: usize) -> bool {
    if pos + 4 > bytes.len() || bytes[pos] != 0xFF || (bytes[pos + 1] & 0xE0) != 0xE0 {
        return false;
    }
    let ver_bits = (bytes[pos + 1] >> 3) & 0x03;
    let layer_bits = (bytes[pos + 1] >> 1) & 0x03;
    let bitrate_idx = (bytes[pos + 2] >> 4) & 0x0F;
    let sr_idx = (bytes[pos + 2] >> 2) & 0x03;
    ver_bits != 1 && layer_bits == 1 && bitrate_idx != 0 && bitrate_idx != 15 && sr_idx != 3
}

/// Where the first MPEG Layer III frame is, within the 4 KiB `mp3_duration` also scans (`#1986`).
///
/// An MP3 reply need not open with an `ID3` tag or a frame sync: padding before the first sync is
/// legal, and `sniff_media` only looked at byte 0, so a reply a player plays was refused as "not
/// audio". A lone sync proves nothing — a picture or a text body is full of `FF` bytes — so the
/// frame is only believed when the next one starts exactly one frame length later.
fn mpeg_stream_in(bytes: &[u8]) -> Option<usize> {
    let end = bytes.len().min(4096);
    for at in 0..end.saturating_sub(3) {
        let Some(len) = mpeg_layer3_frame_len(bytes, at) else {
            continue;
        };
        if at + len + 4 <= bytes.len() && is_mpeg_layer3_frame(bytes, at + len) {
            return Some(at);
        }
    }
    None
}

/// The size in bytes of the MPEG Layer III frame at `pos`, when one starts there (`#1986`).
fn mpeg_layer3_frame_len(bytes: &[u8], pos: usize) -> Option<usize> {
    if !is_mpeg_layer3_frame(bytes, pos) {
        return None;
    }
    // Layer III bitrate tables (kbps) for MPEG1 vs MPEG2/2.5 — the same ones `mp3_duration` reads.
    const BITRATES_V1: [u32; 15] = [
        0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
    ];
    const BITRATES_V2: [u32; 15] = [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];
    let ver_bits = (bytes[pos + 1] >> 3) & 0x03;
    let bitrate_idx = ((bytes[pos + 2] >> 4) & 0x0F) as usize;
    let sr_idx = ((bytes[pos + 2] >> 2) & 0x03) as usize;
    let (bitrate_kbps, sample_rate) = match ver_bits {
        3 => (
            BITRATES_V1[bitrate_idx],
            [44_100u32, 48_000, 32_000][sr_idx],
        ),
        2 => (
            BITRATES_V2[bitrate_idx],
            [22_050u32, 24_000, 16_000][sr_idx],
        ),
        _ => (BITRATES_V2[bitrate_idx], [11_025u32, 12_000, 8_000][sr_idx]),
    };
    let padding = usize::from((bytes[pos + 2] >> 1) & 0x01);
    let coeff = if ver_bits == 3 { 144 } else { 72 };
    Some((coeff * bitrate_kbps as usize * 1000) / sample_rate as usize + padding)
}

/// The boxes between `start` and `end`, as `(kind offset, content start, box end)` (`#1877`).
///
/// Bounded at 512 boxes so a crafted chain of 8-byte headers cannot make the walk quadratic, and
/// an extended length is clamped rather than converted, so a huge `mdat` does not abort it.
fn child_boxes(bytes: &[u8], start: usize, end: usize) -> Vec<(usize, usize, usize)> {
    let end = end.min(bytes.len());
    let mut out = Vec::new();
    let mut pos = start;
    while pos + 8 <= end && out.len() < 512 {
        let raw = u32::from_be_bytes(bytes[pos..pos + 4].try_into().unwrap_or([0; 4]));
        let (header_len, box_len) = match raw {
            0 => (8usize, end.saturating_sub(pos)),
            1 => {
                if pos + 16 > end {
                    break;
                }
                let ext = u64::from_be_bytes(bytes[pos + 8..pos + 16].try_into().unwrap_or([0; 8]));
                (16usize, usize::try_from(ext).unwrap_or(usize::MAX))
            }
            n => (8usize, n as usize),
        };
        if box_len < header_len {
            break;
        }
        let box_end = pos.saturating_add(box_len).min(end);
        out.push((pos + 4, pos + header_len, box_end));
        pos = box_end;
    }
    out
}

/// Whether the MP4 `moov` in these bytes declares a video track (`#1877`), or `None` when no `moov`
/// is present at all — a caller holding only a head then falls back to the name.
fn mp4_has_video_track(bytes: &[u8]) -> Option<bool> {
    let mut seen_moov = false;
    let mut has_video = false;
    for (kind, moov_start, moov_end) in child_boxes(bytes, 0, bytes.len()) {
        if &bytes[kind..kind + 4] != b"moov" {
            continue;
        }
        seen_moov = true;
        for (trak_kind, trak_start, trak_end) in child_boxes(bytes, moov_start, moov_end) {
            if &bytes[trak_kind..trak_kind + 4] != b"trak" {
                continue;
            }
            for (mdia_kind, mdia_start, mdia_end) in child_boxes(bytes, trak_start, trak_end) {
                if &bytes[mdia_kind..mdia_kind + 4] != b"mdia" {
                    continue;
                }
                for (hdlr_kind, hdlr_start, hdlr_end) in child_boxes(bytes, mdia_start, mdia_end) {
                    if &bytes[hdlr_kind..hdlr_kind + 4] != b"hdlr" || hdlr_start + 12 > hdlr_end {
                        continue;
                    }
                    if &bytes[hdlr_start + 8..hdlr_start + 12] == b"vide" {
                        has_video = true;
                    }
                }
            }
        }
    }
    seen_moov.then_some(has_video)
}

/// The media the first bytes actually are, when they say so.
///
/// A TTS route behind a proxy can answer `200 OK` with an HTML error page, and the old check —
/// success status plus a non-empty body — wrote that page to `speech-ab12.mp3` and reported it as
/// audio; the player was the first thing to notice (#1071).
///
/// `#1087`: this is the only table. `eclipse-web::fs::sniff_media` carried a second copy that knew
/// WebM while this one did not, and both called an ADTS AAC stream `MP3` — the drift a copied table
/// gets inside one release. The web crate now reads this one, so there is nothing left to drift.
pub fn sniff_media(bytes: &[u8]) -> Option<Container> {
    fn of(name: &'static str, mime: &'static str) -> Option<Container> {
        Some(Container { name, mime })
    }
    if bytes.len() > 11 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        return of("WAV", "audio/wav");
    }
    // `#1153`: `RF64` is WAV for files past 4 GB — `RIFF` with the size fields replaced by a `ds64`
    // chunk — and WAVE64 is the same container behind a GUID. Neither had an arm, so a legitimate
    // WAV was refused as "no RIFF/WAVE … header in the body".
    if bytes.len() > 11 && &bytes[0..4] == b"RF64" && &bytes[8..12] == b"WAVE" {
        return of("WAV", "audio/wav");
    }
    if bytes.starts_with(&WAVE64_GUID) {
        return of("WAV", "audio/wav");
    }
    // A real MPEG frame sync is eleven set bits, not a bare `FF`: a JPEG starts `FF D8 FF` and
    // would otherwise pass as audio, which is the bug `sniff_media` already paid for (#1040).
    if bytes.starts_with(b"ID3") {
        return of("MP3", "audio/mpeg");
    }
    if bytes.len() >= 2 && bytes[0] == 0xFF {
        // `#1087`: ADTS AAC shares the twelve-bit sync and has a zero layer field, so `FF F1` and
        // `FF F9` matched the MPEG arm and an `.aac` reply was reported as `MP3`.
        if bytes[1] & 0xF6 == 0xF0 {
            return of("AAC", "audio/aac");
        }
        // `#1877`: this arm matched the first byte's top three bits only, so `FF FE` — the UTF-16LE
        // BOM that opens a text file — was `audio/mpeg`, and web's `fs.rs` serves every workspace
        // file through this sniffer. The MPEG header validation is the one `mp3_duration` uses.
        if is_mpeg_layer3_frame(bytes, 0) {
            return of("MP3", "audio/mpeg");
        }
    }
    if bytes.starts_with(b"OggS") {
        return of("Ogg", "audio/ogg");
    }
    if bytes.starts_with(b"fLaC") {
        return of("FLAC", "audio/flac");
    }
    if bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return of("WebM", "video/webm");
    }
    if bytes.len() > 11 && &bytes[4..8] == b"ftyp" {
        let brand = &bytes[8..12];
        // `#1153`: `M4B ` is an audiobook — an MP4 container of audio — and it was falling through
        // to `video/mp4`, which is the same class of mistake `#1040` was: a type a player refuses.
        if brand.starts_with(b"M4A") || brand.starts_with(b"M4B") {
            return of("M4A", "audio/mp4");
        }
        if brand.starts_with(b"M4V") {
            return of("MP4", "video/mp4");
        }
        // `#1877`: the brand alone cannot say whether an `isom`/`mp42` file is audio, so a perfectly
        // ordinary phone `.m4a` was `video/mp4` and Telegram sent it as a document. When a `moov` is
        // in these bytes the track says so; a head with no `moov` answers `None` and the caller's
        // name-based fallback decides.
        match mp4_has_video_track(bytes) {
            Some(false) => return of("M4A", "audio/mp4"),
            None if bytes.len() < 8192 => return None,
            _ => return of("MP4", "video/mp4"),
        }
    }
    if bytes.starts_with(b"\x89PNG") {
        return of("PNG", "image/png");
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return of("JPEG", "image/jpeg");
    }
    if bytes.starts_with(b"GIF8") {
        return of("GIF", "image/gif");
    }
    // `#1986`: an MP3 need not carry an `ID3` tag and its first frame need not start at byte 0 —
    // leading padding before the sync is legal, and `mp3_duration` has always scanned 4 KiB for it.
    // The scan runs last because it is the one check that does not read a magic at offset 0, and a
    // picture body is full of `FF` bytes: only a pair of consecutive frames is believed.
    if mpeg_stream_in(bytes).is_some() {
        return of("MP3", "audio/mpeg");
    }
    None
}

/// Whether `bytes` opens with an ISO Base Media File Format (`ftyp`) box (`#3203`).
///
/// Distinguishes a short `isom`/`mp42` clip whose `moov` box is absent from truly headerless bytes
/// (so `transcribe` does not reject it as non-audio and `speak_audio` does not mislabel it as raw
/// PCM).
pub(crate) fn is_iso_bmff(bytes: &[u8]) -> bool {
    bytes.len() > 11 && &bytes[4..8] == b"ftyp"
}

/// The container name alone, for the tool that reports what it wrote.
pub(crate) fn container_of(bytes: &[u8]) -> Option<&'static str> {
    sniff_media(bytes).map(|media| media.name)
}

/// What one speech route answered: the audio bytes and the media type its `Content-Type` header
/// named (`audio/wav`, `audio/mpeg`, …), lowercased and stripped of parameters.
///
/// An empty `content_type` means the route named no type at all. The bytes have already been
/// sniffed (a 200 that is an HTML page or a picture is refused), so the caller can fall back to
/// the container the bytes really are when the header says nothing useful.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpokenAudio {
    pub bytes: Vec<u8>,
    pub content_type: String,
}

/// Synthesise speech by posting JSON to `<route>/audio/speech` and returning raw audio bytes.
///
/// The `speak` tool writes its own file and needs only the bytes. A caller that serves them on —
/// the dashboard's `POST /api/speak` — needs the media type the route answered with as well, and
/// that is [`speak_audio`].
pub async fn speak_bytes(
    route: &AudioRoute,
    text: &str,
    voice: Option<&str>,
    response_format: &str,
) -> Result<Vec<u8>, String> {
    speak_audio(route, text, voice, response_format)
        .await
        .map(|spoken| spoken.bytes)
}

/// Synthesise speech by posting JSON to `<route>/audio/speech`, keeping the media type the route
/// answered with beside the bytes.
pub async fn speak_audio(
    route: &AudioRoute,
    text: &str,
    voice: Option<&str>,
    response_format: &str,
) -> Result<SpokenAudio, String> {
    let input = text.trim();
    if input.is_empty() {
        return Err("`text` is required and cannot be empty".into());
    }
    let chars = input.chars().count();
    if chars > MAX_SPEECH_CHARS {
        return Err(format!(
            "`text` is {chars} characters, over the {MAX_SPEECH_CHARS}-character limit for one `speak` call"
        ));
    }
    let url = route.speech_url();
    let shown = shown_url(&url);
    let parsed = reqwest::Url::parse(&url)
        .map_err(|e| format!("`[audio] speak` ({shown}) is not a valid URL: {e}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!(
            "`[audio] speak` ({shown}) must use http:// or https://"
        ));
    }
    let chosen_voice = voice
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or(DEFAULT_VOICE);
    // `#1406`: the format arrives from a tool argument, a config line and a caller alike, so it is
    // compared — and sent — in one case with the padding removed. `"PCM"` used to skip the
    // headerless branch and be refused as "not audio" even when the bytes were exactly what it
    // asked for.
    let declared = response_format.trim().to_ascii_lowercase();
    let payload = serde_json::json!({
        "model": route.model,
        "input": input,
        "voice": chosen_voice,
        "response_format": declared,
    });

    // Single attempt, bounded timeout, no redirects, no retry storm.
    let client = reqwest::Client::builder()
        .timeout(route.timeout)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| format!("`[audio] speak` ({shown}) client error: {e}"))?;

    let mut req = client.post(parsed).json(&payload);
    if let Some(key) = &route.api_key {
        req = req.bearer_auth(key);
    }

    let mut resp = req
        .send()
        .await
        .map_err(|e| unreachable_error("speak", &shown, route.timeout, &e))?;
    let status = resp.status();
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let mut audio = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        // `#1788`: reqwest prints the URL it failed on, credentials included.
        .map_err(|e| {
            format!(
                "`[audio] speak` ({shown}) cut the audio stream: {}",
                redacted_error(&e)
            )
        })?
    {
        audio.extend_from_slice(&chunk);
        if audio.len() > MAX_AUDIO_BYTES {
            return Err(format!(
                "`[audio] speak` ({shown}) returned more than {MAX_AUDIO_BYTES} bytes"
            ));
        }
    }
    if !status.is_success() {
        let snippet: String = String::from_utf8_lossy(&audio).chars().take(240).collect();
        let snippet = crate::redact::redact(snippet.trim(), &[]).text;
        return Err(if snippet.is_empty() {
            format!("`[audio] speak` ({shown}) answered {status}")
        } else {
            format!("`[audio] speak` ({shown}) answered {status}: {snippet}")
        });
    }
    if audio.is_empty() {
        return Err(format!(
            "`[audio] speak` ({shown}) returned 0 bytes of audio"
        ));
    }
    // A 200 is the endpoint's claim, and a claim is not the file. Sniff the bytes before anything
    // is written and say what actually came back, so the failure names the route's real fault.
    // `#1087`: raw PCM has no header to sniff, and `format` offers it — so the declared format is
    // the only evidence there is, and refusing the body rejected a reply the caller asked for.
    // `#1406`: that exemption is for *headerless audio*, not for any body — a 200 carrying an HTML
    // error page or a JSON message is the endpoint talking, in every format including `pcm`.
    // `#1547`: and a container only vouches for audio when it *is* one. `sniff_media`'s table knows
    // PNG, JPEG, GIF and MP4 as well, so "a header was recognised" stood in for "this is audio" and
    // a proxy that answered with a screenshot had it written out as speech. The line `mime_for`
    // already draws is the same one: an `audio/*` container, or WebM, which is what a recorder
    // produces — and a body whose header names a container is not headerless, so the declared
    // format cannot excuse it either.
    let sniffed = sniff_media(&audio);
    let spoken = sniffed
        .as_ref()
        .is_some_and(|media| media.mime.starts_with("audio/") || media.mime == "video/webm");
    if !spoken {
        let named = sniffed.as_ref().map(|media| media.name);
        let head: String = String::from_utf8_lossy(&audio[..audio.len().min(200)])
            .chars()
            .take(160)
            .collect();
        let head = crate::redact::redact(head.trim(), &[]).text;
        if named.is_some() || declared != "pcm" || looks_like_text(&head, &content_type) {
            let (what, hint) = if let Some(name) = named {
                (
                    format!("a {name} file"),
                    "the endpoint, or a proxy in front of it, served a picture or a video where \
                     speech was asked for",
                )
            } else if head.starts_with('<') || content_type.contains("html") {
                (
                    "an HTML page".to_string(),
                    "the endpoint, or a proxy in front of it, is answering with an error page",
                )
            } else if head.starts_with('{')
                || head.starts_with('[')
                || content_type.contains("json")
            {
                (
                    "JSON".to_string(),
                    "the endpoint answered with a structured message instead of audio",
                )
            } else if content_type.starts_with("text/") {
                (
                    "a text body".to_string(),
                    "the endpoint answered with text instead of audio",
                )
            } else {
                (
                    "not audio".to_string(),
                    "no RIFF/WAVE, ID3 or MPEG, ADTS AAC, OggS, fLaC, WebM or ftyp header in the \
                     body",
                )
            };
            let content_type = if content_type.is_empty() {
                "no content-type".to_string()
            } else {
                format!("content-type {content_type}")
            };
            return Err(format!(
                "`[audio] speak` ({shown}) answered {status} with {} bytes of {what}, not audio: \
                 {hint} ({content_type}, first bytes {head:?}); nothing was written",
                audio.len()
            ));
        }
    }
    // The header may carry parameters (`audio/wav; rate=24000`); the media type alone is what a
    // response names.
    let content_type = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    Ok(SpokenAudio {
        bytes: audio,
        content_type,
    })
}

/// Does a headerless 200 look like the endpoint answering with words rather than samples?
///
/// The only thing a raw PCM reply cannot tell you is whether it is audio at all, so the shape of
/// the body and the content-type are the evidence: a page, a JSON message, or text is the failure
/// being reported as a success (`#1406`).
fn looks_like_text(head: &str, content_type: &str) -> bool {
    head.starts_with('<')
        || head.starts_with('{')
        || head.starts_with('[')
        || content_type.contains("html")
        || content_type.contains("json")
        || content_type.starts_with("text/")
}

/// Generate a valid 1-second silent PCM WAV clip (16 kHz, 16-bit mono, 32,044 bytes).
/// Used by `eclipse setup` and `eclipse doctor` to probe `/audio/transcriptions`.
pub fn silent_wav_one_second() -> Vec<u8> {
    wav(1)
}

/// Longer clips are a fixture, not a product: nothing asks the endpoint for more than a second, and
/// a public function with no caller outside the tests is surface nobody can use (#772).
#[cfg(test)]
pub fn silent_wav_seconds(seconds: u32) -> Vec<u8> {
    wav(seconds)
}

/// Generate a valid silent PCM WAV clip of `seconds` duration (16 kHz, 16-bit mono).
fn wav(seconds: u32) -> Vec<u8> {
    let sample_rate: u32 = 16_000;
    let channels: u16 = 1;
    let bits_per_sample: u16 = 16;
    let byte_rate: u32 = sample_rate * u32::from(channels) * u32::from(bits_per_sample / 8);
    let block_align: u16 = channels * (bits_per_sample / 8);
    let data_bytes: u32 = byte_rate.saturating_mul(seconds);
    let riff_size: u32 = 36u32.saturating_add(data_bytes);

    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // PCM fmt chunk size
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM format
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits_per_sample.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    out.resize(44 + data_bytes as usize, 0);
    out
}

/// Parse audio duration in seconds from container headers without external dependencies.
/// Supports WAV, M4A/MP4 (`moov`/`mvhd`), FLAC (`STREAMINFO`), OGG (Opus/Vorbis), and MP3.
pub fn duration_seconds(bytes: &[u8]) -> Option<f64> {
    wav_duration(bytes)
        .or_else(|| mp4_duration(bytes))
        .or_else(|| flac_duration(bytes))
        .or_else(|| ogg_duration(bytes))
        .or_else(|| mp3_duration(bytes))
}

fn wav_duration(bytes: &[u8]) -> Option<f64> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return None;
    }
    let mut pos = 12usize;
    let mut byte_rate: Option<u32> = None;
    let mut data_size: Option<u32> = None;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().ok()?);
        let payload_start = pos + 8;
        let payload_end = payload_start.saturating_add(size as usize);
        // `#1876`: the bounds check used to be against the whole buffer rather than the chunk, so a
        // `fmt ` chunk declaring `size = 4` read the next chunk's bytes as sample rate and byte rate.
        if id == b"fmt " && size >= 16 && payload_end <= bytes.len() {
            let audio_format =
                u16::from_le_bytes(bytes[payload_start..payload_start + 2].try_into().ok()?);
            let channels = u16::from_le_bytes(
                bytes[payload_start + 2..payload_start + 4]
                    .try_into()
                    .ok()?,
            );
            let sample_rate = u32::from_le_bytes(
                bytes[payload_start + 4..payload_start + 8]
                    .try_into()
                    .ok()?,
            );
            let br = u32::from_le_bytes(
                bytes[payload_start + 8..payload_start + 12]
                    .try_into()
                    .ok()?,
            );
            let bps = u16::from_le_bytes(
                bytes[payload_start + 14..payload_start + 16]
                    .try_into()
                    .ok()?,
            );
            let computed = sample_rate
                .saturating_mul(u32::from(channels))
                .saturating_mul(u32::from(bps / 8));
            // `#1876`: for PCM the byte rate is arithmetic, not a claim — `sample_rate × channels ×
            // bps/8` is what the file must contain. Trusting the field where arithmetic is available
            // made the one container whose length can be computed honestly the easiest to forge (a
            // header claiming `byte_rate = u32::MAX` divided 25 MiB down to milliseconds). Compressed
            // WAV (`audio_format != 1`) keeps the field, because the arithmetic does not apply.
            byte_rate = Some(if audio_format == 1 && computed > 0 {
                computed
            } else if br > 0 {
                br
            } else {
                computed
            });
        } else if id == b"data" {
            // Allow truncated streaming/test buffers where the header declares a data size — but
            // believe the bytes that are actually here. A live recorder writes `0xFFFFFFFF` (or 0)
            // into that field, and trusting it made a ten-second clip 24,300 seconds long and over
            // any limit (`#769`).
            let present = bytes.len().saturating_sub(payload_start) as u32;
            data_size = Some(if size == 0 || size > present {
                present
            } else {
                size
            });
        }
        // Chunks are word-aligned (padded to even size).
        let step = (size as usize).saturating_add(size as usize & 1);
        pos = payload_start.checked_add(step)?;
        if payload_end > bytes.len() && id == b"data" {
            break;
        }
    }
    let br = byte_rate.filter(|&r| r > 0)?;
    let ds = data_size?;
    Some(f64::from(ds) / f64::from(br))
}

/// A real file has `moov` once, at the top level; nested `moov` boxes are only ever crafted. The
/// recursion is capped so that a chain of 8-byte `moov` headers cannot walk the stack off its end
/// (#763).
const MAX_MOOV_DEPTH: usize = 8;

fn mp4_duration(bytes: &[u8]) -> Option<f64> {
    if bytes.len() < 12 || &bytes[4..8] != b"ftyp" {
        return None;
    }
    find_mvhd_duration(bytes, 0, bytes.len(), 0)
}

fn find_mvhd_duration(bytes: &[u8], start: usize, end: usize, depth: usize) -> Option<f64> {
    // `moov` with size 0 means "to the end", so each level of a crafted chain costs 8 bytes and a
    // 25 MiB upload is thousands of levels deep. A real file never nests at all (#763).
    if depth > MAX_MOOV_DEPTH {
        return None;
    }
    let mut pos = start;
    while pos + 8 <= end {
        let raw_size = u32::from_be_bytes(bytes[pos..pos + 4].try_into().ok()?);
        let kind = &bytes[pos + 4..pos + 8];
        let (header_len, box_len) = match raw_size {
            0 => (8usize, end.saturating_sub(pos)),
            1 => {
                if pos + 16 > end {
                    return None;
                }
                let ext = u64::from_be_bytes(bytes[pos + 8..pos + 16].try_into().ok()?);
                // `#1873`: clamp rather than convert, so a huge `mdat` does not abort the walk on a
                // 32-bit target.
                (16usize, usize::try_from(ext).unwrap_or(usize::MAX))
            }
            n => (8usize, n as usize),
        };
        if box_len < header_len {
            return None;
        }
        let box_end = pos.saturating_add(box_len).min(end);
        let content_start = pos + header_len;
        if kind == b"moov" {
            if let Some(d) = find_mvhd_duration(bytes, content_start, box_end, depth + 1) {
                return Some(d);
            }
        } else if kind == b"mvhd" && depth > 0 && content_start < box_end {
            // `#1873`: `mvhd` outside `moov` is only ever crafted — a real file has it one level in.
            // A fragmented MP4/M4A (what a browser or phone writes recording straight to MP4) puts
            // `0` in `duration` and the real length in the fragments; `u32::MAX`/`u64::MAX` are the
            // "unknown" sentinels. Returning `Some(0.0)` for either was the strongest possible bypass
            // of `max_seconds`, so both now fall through and the walk answers `None`.
            let version = bytes[content_start];
            if version == 0 && content_start + 20 <= box_end {
                let timescale = u32::from_be_bytes(
                    bytes[content_start + 12..content_start + 16]
                        .try_into()
                        .ok()?,
                );
                let duration = u32::from_be_bytes(
                    bytes[content_start + 16..content_start + 20]
                        .try_into()
                        .ok()?,
                );
                if timescale > 0 && duration != 0 && duration != u32::MAX {
                    return Some(f64::from(duration) / f64::from(timescale));
                }
            } else if version == 1 && content_start + 32 <= box_end {
                let timescale = u32::from_be_bytes(
                    bytes[content_start + 20..content_start + 24]
                        .try_into()
                        .ok()?,
                );
                let duration = u64::from_be_bytes(
                    bytes[content_start + 24..content_start + 32]
                        .try_into()
                        .ok()?,
                );
                if timescale > 0 && duration != 0 && duration != u64::MAX {
                    return Some(duration as f64 / f64::from(timescale));
                }
            }
        }
        pos = box_end;
    }
    None
}

fn flac_duration(bytes: &[u8]) -> Option<f64> {
    if bytes.len() < 42 || &bytes[0..4] != b"fLaC" {
        return None;
    }
    // First metadata block must be STREAMINFO (type 0) of length 34.
    let block_type = bytes[4] & 0x7F;
    let block_len = ((bytes[5] as usize) << 16) | ((bytes[6] as usize) << 8) | (bytes[7] as usize);
    if block_type != 0 || block_len < 34 {
        return None;
    }
    let info = &bytes[8..42];
    let sample_rate = ((u32::from(info[10]) << 12)
        | (u32::from(info[11]) << 4)
        | (u32::from(info[12]) >> 4)) as f64;
    if sample_rate <= 0.0 {
        return None;
    }
    let total_samples = ((u64::from(info[13] & 0x0F)) << 32)
        | (u64::from(info[14]) << 24)
        | (u64::from(info[15]) << 16)
        | (u64::from(info[16]) << 8)
        | u64::from(info[17]);
    if total_samples == 0 {
        return None;
    }
    Some(total_samples as f64 / sample_rate)
}

fn ogg_duration(bytes: &[u8]) -> Option<f64> {
    if bytes.len() < 28 || &bytes[0..4] != b"OggS" {
        return None;
    }
    let segs = bytes[26] as usize;
    let payload_start = 27usize.checked_add(segs)?;
    if payload_start >= bytes.len() {
        return None;
    }
    let payload = &bytes[payload_start..];
    let sample_rate: f64 = if payload.starts_with(b"OpusHead") {
        48_000.0
    } else if payload.len() >= 16 && payload.starts_with(b"\x01vorbis") {
        f64::from(u32::from_le_bytes(payload[12..16].try_into().ok()?))
    } else {
        return None;
    };
    if sample_rate <= 0.0 {
        return None;
    }
    // Scan backwards for the last OggS page header to read its granule position.
    //
    // `#1874`: the scan matched the four magic bytes and nothing else, but `OggS` occurs inside
    // compressed payloads, album art and metadata often enough to hit — and `granule == 0` is the
    // first page of every stream, so a false hit answered 0.0 s for an hour-long recording and
    // bypassed `max_seconds`. A real page header is version 0, carries the same bitstream serial as
    // the first page, keeps its segment table inside the buffer, and has `granule > 0`.
    let first_serial = bytes.get(14..18)?;
    let search_start = bytes.len().saturating_sub(65_536);
    let mut pos = bytes.len().saturating_sub(27);
    loop {
        if pos + 27 <= bytes.len()
            && &bytes[pos..pos + 4] == b"OggS"
            && bytes[pos + 4] == 0
            && &bytes[pos + 14..pos + 18] == first_serial
        {
            let segs = bytes[pos + 26] as usize;
            if pos + 27 + segs <= bytes.len() {
                let granule = i64::from_le_bytes(bytes[pos + 6..pos + 14].try_into().ok()?);
                if granule > 0 {
                    return Some(granule as f64 / sample_rate);
                }
            }
        }
        if pos == 0 || pos <= search_start {
            break;
        }
        pos -= 1;
    }
    None
}

/// Why a request never got an answer (`#769`).
///
/// Every failure used to be reported as "did not answer within Ns", so a refused connection — the
/// one case where a wrong URL or a dead daemon is the story — sent the reader looking for a slow
/// server instead. `reqwest` knows the difference; this keeps it.
fn unreachable_error(
    what: &str,
    url: &str,
    timeout: std::time::Duration,
    e: &reqwest::Error,
) -> String {
    let why = redacted_error(e);
    if e.is_timeout() {
        format!(
            "`[audio] {what}` ({url}) did not answer within {}s: {why}",
            timeout.as_secs()
        )
    } else {
        format!("`[audio] {what}` ({url}) could not be reached: {why}")
    }
}

fn mp3_duration(bytes: &[u8]) -> Option<f64> {
    // A frame sync needs three bytes to read and the loop below looks one past `pos`, so a stub
    // upload of `FF` or `FF E0` used to index past the end and panic in the upload check (`#769`).
    if bytes.len() < 4 {
        return None;
    }
    let mut pos = 0usize;
    // Skip optional ID3v2 header.
    if bytes.len() >= 10 && &bytes[0..3] == b"ID3" {
        let size = ((bytes[6] as usize & 0x7F) << 21)
            | ((bytes[7] as usize & 0x7F) << 14)
            | ((bytes[8] as usize & 0x7F) << 7)
            | (bytes[9] as usize & 0x7F);
        pos = 10usize.saturating_add(size);
    }
    // Search up to 4 KiB past ID3 for the first MPEG audio frame sync.
    let scan_end = pos.saturating_add(4096).min(bytes.len().saturating_sub(4));
    while pos <= scan_end {
        if bytes[pos] == 0xFF && (bytes[pos + 1] & 0xE0) == 0xE0 {
            let ver_bits = (bytes[pos + 1] >> 3) & 0x03;
            let layer_bits = (bytes[pos + 1] >> 1) & 0x03;
            let bitrate_idx = ((bytes[pos + 2] >> 4) & 0x0F) as usize;
            let sr_idx = ((bytes[pos + 2] >> 2) & 0x03) as usize;
            if ver_bits == 1
                || layer_bits != 1
                || bitrate_idx == 0
                || bitrate_idx == 15
                || sr_idx == 3
            {
                pos += 1;
                continue;
            }
            // Layer III bitrate tables (kbps) for MPEG1 vs MPEG2/2.5.
            const BITRATES_V1: [u32; 15] = [
                0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
            ];
            const BITRATES_V2: [u32; 15] =
                [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];
            let (bitrate_kbps, sample_rate, samples_per_frame) = match ver_bits {
                3 => (
                    BITRATES_V1[bitrate_idx],
                    [44_100u32, 48_000, 32_000][sr_idx],
                    1152u32,
                ),
                2 => (
                    BITRATES_V2[bitrate_idx],
                    [22_050u32, 24_000, 16_000][sr_idx],
                    576u32,
                ),
                0 => (
                    BITRATES_V2[bitrate_idx],
                    [11_025u32, 12_000, 8_000][sr_idx],
                    576u32,
                ),
                _ => {
                    pos += 1;
                    continue;
                }
            };
            // Check for Xing/Info VBR header inside this first frame.
            let channel_mode = (bytes[pos + 3] >> 6) & 0x03;
            let side_info = match (ver_bits == 3, channel_mode == 3) {
                (true, true) => 17,
                (true, false) => 32,
                (false, true) => 9,
                (false, false) => 17,
            };
            let xing = pos + 4 + side_info;
            if xing + 12 <= bytes.len()
                && (&bytes[xing..xing + 4] == b"Xing" || &bytes[xing..xing + 4] == b"Info")
            {
                let flags = u32::from_be_bytes(bytes[xing + 4..xing + 8].try_into().ok()?);
                if flags & 1 != 0 {
                    let frames = u32::from_be_bytes(bytes[xing + 8..xing + 12].try_into().ok()?);
                    // `#1875`: `frames == 0` is a header written before the encoder finished — what a
                    // killed recording leaves — and multiplying it through answered `Some(0.0)`, which
                    // looked like a successful parse of a short file. It is no duration at all.
                    if frames == 0 {
                        return None;
                    }
                    return Some(
                        f64::from(frames) * f64::from(samples_per_frame) / f64::from(sample_rate),
                    );
                }
            }
            // `#1875`: a `VBRI` header (Fraunhofer VBR) is not read here, so the first-frame estimate
            // below does not describe the file.
            if pos + 40 <= bytes.len() && &bytes[pos + 36..pos + 40] == b"VBRI" {
                return None;
            }
            // `#1875`: CBR is estimated from the *first* frame's bitrate, and for a VBR file that is
            // the one frame least likely to represent it — a 320 kbps first frame on a 32 kbps average
            // under-reported the length tenfold, which is a bypass of `max_seconds`. A second frame at
            // a different bitrate means the estimate does not hold.
            let padding = usize::from((bytes[pos + 2] >> 1) & 0x01);
            let coeff = if ver_bits == 3 { 144 } else { 72 };
            let frame_len = (coeff * bitrate_kbps as usize * 1000) / sample_rate as usize + padding;
            let next = pos + frame_len;
            if frame_len > 0 && next + 4 <= bytes.len() {
                let next_bitrate = (bytes[next + 2] >> 4) & 0x0F;
                if bytes[next] == 0xFF
                    && (bytes[next + 1] & 0xE0) == 0xE0
                    && next_bitrate != 0
                    && next_bitrate != bitrate_idx as u8
                {
                    return None;
                }
            }
            // Fall back to CBR estimate from remaining audio bytes.
            let audio_bytes = bytes.len().saturating_sub(pos);
            return Some((audio_bytes as f64 * 8.0) / (f64::from(bitrate_kbps) * 1000.0));
        }
        pos += 1;
    }
    None
}

/// Build a minimal valid M4A (`ftyp` + `moov`/`mvhd` + `mdat`) container with the given duration
/// in seconds. Used by tests to verify M4A duration inspection and multipart uploads offline.
#[cfg(test)]
pub(crate) fn test_m4a_bytes(duration_secs: u32) -> Vec<u8> {
    let mut ftyp = Vec::new();
    ftyp.extend_from_slice(&20u32.to_be_bytes());
    ftyp.extend_from_slice(b"ftypM4A \x00\x00\x00\x00M4A ");

    // mvhd version 0: 8-byte header + 100-byte payload (timescale=1000 at +12, duration at +16)
    let mut mvhd = vec![0u8; 108];
    mvhd[0..4].copy_from_slice(&108u32.to_be_bytes());
    mvhd[4..8].copy_from_slice(b"mvhd");
    let timescale: u32 = 1000;
    let duration: u32 = duration_secs.saturating_mul(timescale);
    mvhd[20..24].copy_from_slice(&timescale.to_be_bytes());
    mvhd[24..28].copy_from_slice(&duration.to_be_bytes());

    let moov_size = (8 + mvhd.len()) as u32;
    let mut moov = Vec::with_capacity(moov_size as usize);
    moov.extend_from_slice(&moov_size.to_be_bytes());
    moov.extend_from_slice(b"moov");
    moov.extend_from_slice(&mvhd);

    let mut mdat = Vec::new();
    mdat.extend_from_slice(&16u32.to_be_bytes());
    mdat.extend_from_slice(b"mdat");
    mdat.extend_from_slice(b"FAKEAUDI");

    let mut out = Vec::with_capacity(ftyp.len() + moov.len() + mdat.len());
    out.extend_from_slice(&ftyp);
    out.extend_from_slice(&moov);
    out.extend_from_slice(&mdat);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ProviderConfig, RouteConfig};

    /// `#1087`: one table for both readers. ADTS AAC shares MPEG's sync and has a zero layer
    /// field, so it used to be named `MP3`; WebM was in the web crate's copy and not here.
    #[test]
    fn the_media_table_names_what_the_bytes_are() {
        let cases: &[(&[u8], &str, &str)] = &[
            (b"RIFF\x00\x00\x00\x00WAVEfmt ", "WAV", "audio/wav"),
            (b"ID3\x04\x00", "MP3", "audio/mpeg"),
            (&[0xFF, 0xFB, 0x90, 0x00], "MP3", "audio/mpeg"),
            (&[0xFF, 0xF1, 0x50, 0x80], "AAC", "audio/aac"),
            (&[0xFF, 0xF9, 0x50, 0x80], "AAC", "audio/aac"),
            (b"OggS\x00\x02", "Ogg", "audio/ogg"),
            (b"fLaC\x00\x00", "FLAC", "audio/flac"),
            (&[0x1A, 0x45, 0xDF, 0xA3], "WebM", "video/webm"),
            (&[0xFF, 0xD8, 0xFF, 0xE0], "JPEG", "image/jpeg"),
            (b"\x89PNG\r\n\x1a\n", "PNG", "image/png"),
            (b"GIF89a", "GIF", "image/gif"),
        ];
        for (bytes, name, mime) in cases {
            let media = sniff_media(bytes).unwrap_or_else(|| panic!("{name} went unrecognised"));
            assert_eq!((media.name, media.mime), (*name, *mime));
        }
        assert!(sniff_media(b"just words").is_none());
    }
    /// `#1153`: `M4B ` is an audiobook — an MP4 container of audio — and it was falling through to
    /// `video/mp4`; `RF64` and WAVE64 are ordinary WAV containers past 4 GB and had no arm at all,
    /// so a real WAV was refused as "no RIFF/WAVE … header".
    #[test]
    fn an_audiobook_is_audio_and_a_giant_wave_is_still_wave() {
        let cases: &[(&[u8], &str, &str)] = &[
            (
                b"\x00\x00\x00\x20ftypM4B \x00\x00\x00\x00",
                "M4A",
                "audio/mp4",
            ),
            (
                b"\x00\x00\x00\x20ftypM4A \x00\x00\x00\x00",
                "M4A",
                "audio/mp4",
            ),
            (b"RF64\x00\x00\x00\x00WAVEds64", "WAV", "audio/wav"),
            (
                b"riff\x2e\x91\xcf\x11\xa5\xd6\x28\xdb\x04\xc1\x00\x00wave",
                "WAV",
                "audio/wav",
            ),
        ];
        for (bytes, name, mime) in cases {
            let media = sniff_media(bytes).unwrap_or_else(|| panic!("{name} went unrecognised"));
            assert_eq!((media.name, media.mime), (*name, *mime));
        }
        // A video container is still video: the audio brands are listed, not the whole `M4` family.
        let mut m4v = vec![0u8, 0, 0, 0x20];
        m4v.extend_from_slice(b"ftypM4V ");
        assert_eq!(sniff_media(&m4v).map(|media| media.mime), Some("video/mp4"));
        // And a body that is not WAV at all is still unrecognised.
        assert!(sniff_media(b"RF64\x00\x00\x00\x00MP4 ").is_none());
    }

    /// `#1405`: `mime_for` labelled ADTS AAC `audio/mpeg` and knew neither RF64/WAVE64 WAV nor WebM,
    /// though `sniff_media` has named all three since `#1087`/`#1153` — an `.aac` upload went to a
    /// strict transcription endpoint as `audio/mpeg`, and an extensionless 5 GB WAV was refused as
    /// "not a recognisable audio file". A picture is still not audio, because this answer decides
    /// what leaves the box (`#871`).
    #[test]
    fn an_aac_upload_is_labelled_aac_and_the_containers_the_sniffer_knows_are_named() {
        assert_eq!(mime_for("clip.aac", &[0xFF, 0xF1, 0x50, 0x80]), "audio/aac");
        assert_eq!(mime_for("clip", &[0xFF, 0xF9, 0x50, 0x80]), "audio/aac");
        assert_eq!(
            mime_for("clip.mp3", &[0xFF, 0xFB, 0x90, 0x00]),
            "audio/mpeg"
        );
        assert_eq!(
            mime_for("clip", b"RF64\x00\x00\x00\x00WAVEds64"),
            "audio/wav"
        );
        assert_eq!(
            mime_for(
                "clip",
                b"riff\x2e\x91\xcf\x11\xa5\xd6\x28\xdb\x04\xc1\x00\x00wave"
            ),
            "audio/wav"
        );
        assert_eq!(mime_for("clip", &[0x1A, 0x45, 0xDF, 0xA3]), "audio/webm");
        // Not audio, with or without a name: the fallback is the egress guard, not a label.
        assert_eq!(
            mime_for("shot", b"\x89PNG\r\n\x1a\n"),
            "application/octet-stream"
        );
        assert_eq!(
            mime_for("shot.png", b"\x89PNG\r\n\x1a\n"),
            "application/octet-stream"
        );
    }

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn local_route(base_url: &str, model: &str) -> AudioRoute {
        AudioRoute {
            route_name: "aux-audio".into(),
            base_url: base_url.into(),
            model: model.into(),
            api_key: None,
            timeout: Duration::from_secs(2),
        }
    }

    /// Serve exactly one reply with a fixed status, content-type and body, and hand back the route
    /// that reaches it. `speak_bytes` posts a small JSON body, so one read is the whole request.
    async fn mock_tts(
        content_type: &'static str,
        body: Vec<u8>,
    ) -> (String, tokio::sync::oneshot::Receiver<Vec<u8>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 65_536];
            let n = s.read(&mut buf).await.unwrap_or(0);
            let head = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            let _ = s.write_all(head.as_bytes()).await;
            let _ = s.write_all(&body).await;
            let _ = tx.send(buf[..n].to_vec());
        });
        (base, rx)
    }

    /// `#1406`: `speak` compared `response_format` case-sensitively, so `"PCM"` was refused as "not
    /// audio" while a lowercase `"pcm"` turned the 200 check off altogether — a proxy's HTML error
    /// page came back as valid audio bytes and was written to a file. The exemption is for a
    /// headerless body, and only when the body is not the endpoint talking.
    #[tokio::test]
    async fn a_pcm_reply_is_read_in_any_case_and_a_page_or_message_is_still_refused() {
        // Lower case, and the endpoint answered 200 with an HTML error page.
        let (base, _seen) = mock_tts(
            "text/html",
            b"<html><body>502 Bad Gateway</body></html>".to_vec(),
        )
        .await;
        let err = speak_bytes(&local_route(&base, "tts"), "hi", None, "pcm")
            .await
            .expect_err("an HTML page is not audio, `pcm` or not");
        assert!(err.contains("an HTML page"), "{err}");

        // `PCM` is the same format, and real headerless samples are still accepted — `#1087`'s
        // rule, which case-sensitivity had quietly narrowed.
        let samples: Vec<u8> = (0..64u16).map(|i| (i % 251) as u8).collect();
        let (base, _seen) = mock_tts("audio/pcm", samples.clone()).await;
        let got = speak_bytes(&local_route(&base, "tts"), "hi", None, "PCM")
            .await
            .expect("a declared pcm body is headerless by nature");
        assert_eq!(got, samples);

        // Padded, and the endpoint answered with a JSON message instead of samples.
        let (base, _seen) =
            mock_tts("application/json", br#"{"error":"no such voice"}"#.to_vec()).await;
        let err = speak_bytes(&local_route(&base, "tts"), "hi", None, "  Pcm  ")
            .await
            .expect_err("a JSON body is not audio");
        assert!(err.contains("JSON"), "{err}");

        // `looks_like_text` is the one rule behind all of that.
        assert!(looks_like_text("<html>", "text/html"));
        assert!(looks_like_text("{\"error\":\"x\"}", ""));
        assert!(looks_like_text("[1,2]", "application/octet-stream"));
        assert!(looks_like_text("no such voice", "text/plain"));
        assert!(!looks_like_text("\u{0}\u{1}\u{2}", "audio/pcm"));
        assert!(!looks_like_text(
            "\u{fffd}\u{fffd}",
            "application/octet-stream"
        ));
    }

    /// `#1547`: a container only vouches for audio when it *is* one. `container_of` answers with the
    /// name of whatever `sniff_media` recognised, and that table knows PNG, JPEG, GIF and MP4 — so a
    /// proxy answering `200` with a screenshot had it accepted as speech and written to the
    /// workspace as `speech-*.mp3`. `mime_for` draws the line the same way: an `audio/*` container,
    /// or WebM.
    #[tokio::test]
    async fn a_picture_or_a_video_is_not_speech() {
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend_from_slice(&[0u8; 64]);
        let (base, _seen) = mock_tts("image/png", png.clone()).await;
        let err = speak_bytes(&local_route(&base, "tts"), "hi", None, "mp3")
            .await
            .expect_err("a PNG body is not audio");
        assert!(err.contains("PNG file"), "{err}");

        // `pcm` is the exemption for a *headerless* body. A body with a header is not headerless,
        // so the declared format cannot excuse it (`#1087`/`#1406` narrowed to what they meant).
        let (base, _seen) = mock_tts("image/png", png).await;
        let err = speak_bytes(&local_route(&base, "tts"), "hi", None, "pcm")
            .await
            .expect_err("a PNG body is not headerless samples either");
        assert!(err.contains("PNG file"), "{err}");

        // And a real container is still accepted, so the rule is not "refuse everything".
        let wav = silent_wav_one_second();
        let (base, _seen) = mock_tts("audio/wav", wav.clone()).await;
        let got = speak_bytes(&local_route(&base, "tts"), "hi", None, "wav")
            .await
            .expect("a WAV body is speech");
        assert_eq!(got, wav);
    }

    /// `POST /api/speak` serves the bytes back with the media type the route answered with, so it
    /// reads `SpokenAudio::content_type` — parameters dropped, case folded — and never a guess.
    #[tokio::test]
    async fn speak_audio_keeps_the_media_type_the_route_answered_with() {
        let wav = silent_wav_one_second();
        let (base, _seen) = mock_tts("audio/wav; rate=24000", wav.clone()).await;
        let got = speak_audio(&local_route(&base, "tts"), "hi", None, "wav")
            .await
            .expect("a WAV body is speech");
        assert_eq!(got.bytes, wav);
        assert_eq!(got.content_type, "audio/wav");

        let samples: Vec<u8> = (0..64u16).map(|i| (i % 251) as u8).collect();
        let (base, _seen) = mock_tts("Audio/PCM", samples.clone()).await;
        let got = speak_audio(&local_route(&base, "tts"), "hi", None, "pcm")
            .await
            .expect("declared pcm is headerless by nature");
        assert_eq!(got.bytes, samples);
        assert_eq!(got.content_type, "audio/pcm");
    }

    async fn mock_stt(
        status: &'static str,
        resp_body: &'static str,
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
            let resp = format!(
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{resp_body}",
                resp_body.len()
            );
            let _ = s.write_all(resp.as_bytes()).await;
            let _ = tx.send(raw);
        });
        (base, rx)
    }

    #[test]
    fn silent_wav_one_second_parses_as_exact_one_second_wav() {
        let wav = silent_wav_one_second();
        assert_eq!(wav.len(), 32_044);
        assert_eq!(mime_for("probe.wav", &wav), "audio/wav");
        let dur = duration_seconds(&wav).expect("duration parsed");
        assert!((dur - 1.0).abs() < 0.001, "expected 1.0s, got {dur}");
    }

    #[test]
    fn m4a_duration_is_read_from_moov_mvhd_before_upload() {
        let m4a = test_m4a_bytes(42);
        assert_eq!(mime_for("memo.m4a", &m4a), "audio/mp4");
        let dur = duration_seconds(&m4a).expect("m4a duration parsed");
        assert!((dur - 42.0).abs() < 0.001, "expected 42.0s, got {dur}");
    }

    #[test]
    fn a_crafted_moov_chain_is_refused_instead_of_overflowing_the_stack() {
        // A `moov` with size 0 runs to the end of its parent, so each level costs 8 bytes: a few
        // hundred KB nests deeper than the stack allows (#763). `duration_seconds` runs on an
        // uploaded attachment and on any file `transcribe` is pointed at, so this aborted the
        // whole process, not one request.
        let mut crafted = Vec::new();
        crafted.extend_from_slice(&20u32.to_be_bytes());
        crafted.extend_from_slice(b"ftypM4A \x00\x00\x00\x00M4A ");
        for _ in 0..60_000 {
            crafted.extend_from_slice(&0u32.to_be_bytes());
            crafted.extend_from_slice(b"moov");
        }
        // No panic, and no duration invented for a file that carries none.
        assert_eq!(duration_seconds(&crafted), None);
    }

    #[test]
    fn a_real_file_whose_moov_is_nested_a_few_levels_still_reports_its_duration() {
        // The cap is a guard against crafted files, not a ban on nesting: an encoder that wraps
        // `moov` one or two levels deep still gets its duration read.
        let inner = test_m4a_bytes(42);
        let mvhd = &inner[28..28 + 108]; // past `ftyp` (20) + `moov` header (8)
        let mut nested = Vec::new();
        nested.extend_from_slice(&20u32.to_be_bytes());
        nested.extend_from_slice(b"ftypM4A \x00\x00\x00\x00M4A ");
        let depth = 3;
        for _ in 0..depth {
            nested.extend_from_slice(&0u32.to_be_bytes());
            nested.extend_from_slice(b"moov");
        }
        nested.extend_from_slice(mvhd);
        let dur = duration_seconds(&nested).expect("nested moov duration parsed");
        assert!((dur - 42.0).abs() < 0.001, "expected 42.0s, got {dur}");
    }

    #[test]
    fn an_over_duration_or_over_byte_cap_file_is_refused_before_upload() {
        let long_m4a = test_m4a_bytes(720);
        let err = check_upload_caps("memo.m4a", &long_m4a, MAX_AUDIO_BYTES, 600).unwrap_err();
        assert!(err.contains("memo.m4a"), "{err}");
        assert!(err.contains("max_seconds"), "{err}");
        assert!(err.contains("720.0s"), "{err}");

        let wav = silent_wav_one_second();
        let err = check_upload_caps("big.wav", &wav, 100, 600).unwrap_err();
        assert!(err.contains("big.wav"), "{err}");
        assert!(err.contains("100-byte"), "{err}");
    }

    /// `#1702`: every `[audio]` failure names the endpoint, and a route's `base_url` can carry the
    /// key in its userinfo or its query. Both posting paths printed it raw, so a refused connection
    /// put the operator's token on stderr.
    #[tokio::test]
    async fn an_audio_failure_does_not_print_the_route_credentials() {
        let base = "http://alice:hunter2@127.0.0.1:9/v1?token=sk-live-9";
        let route = local_route(base, "whisper-1");
        let said = transcribe_bytes(
            &route,
            "memo.m4a",
            &test_m4a_bytes(5),
            None,
            MAX_AUDIO_BYTES,
            600,
            4096,
        )
        .await
        .expect_err("nothing listens on port 9");
        assert!(!said.contains("hunter2"), "{said}");
        assert!(!said.contains("sk-live-9"), "{said}");
        assert!(
            said.contains("127.0.0.1:9"),
            "the endpoint is what the sentence is for: {said}"
        );

        let route = local_route(base, "tts-1");
        let said = speak_bytes(&route, "hello", None, "mp3")
            .await
            .expect_err("nothing listens on port 9");
        assert!(!said.contains("hunter2"), "{said}");
        assert!(!said.contains("sk-live-9"), "{said}");
    }

    #[tokio::test]
    async fn transcribe_bytes_posts_multipart_with_model_and_file_and_redacts_secrets() {
        let (base, req_rx) = mock_stt(
            "200 OK",
            r#"{"text":"token is sk-live-4f9d8e7c6b5a39281706f5e4d3c2b1a0 please keep it"}"#,
        )
        .await;
        let m4a = test_m4a_bytes(5);
        let route = local_route(&base, "whisper-large-v3");
        let out = transcribe_bytes(&route, "memo.m4a", &m4a, None, MAX_AUDIO_BYTES, 600, 4096)
            .await
            .unwrap();
        let raw = req_rx.await.unwrap();
        let text_req = String::from_utf8_lossy(&raw);
        assert!(
            text_req.starts_with("POST /v1/audio/transcriptions HTTP/1.1"),
            "{text_req}"
        );
        assert!(
            text_req.contains("multipart/form-data; boundary="),
            "{text_req}"
        );
        assert!(
            text_req.contains("name=\"model\"\r\n\r\nwhisper-large-v3"),
            "{text_req}"
        );
        assert!(
            text_req.contains("name=\"file\"; filename=\"memo.m4a\""),
            "{text_req}"
        );
        assert!(text_req.contains("Content-Type: audio/mp4"), "{text_req}");
        assert!(raw.windows(m4a.len()).any(|w| w == m4a.as_slice()));

        assert!(
            !out.text
                .contains("sk-live-4f9d8e7c6b5a39281706f5e4d3c2b1a0"),
            "secret must be redacted: {}",
            out.text
        );
        let block = transcript_block(&out.filename, &out.model, &out.text);
        assert!(
            block.contains("transcript of memo.m4a, written by whisper-large-v3"),
            "{block}"
        );
        assert!(!block.to_ascii_lowercase().contains("i heard"), "{block}");
    }

    #[tokio::test]
    async fn probe_transcribe_accepts_empty_text_from_silent_clip() {
        let (base, req_rx) = mock_stt("200 OK", r#"{"text":""}"#).await;
        let text = probe_transcribe(&base, "whisper-1", None, Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(text, "");
        let raw = req_rx.await.unwrap();
        let head = String::from_utf8_lossy(&raw[..raw.len().min(512)]);
        assert!(head.contains("filename=\"probe.wav\""), "{head}");
    }

    #[test]
    fn check_routes_flags_chat_endpoints_and_allows_dedicated_audio_routes() {
        let mut cfg = Config::default();
        cfg.provider.base_url = "http://127.0.0.1:8080/v1".into();
        cfg.provider.model = "qwen".into();
        cfg.provider.route.push(RouteConfig {
            name: "aux-audio".into(),
            max_parallel: None,
            group: None,
            config: ProviderConfig {
                base_url: "http://127.0.0.1:18001/v1".into(),
                model: "whisper-large-v3".into(),
                ..Default::default()
            },
        });
        cfg.audio.transcribe = "aux-audio".into();
        assert!(
            check_routes(&cfg).is_empty(),
            "dedicated local STT route should produce no warnings"
        );

        // Pointing at the default chat route warns.
        cfg.audio.transcribe = "default".into();
        let warnings = check_routes(&cfg);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].detail.contains("audio.transcribe"));

        // Pointing at a /chat/completions URL warns.
        cfg.provider.route[0].config.base_url = "http://127.0.0.1:18001/v1/chat/completions".into();
        cfg.audio.transcribe = "aux-audio".into();
        let warnings = check_routes(&cfg);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].detail.contains("chat endpoint"));

        // Pointing at a llamacpp profile warns.
        cfg.provider.route[0].config.base_url = "http://127.0.0.1:18001/v1".into();
        cfg.provider.route[0].config.profile = Some("llamacpp".into());
        let warnings = check_routes(&cfg);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].detail.contains("llamacpp"));
    }
    /// `#769`: a stub upload of one to three bytes reached `mp3_duration`, whose scan read one byte
    /// past the end — a panic in whichever handler checked the upload.
    #[test]
    fn a_stub_upload_is_not_read_past_its_end() {
        for stub in [
            vec![0xFFu8],
            vec![0xFF, 0xE0],
            vec![0xFF, 0xFB, 0x90],
            vec![0xFF, 0xFF, 0xFF, 0xFF],
            b"ID3".to_vec(),
        ] {
            assert_eq!(
                mp3_duration(&stub),
                None,
                "a {} byte upload has no duration",
                stub.len()
            );
        }
    }

    /// A live or streamed recorder writes `0xFFFFFFFF` (or zero) into the WAV `data` size. Believing
    /// it made a ten-second clip 24,300 seconds long and refused as over the limit (`#769`).
    #[test]
    fn a_streamed_wav_header_does_not_make_a_short_clip_too_long() {
        fn wav(declared: u32, payload: usize) -> Vec<u8> {
            let mut v = Vec::new();
            v.extend_from_slice(b"RIFF");
            v.extend_from_slice(&(36 + payload as u32).to_le_bytes());
            v.extend_from_slice(b"WAVEfmt ");
            v.extend_from_slice(&16u32.to_le_bytes());
            v.extend_from_slice(&1u16.to_le_bytes()); // pcm
            v.extend_from_slice(&2u16.to_le_bytes()); // stereo
            v.extend_from_slice(&44100u32.to_le_bytes());
            v.extend_from_slice(&176_400u32.to_le_bytes()); // byte rate
            v.extend_from_slice(&4u16.to_le_bytes());
            v.extend_from_slice(&16u16.to_le_bytes());
            v.extend_from_slice(b"data");
            v.extend_from_slice(&declared.to_le_bytes());
            v.resize(v.len() + payload, 0);
            v
        }
        // Ten seconds of 16-bit stereo 44.1 kHz.
        let ten_seconds = 44100 * 4 * 10;
        for declared in [0u32, u32::MAX] {
            let got = wav_duration(&wav(declared, ten_seconds)).expect("a decodable wav");
            assert!(
                (got - 10.0).abs() < 0.5,
                "a header declaring {declared} made ten seconds look like {got}"
            );
        }
        // A truthful header is still believed exactly.
        let got = wav_duration(&wav(ten_seconds as u32, ten_seconds)).expect("a decodable wav");
        assert!((got - 10.0).abs() < 0.01);
    }

    /// `#769`: a refused connection was reported as "did not answer within Ns", which sends the
    /// reader looking for a slow server instead of a wrong URL or a dead daemon.
    #[tokio::test]
    async fn a_refused_connection_is_not_reported_as_a_timeout() {
        // Port 1 on loopback refuses at once, every time.
        let e = reqwest::Client::new()
            .get("http://127.0.0.1:1/v1/audio/transcriptions")
            .timeout(std::time::Duration::from_secs(5))
            .send()
            .await
            .expect_err("nothing listens on port 1");
        let said = unreachable_error(
            "transcribe",
            "http://127.0.0.1:1/v1/audio/transcriptions",
            std::time::Duration::from_secs(5),
            &e,
        );
        assert!(
            said.contains("could not be reached"),
            "a refused connection was reported as: {said}"
        );
        assert!(
            !said.contains("did not answer within"),
            "a refused connection must not be called slow: {said}"
        );
    }

    /// `#863`: a container whose duration cannot be read used to face the byte cap alone, so an
    /// hours-long WebM went to the STT route in full. Size now bounds the duration from above.
    #[test]
    fn an_unreadable_duration_is_refused_when_the_bytes_could_not_fit_the_cap() {
        // A buffer with no recognisable header: `duration_seconds` returns `None`.
        let bytes = vec![0u8; 700_000];
        assert!(
            duration_seconds(&bytes).is_none(),
            "the fixture has no duration"
        );
        let max_seconds = 10; // 10s * 64_000 B/s = 640 KB could not hold more
        let why = check_upload_caps("recording.webm", &bytes, 10 * 1024 * 1024, max_seconds)
            .expect_err("too big to be short");
        assert!(why.contains("over the size that"), "{why}");

        // A small one of the same shape is still accepted: the cap is a bound, not a ban.
        let small = vec![0u8; 1_000];
        assert!(check_upload_caps("clip.webm", &small, 10 * 1024 * 1024, max_seconds).is_ok());
    }

    /// `#1788`: a route warning names the endpoint through the redactor. A `base_url` may carry a
    /// userinfo or a secret query parameter, and this sentence is read in a terminal or pasted
    /// into a bug report — the shape stays, the credential does not.
    #[test]
    fn a_route_warning_never_prints_a_credential_from_base_url() {
        let mut cfg = Config::default();
        cfg.provider.base_url = "http://127.0.0.1:8080/v1".into();
        cfg.provider.model = "qwen".into();
        cfg.provider.route.push(RouteConfig {
            name: "leaky".into(),
            max_parallel: None,
            group: None,
            config: ProviderConfig {
                base_url: "https://user:s3cret@stt.example/v1/chat/completions".into(),
                model: "whisper-large-v3".into(),
                ..Default::default()
            },
        });
        cfg.audio.transcribe = "leaky".into();

        let warnings = check_routes(&cfg);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            !warnings[0].detail.contains("s3cret"),
            "the credential is printed: {}",
            warnings[0].detail
        );
        assert!(
            warnings[0].detail.contains("stt.example"),
            "the endpoint still names where it points: {}",
            warnings[0].detail
        );
    }

    // ---- audio-lane audit batch (`#1872`–`#1882`) ---------------------------------------------

    fn ogg_page(granule: i64, serial: u32, header_type: u8, payload: &[u8]) -> Vec<u8> {
        let mut page = Vec::new();
        page.extend_from_slice(b"OggS");
        page.push(0); // version
        page.push(header_type);
        page.extend_from_slice(&granule.to_le_bytes());
        page.extend_from_slice(&serial.to_le_bytes());
        page.extend_from_slice(&0u32.to_le_bytes()); // sequence
        page.extend_from_slice(&0u32.to_le_bytes()); // crc
        page.push(1); // one segment
        page.push(payload.len() as u8);
        page.extend_from_slice(payload);
        page
    }

    /// `#1872`: a duration is a header the sender wrote, so the byte ceiling that bounds duration
    /// from above runs first and unconditionally — it used to be the `else` arm of a parse that
    /// succeeded, which is exactly the crafted case it never ran for.
    #[test]
    fn a_container_that_claims_one_second_cannot_upload_twenty_five_mebibytes() {
        let mut bytes = wav(1);
        bytes.resize(MAX_AUDIO_BYTES, 0);
        assert_eq!(
            duration_seconds(&bytes),
            Some(1.0),
            "the fixture's header still claims one second"
        );
        let why = check_upload_caps("memo.wav", &bytes, MAX_AUDIO_BYTES, 60)
            .expect_err("25 MiB cannot be 60 s of speech at any bitrate a recording uses");
        assert!(why.contains("over the size that"), "{why}");

        // An honest short clip at a high bit rate is still accepted: this is a bound, not a ban.
        assert!(check_upload_caps("memo.wav", &wav(1), MAX_AUDIO_BYTES, 60).is_ok());
    }

    /// `#1873`: a fragmented M4A — what a browser or phone writes recording straight to MP4 —
    /// writes `0` into `mvhd`'s duration, and `Some(0.0)` was the strongest possible bypass of
    /// `max_seconds`. It is no duration at all.
    #[test]
    fn a_fragmented_m4a_has_no_readable_duration() {
        assert_eq!(duration_seconds(&test_m4a_bytes(0)), None);
        // The same container with a real length still answers it.
        assert_eq!(duration_seconds(&test_m4a_bytes(3)), Some(3.0));
    }

    /// `#1874`: `OggS` occurs inside compressed payloads, album art and metadata, and `granule == 0`
    /// is the first page of every stream — so a stray hit answered 0.0 s for an hour-long recording.
    #[test]
    fn an_ogg_length_comes_from_a_real_page_not_stray_magic_bytes() {
        let mut opus_head = b"OpusHead".to_vec();
        opus_head.extend_from_slice(&[1, 2, 0, 0, 0x80, 0xbb, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        let first = ogg_page(0, 0x1234_5678, 2, &opus_head);
        let last = ogg_page(48_000 * 5, 0x1234_5678, 4, &[0u8]);
        let mut real = first.clone();
        real.extend_from_slice(&last);
        assert_eq!(
            duration_seconds(&real),
            Some(5.0),
            "an honest Opus recording keeps its length"
        );

        let mut stray = first;
        stray.extend_from_slice(b"..OggS");
        stray.extend_from_slice(&[0u8; 40]);
        stray.extend_from_slice(&0xAAu8.to_le_bytes());
        stray.resize(stray.len() + 64, 0xAA);
        assert_eq!(duration_seconds(&stray), None);
    }

    /// `#1875`: `frames == 0` is a header written before the encoder finished, and a CBR estimate
    /// from the first frame of a VBR file is the frame least likely to represent it.
    #[test]
    fn a_zero_frame_xing_header_and_a_vbr_file_have_no_cbr_length() {
        // `FF FB 90 00` — MPEG1 Layer III, 128 kbps, 44.1 kHz, stereo (32-byte side info).
        let mut stalled = vec![0xFF, 0xFB, 0x90, 0x00];
        stalled.resize(36, 0);
        stalled.extend_from_slice(b"Xing");
        stalled.extend_from_slice(&1u32.to_be_bytes()); // flags: frame count present
        stalled.extend_from_slice(&0u32.to_be_bytes()); // ... and the count is zero
        stalled.resize(600, 0);
        assert_eq!(duration_seconds(&stalled), None);

        // Two frames at different bitrates: 128 kbps is not the file's average.
        let mut vbr = vec![0xFF, 0xFB, 0x90, 0x00];
        vbr.resize(417, 0); // 144 * 128 000 / 44 100
        vbr.extend_from_slice(&[0xFF, 0xFB, 0x50, 0x00]); // the same frame at 64 kbps
        vbr.resize(900, 0);
        assert_eq!(duration_seconds(&vbr), None);
    }

    /// `#1876`: the `fmt ` bounds check was against the whole buffer, and a PCM byte rate was taken
    /// from the header even where the arithmetic is available to contradict it.
    #[test]
    fn a_truncated_fmt_chunk_and_a_forged_byte_rate_do_not_measure() {
        let mut truncated = b"RIFF\x00\x00\x00\x00WAVEfmt ".to_vec();
        truncated.extend_from_slice(&4u32.to_le_bytes()); // fmt chunk declaring four bytes
        truncated.extend_from_slice(&1u16.to_le_bytes());
        truncated.extend_from_slice(&1u16.to_le_bytes());
        truncated.extend_from_slice(b"data");
        truncated.extend_from_slice(&1000u32.to_le_bytes());
        truncated.resize(truncated.len() + 1000, 0);
        assert_eq!(duration_seconds(&truncated), None);

        let mut forged = wav(1);
        forged[28..32].copy_from_slice(&u32::MAX.to_le_bytes()); // byte rate
        assert_eq!(duration_seconds(&forged), Some(1.0));
    }

    /// `#1877`: `FF FE` is the UTF-16LE BOM, and an `isom`-branded M4A was `video/mp4`, which
    /// Telegram sent as a document.
    #[test]
    fn a_utf16_text_file_is_not_mp3_and_an_isom_m4a_is_audio() {
        assert_eq!(sniff_media(&[0xFF, 0xFE, b'h', 0x00]).map(|m| m.mime), None);
        assert_eq!(
            sniff_media(&[0xFF, 0xFB, 0x90, 0x00]).map(|m| m.mime),
            Some("audio/mpeg")
        );

        let mut m4a = b"\x00\x00\x00\x18ftypisom\x00\x00\x02\x00isomiso2".to_vec();
        let hdlr = b"\x00\x00\x00\x14hdlr\x00\x00\x00\x00\x00\x00\x00\x00soun".to_vec();
        let mut mdia = b"\x00\x00\x00\x1cmdia".to_vec();
        mdia.extend_from_slice(&hdlr);
        let mut trak = b"\x00\x00\x00\x24trak".to_vec();
        trak.extend_from_slice(&mdia);
        let mut moov = b"\x00\x00\x00\x2cmoov".to_vec();
        moov.extend_from_slice(&trak);
        m4a.extend_from_slice(&moov);
        assert_eq!(sniff_media(&m4a).map(|m| m.mime), Some("audio/mp4"));
    }

    /// `#1878`: the size bound used to run after the base64 had been decoded.
    #[test]
    fn an_oversized_data_url_is_refused_before_it_is_decoded() {
        let url = format!("data:audio/wav;base64,{}", "A".repeat(4_000));
        let why = decode_audio_data_url("clip.wav", &url, 1_000)
            .expect_err("3 000 bytes over a 1 000-byte limit");
        assert!(why.contains("over the 1000-byte audio limit"), "{why}");
        assert!(decode_audio_data_url("clip.wav", &url, 4_000).is_ok());
    }

    /// `#1985`: the pre-decode estimate absorbs padding, so up to three bytes past `max_bytes`
    /// were decoded and returned — the size the caller asked for is the size it gets.
    #[test]
    fn a_payload_that_decodes_one_byte_over_the_limit_is_refused() {
        let url = format!(
            "data:audio/wav;base64,{}",
            crate::message::encode_base64(&vec![7u8; 1_001])
        );
        // The estimate is 1 002 bytes, inside the `+ 3` the pre-decode check allows.
        let why = decode_audio_data_url("clip.wav", &url, 1_000).expect_err("one byte over");
        assert!(why.contains("1001 bytes"), "{why}");
        assert!(
            decode_audio_data_url("clip.wav", &url, 1_001).is_ok(),
            "exactly at the limit is inside it"
        );
    }

    /// `#1986`: an MP3 reply without an `ID3` tag can carry padding before its first frame sync.
    /// `sniff_media` looked only at offset 0, so a reply a player plays was "not audio"; it now
    /// scans the same 4 KiB `mp3_duration` does — but only believes a pair of consecutive frames,
    /// because a picture or text body is full of `FF` bytes.
    #[test]
    fn an_mp3_with_padding_before_its_first_frame_is_still_mp3() {
        let frame_len = mpeg_layer3_frame_len(&[0xFF, 0xFB, 0x90, 0x00, 0, 0, 0, 0], 0)
            .expect("`FF FB 90` is a Layer III header");
        let mut body = vec![0u8; 200];
        for _ in 0..3 {
            let at = body.len();
            body.extend_from_slice(&[0xFF, 0xFB, 0x90, 0x00]);
            body.resize(at + frame_len, 0);
        }
        assert_eq!(sniff_media(&body).map(|m| m.mime), Some("audio/mpeg"));

        let mut lone = vec![b'A'; 64];
        lone[10..14].copy_from_slice(&[0xFF, 0xFB, 0x90, 0x00]);
        assert_eq!(
            sniff_media(&lone).map(|m| m.mime),
            None,
            "one sync in a body of text is not a stream"
        );
    }

    /// `#1879`: the declared type was formatted straight into a `Content-Type:` header.
    #[test]
    fn a_declared_type_cannot_inject_a_header_line() {
        let url = "data:audio/wav\r\nX-Injected: 1;base64,AAAA";
        let why = decode_audio_data_url("clip.wav", url, MAX_AUDIO_BYTES)
            .expect_err("a type carrying a CRLF is refused");
        assert!(why.contains("outside `audio/[a-z0-9.+-]`"), "{why}");
        assert!(
            !why.contains("X-Injected"),
            "the injection is echoed: {why}"
        );
    }

    /// `#1880`: `Path::file_name` answers `None` for `.` and `..`, so the raw string came back.
    #[test]
    fn traversal_does_not_survive_cleaning_and_a_long_name_fits_the_filesystem() {
        assert_eq!(clean_filename(".."), "audio");
        assert_eq!(clean_filename("a/.."), "audio");
        assert_eq!(clean_filename("../../etc/passwd"), "passwd");
        assert_eq!(clean_filename("dir\\notes.wav"), "notes.wav");

        let long = format!("{}.wav", "щ".repeat(100));
        let cleaned = clean_filename(&long);
        assert!(cleaned.len() <= 200, "{} bytes", cleaned.len());
        assert!(cleaned.ends_with(".wav"), "{cleaned}");
    }

    /// `#1881`: appending to the string put the endpoint inside a query value.
    #[test]
    fn a_query_carrying_base_url_keeps_its_query_and_gets_the_endpoint() {
        let route = AudioRoute {
            route_name: "stt".into(),
            base_url: "https://mirror.example/v1?token=abc".into(),
            model: "whisper".into(),
            api_key: None,
            timeout: std::time::Duration::from_secs(5),
        };
        for (url, path) in [
            (route.transcriptions_url(), "/v1/audio/transcriptions"),
            (route.speech_url(), "/v1/audio/speech"),
        ] {
            let parsed = reqwest::Url::parse(&url).expect("a URL");
            assert_eq!(parsed.path(), path, "{url}");
            assert_eq!(parsed.query(), Some("token=abc"), "{url}");
        }
    }

    /// `#1882`: `resolve_route` matches a route's name *or* its label; `check_routes` knew names only.
    #[test]
    fn a_lane_naming_a_route_label_gets_the_same_warnings_a_name_gets() {
        let mut cfg = Config::default();
        cfg.provider.base_url = "http://127.0.0.1:8080/v1/chat/completions".into();
        cfg.provider.model = "qwen".into();
        cfg.provider.name = Some("mmnuc".into());
        cfg.audio.transcribe = "mmnuc".into();

        let warnings = check_routes(&cfg);
        assert_eq!(
            warnings.len(),
            1,
            "a label-named route was never checked: {warnings:?}"
        );
        assert_eq!(warnings[0].key, "audio.transcribe");
        assert!(
            warnings[0].detail.contains("chat endpoint"),
            "{}",
            warnings[0].detail
        );
    }
}
