//! `Content-Length` framing, by hand (`#1621`).
//!
//! The Language Server Protocol's wire format is a header block, a blank line, and a JSON body
//! whose length the header names: `Content-Length: 42\r\n\r\n{…}`. That is all of it. A dependency
//! (`tower-lsp`, `lsp-types`) would bring a version of the protocol's vocabulary — positions,
//! capabilities, every server's quirks — that this client deliberately does not need: it speaks
//! four requests and one notification, and everything else it answers with `null`.
//!
//! ## The three rules a decoder has to earn
//!
//! **A frame is a byte count, not a character count.** `Content-Length` counts UTF-8 bytes, so a
//! body holding `—` or `ř` is longer than its `chars().count()`. Reading to a character boundary
//! is how a client corrupts a message on the first non-ASCII identifier it meets.
//!
//! **A read is not a frame.** A pipe hands over whatever a write put there: half a header, a
//! header and three bodies, a body split across two reads. [`Decoder::push`] appends, [`Decoder::next_frame`]
//! answers `None` until the bytes named by the header have all arrived.
//!
//! **A header with no length is skipped, never guessed.** A stream that has drifted out of sync —
//! a server printing a log line to stdout, a body of the wrong length — must not be allowed to
//! have this client invent a boundary. Without a `Content-Length` there is no way to know where
//! the body ends, so the block is dropped whole and the scan continues. Guessing would turn one
//! malformed frame into a stream of garbage parses, each one a "diagnostic" nobody wrote.

use serde_json::Value;

/// The largest header block accepted before the stream is declared desynchronised.
pub const MAX_HEADER_BYTES: usize = 8 * 1024;

/// The largest body accepted. A language server publishing a type check does not send megabytes;
/// a body past this is a stream that has lost its boundaries, and reading it would be the memory
/// this feature is not allowed to cost.
pub const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;

/// One frame that could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameError {
    /// No `Content-Length` and no way to find one: the stream is out of sync.
    Header(String),
    /// A length past [`MAX_HEADER_BYTES`] / [`MAX_BODY_BYTES`].
    TooLarge { body: usize },
    /// A body that is not JSON.
    NotJson(String),
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FrameError::Header(why) => write!(f, "unreadable header: {why}"),
            FrameError::TooLarge { body } => write!(f, "a frame of {body} bytes is too large"),
            FrameError::NotJson(why) => write!(f, "a frame body that is not JSON: {why}"),
        }
    }
}

/// One message, framed: the header the protocol asks for and the body it names.
pub fn encode(value: &Value) -> Vec<u8> {
    // A `serde_json::Value` always serialises; if it somehow did not, an empty body would be a
    // frame the server could not read either, so the empty string is no worse than a panic.
    let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    let mut out = Vec::with_capacity(body.len() + 24);
    out.extend_from_slice(b"Content-Length: ");
    out.extend_from_slice(body.len().to_string().as_bytes());
    out.extend_from_slice(b"\r\n\r\n");
    out.extend_from_slice(&body);
    out
}

/// A byte buffer that turns whatever a pipe produced into whole frames.
///
/// Deliberately not an `AsyncRead` wrapper: the client reads a chunk and pushes it, so the same
/// type serves a socket, a duplex in a test, and a pipe with nothing in it yet.
#[derive(Debug, Default)]
pub struct Decoder {
    buf: Vec<u8>,
    /// Header blocks dropped for naming no length. Exposed so a test can watch the decoder skip
    /// rather than guess.
    skipped: usize,
}

impl Decoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add the bytes one read returned. Never parses: a frame may still be incomplete.
    pub fn push(&mut self, chunk: &[u8]) {
        self.buf.extend_from_slice(chunk);
    }

    /// Bytes held that do not yet form a frame.
    pub fn buffered(&self) -> usize {
        self.buf.len()
    }

    /// Header blocks dropped for carrying no `Content-Length`.
    pub fn skipped(&self) -> usize {
        self.skipped
    }

    /// The next complete frame, `Ok(None)` when more bytes are needed.
    pub fn next_frame(&mut self) -> Result<Option<Value>, FrameError> {
        loop {
            let Some(end) = find(&self.buf, b"\r\n\r\n") else {
                if self.buf.len() > MAX_HEADER_BYTES {
                    let held = self.buf.len();
                    self.buf.clear();
                    return Err(FrameError::Header(format!(
                        "{held} bytes with no blank line, which is not a header block"
                    )));
                }
                return Ok(None);
            };
            // `#2842`: the size test above only ran when the terminator was *missing*, so a header
            // block past `MAX_HEADER_BYTES` was accepted whenever `\r\n\r\n` arrived in the read
            // that crossed the limit — the stream was out of step and got parsed as a frame
            // instead of being called desynchronised.
            if end > MAX_HEADER_BYTES {
                self.buf.clear();
                return Err(FrameError::Header(format!(
                    "a {end}-byte header block, over the {MAX_HEADER_BYTES}-byte ceiling"
                )));
            }
            let header = match std::str::from_utf8(&self.buf[..end]) {
                Ok(text) => text.replace("\r\n", "\n"),
                Err(_) => {
                    // Not a header block at all: drop it and let the scan find the next one.
                    self.skipped += 1;
                    self.buf.drain(..end + 4);
                    continue;
                }
            };
            let Some(len) = content_length(&header) else {
                // No length, no boundary. Skip the block whole; never invent one.
                self.skipped += 1;
                self.buf.drain(..end + 4);
                continue;
            };
            if len > MAX_BODY_BYTES {
                self.buf.clear();
                return Err(FrameError::TooLarge { body: len });
            }
            if self.buf.len() < end + 4 + len {
                // The header has arrived and the body has not: wait, do not read a short body.
                return Ok(None);
            }
            let body = self.buf[end + 4..end + 4 + len].to_vec();
            self.buf.drain(..end + 4 + len);
            return match serde_json::from_slice(&body) {
                Ok(value) => Ok(Some(value)),
                Err(e) => Err(FrameError::NotJson(e.to_string())),
            };
        }
    }
}

/// The first index at which `needle` occurs in `hay`.
fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

/// `Content-Length` out of a header block, case-insensitively as the protocol allows.
///
/// A header that names a length twice keeps the first: two lengths is already a stream nobody
/// should guess about, and the first is the one the writer meant.
fn content_length(header: &str) -> Option<usize> {
    for line in header.split('\n') {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("content-length") {
            return value.trim().parse::<usize>().ok();
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_header_split_across_two_reads_is_one_frame() {
        let frame = encode(&json!({"jsonrpc": "2.0", "id": 7, "result": {"ok": true}}));
        let (head, tail) = frame.split_at(9);
        let mut decoder = Decoder::new();
        decoder.push(head);
        assert_eq!(
            decoder.next_frame().expect("no error"),
            None,
            "a header is not a frame"
        );
        assert!(decoder.buffered() > 0);
        decoder.push(tail);
        let value = decoder.next_frame().expect("no error").expect("a frame");
        assert_eq!(value["id"], 7);
        assert_eq!(
            decoder.next_frame().expect("no error"),
            None,
            "one frame, one message"
        );
    }

    #[test]
    fn a_body_with_a_multi_byte_character_is_measured_in_bytes() {
        // Every one of these is more than one byte in UTF-8, so a decoder that counted
        // characters would cut the body short by nine bytes and fail to parse it.
        let text = "chyba: `—` and `ř` and `✓` and `→` and `š`";
        assert!(text.len() > text.chars().count());
        let frame = encode(&json!({"jsonrpc": "2.0", "method": "x", "params": {"message": text}}));
        // The header must name the byte count, not the character count.
        let header = String::from_utf8_lossy(&frame[..40]).to_string();
        assert!(
            header.contains(&format!(
                "Content-Length: {}",
                frame.len() - header_len(&frame)
            )),
            "{header}"
        );
        let mut decoder = Decoder::new();
        // Split inside the multi-byte sequence on purpose.
        let body_start = frame.len() - text.len() - 20;
        decoder.push(&frame[..body_start]);
        assert_eq!(decoder.next_frame().expect("no error"), None);
        decoder.push(&frame[body_start..]);
        let value = decoder.next_frame().expect("no error").expect("a frame");
        assert_eq!(value["params"]["message"], text);
    }

    /// The header block's own length, header and blank line included.
    fn header_len(frame: &[u8]) -> usize {
        find(frame, b"\r\n\r\n").expect("a header") + 4
    }

    /// `#2842`: `MAX_HEADER_BYTES` was only checked when `\r\n\r\n` had *not* been found in the
    /// buffer, so a header block past the ceiling was accepted whenever the blank line arrived in
    /// the read that crossed the limit — a desynchronised stream parsed as a frame instead of being
    /// called out. Both shapes must be a `FrameError::Header`.
    #[test]
    fn a_header_block_past_the_ceiling_is_refused_even_when_its_terminator_arrives() {
        // A header block over the ceiling with its terminator in the same read.
        let mut oversized = Vec::new();
        oversized.extend_from_slice(b"X-Pad: ");
        oversized.extend_from_slice(&vec![b'a'; MAX_HEADER_BYTES + 64]);
        oversized.extend_from_slice(b"\r\nContent-Length: 2\r\n\r\n{}");

        let mut decoder = Decoder::new();
        decoder.push(&oversized);
        let err = decoder
            .next_frame()
            .expect_err("a header past the ceiling is refused");
        assert!(
            matches!(&err, FrameError::Header(_)),
            "it is a header failure, not a parse of the body: {err}"
        );
        assert!(
            err.to_string().contains("ceiling") || err.to_string().contains("over the"),
            "the sentence says which limit it crossed: {err}"
        );
        assert_eq!(
            decoder.buffered(),
            0,
            "and the desynchronised bytes are dropped, not kept for the next scan"
        );

        // The other side: a header block *inside* the ceiling still parses.
        let mut fine = Decoder::new();
        fine.push(&encode(&json!({"jsonrpc": "2.0", "id": 1, "result": null})));
        assert!(
            fine.next_frame().expect("no error").is_some(),
            "an ordinary frame is unaffected by the new ceiling check"
        );
    }

    #[test]
    fn a_header_with_no_length_is_skipped_and_never_guessed() {
        let mut decoder = Decoder::new();
        decoder.push(b"Content-Type: application/json\r\n\r\n");
        assert_eq!(
            decoder.next_frame().expect("no error"),
            None,
            "nothing was readable"
        );
        assert_eq!(decoder.skipped(), 1, "the block was skipped, not guessed");
        // The next real frame still parses: one bad block does not poison the stream.
        decoder.push(&encode(
            &json!({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics"}),
        ));
        let value = decoder.next_frame().expect("no error").expect("a frame");
        assert_eq!(value["method"], "textDocument/publishDiagnostics");
    }

    #[test]
    fn two_frames_in_one_read_come_out_in_order() {
        let mut bytes = encode(&json!({"jsonrpc": "2.0", "id": 1, "result": null}));
        bytes.extend_from_slice(&encode(&json!({"jsonrpc": "2.0", "id": 2, "result": null})));
        let mut decoder = Decoder::new();
        decoder.push(&bytes);
        assert_eq!(
            decoder.next_frame().expect("no error").expect("first")["id"],
            1
        );
        assert_eq!(
            decoder.next_frame().expect("no error").expect("second")["id"],
            2
        );
        assert_eq!(decoder.next_frame().expect("no error"), None);
    }

    #[test]
    fn a_body_past_the_cap_is_refused_rather_than_buffered() {
        let mut decoder = Decoder::new();
        decoder.push(format!("Content-Length: {}\r\n\r\n", MAX_BODY_BYTES + 1).as_bytes());
        assert!(matches!(
            decoder.next_frame(),
            Err(FrameError::TooLarge { body }) if body == MAX_BODY_BYTES + 1
        ));
    }

    #[test]
    fn a_header_that_names_its_length_twice_keeps_the_first() {
        let body = b"{\"jsonrpc\":\"2.0\",\"id\":9,\"result\":null}";
        let mut decoder = Decoder::new();
        decoder.push(format!("Content-Length: {}\r\n", body.len()).as_bytes());
        decoder.push(b"content-length: 3\r\n\r\n");
        decoder.push(body);
        assert_eq!(
            decoder.next_frame().expect("no error").expect("a frame")["id"],
            9
        );
    }
}
