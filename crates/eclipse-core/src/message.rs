//! OpenAI-compatible chat message types.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FunctionCall {
    pub name: String,
    /// JSON-encoded arguments, exactly as the model produced them.
    pub arguments: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type", default = "function_kind")]
    pub kind: String,
    pub function: FunctionCall,
}

fn function_kind() -> String {
    "function".into()
}

/// One picture attached to a message (`#346`).
///
/// The bytes travel *in* the message as a `data:` URL, not as a path. A path is a reference the
/// model resolves with `read_file` — a tool call the user sees — and a stored session has to be
/// able to show what was sent without the file still being where it was. The cap and the type
/// check live where an image enters (`attach`), because this struct is also what a session reads
/// back from disk and re-checking every row on every load would be a cost for no gain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImagePart {
    /// What the user called it, for the transcript and the compaction placeholder. Empty when a
    /// picture arrives without a name.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    pub mime: String,
    /// `data:<mime>;base64,<…>` — the wire's own spelling of a picture, so nothing has to
    /// reassemble it at request time.
    pub url: String,
    /// What a model that can see said about this picture (`#346`), written once.
    ///
    /// Kept beside the picture rather than in the prompt: a session replayed a week later must not
    /// pay for the same description again, and the prompt for a past turn must not change under the
    /// session that is still talking about it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seen: Option<String>,
}

/// The picture types a message may carry, and how big one may be once decoded.
///
/// Every surface that accepts a picture checks this — the dashboard's composer and the gateway's
/// `image_url` parts alike — because a 40 MB phone photo is a 54 MB data URL that rides in the
/// request body and in every later request's history, and the symptom months later is "the
/// dashboard got slow" (`#346`, `#364`).
pub const PICTURE_TYPES: &[&str] = &["image/png", "image/jpeg", "image/webp", "image/gif"];
pub const MAX_PICTURE_BYTES: usize = 2 * 1024 * 1024;

impl ImagePart {
    /// A picture from a `data:` URL — the wire's own spelling, and the only one that *is* a
    /// picture. A path is a reference the agent resolves with `read_file` (a tool call the user
    /// sees, and a confinement question), and a link is `fetch`; neither is bytes.
    ///
    /// One sentence per refusal, on every surface: two surfaces wording the same refusal
    /// differently is how one bug gets reported twice (`#364`).
    pub fn from_data_url(name: &str, url: &str) -> Result<Self, String> {
        let name = match name.trim() {
            "" => "picture",
            given => given,
        };
        let url = url.trim();
        let Some(rest) = url.strip_prefix("data:") else {
            return Err(format!(
                "{name}: a picture has to be a base64 data: URL; a path or a link is a reference \
                 the agent resolves itself, not a picture"
            ));
        };
        let Some((meta, payload)) = rest.split_once(',') else {
            return Err(format!("{name}: that data URL has no body"));
        };
        let mut bits = meta.split(';');
        let mime = bits.next().unwrap_or("").to_ascii_lowercase();
        if !bits.any(|bit| bit.eq_ignore_ascii_case("base64")) {
            return Err(format!("{name}: only base64 data URLs are accepted"));
        }
        if !PICTURE_TYPES.contains(&mime.as_str()) {
            return Err(format!(
                "{name}: {mime} is not a picture this build can carry ({}). Convert it.",
                PICTURE_TYPES.join(", ")
            ));
        }
        // Three bytes per four base64 characters, rounded up: a bound for a message, not a
        // decoder. The cap is what has to hold, and being a byte out either way does not matter.
        let bytes = payload.len() / 4 * 3 + 3;
        if bytes > MAX_PICTURE_BYTES {
            return Err(format!(
                "{name}: about {} KB, and a picture may be at most {} KB",
                bytes / 1024,
                MAX_PICTURE_BYTES / 1024
            ));
        }
        Ok(Self::new(name, mime, url))
    }

    pub fn new(name: impl Into<String>, mime: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            mime: mime.into(),
            url: url.into(),
            seen: None,
        }
    }

    /// This picture, with the description a seeing model gave of it.
    pub fn with_seen(mut self, text: impl Into<String>) -> Self {
        self.seen = Some(text.into());
        self
    }

    /// What one picture is called in text a model reads when it cannot see it: the compaction
    /// handoff, a transcript line, a refusal sentence.
    pub fn label(&self) -> String {
        let name = if self.name.is_empty() {
            "image"
        } else {
            self.name.as_str()
        };
        format!("[{name} ({})]", self.mime)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    #[serde(default)]
    pub content: Option<String>,
    /// Pictures this message carries (`#346`). Kept apart from `content` so every existing reader
    /// of the text — compaction, memory, the transcript, naming — sees exactly what it saw before
    /// pictures existed, and the wire's parts array is built at request time by `wire_content`.
    /// Skipped when empty, so a text-only message serialises byte-identically to how it always did.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImagePart>,
    /// Reasoning/thinking text emitted by reasoning-capable models. Kept so a backend that
    /// needs it round-tripped in the next request can get it — but only included in the
    /// request body when the profile says the backend wants it.
    #[serde(
        rename = "reasoning_content",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub reasoning: Option<String>,
    /// The finish reason the server reported (`stop`, `tool_calls`, `length`, ...). Metadata,
    /// not wire payload: skipped on serialize so history never echoes a lie about the reply.
    #[serde(skip)]
    pub finish_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// The row's sequence number in the session store, when this message was loaded from one.
    /// Not wire payload and not persisted (the row already carries it): it exists so a compiled
    /// handoff can cite `[#N]` and that ref lands on a real row.
    #[serde(skip)]
    pub seq: Option<u64>,
}

/// Two messages are the same when they say the same thing. `seq` is provenance — the row a
/// message came from — not part of its identity, so a message built in a test equals the same
/// message loaded from a session.
impl PartialEq for Message {
    fn eq(&self, other: &Self) -> bool {
        self.role == other.role
            && self.content == other.content
            && self.reasoning == other.reasoning
            && self.finish_reason == other.finish_reason
            && self.tool_calls == other.tool_calls
            && self.tool_call_id == other.tool_call_id
            && self.images == other.images
    }
}

impl Message {
    pub fn system(text: impl Into<String>) -> Self {
        Self::text(Role::System, text)
    }

    pub fn user(text: impl Into<String>) -> Self {
        Self::text(Role::User, text)
    }

    pub fn assistant(text: impl Into<String>) -> Self {
        Self::text(Role::Assistant, text)
    }

    pub fn assistant_tool_calls(content: Option<String>, calls: Vec<ToolCall>) -> Self {
        Self {
            role: Role::Assistant,
            content,
            reasoning: None,
            finish_reason: None,
            tool_calls: calls,
            tool_call_id: None,
            images: Vec::new(),
            seq: None,
        }
    }

    pub fn tool_result(call_id: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            role: Role::Tool,
            content: Some(text.into()),
            reasoning: None,
            finish_reason: None,
            tool_calls: Vec::new(),
            tool_call_id: Some(call_id.into()),
            images: Vec::new(),
            seq: None,
        }
    }

    /// Attach a picture to this message. Builder-shaped because the usual case is "a user turn
    /// plus what they pasted", and the alternative is every caller spelling out six fields.
    pub fn with_image(mut self, image: ImagePart) -> Self {
        self.images.push(image);
        self
    }

    /// The same message with its pictures removed — what a turn model is sent when the mode says
    /// it must never see bytes (`[vision] mode = "text"`).
    pub fn without_images(mut self) -> Self {
        self.images.clear();
        self
    }

    /// The `content` field as the chat-completions API defines it: a plain string, or — when the
    /// message carries pictures — the array of parts. `None` when the message has neither.
    ///
    /// Only the provider calls this: the store keeps `images` as a key of its own, and a text-only
    /// message is a string here, which is what keeps the wire bytes identical to what they were
    /// before pictures existed (`#346`).
    pub fn wire_content(&self) -> Option<serde_json::Value> {
        if self.images.is_empty() {
            return self.content.clone().map(serde_json::Value::String);
        }
        let mut parts: Vec<serde_json::Value> = Vec::with_capacity(self.images.len() + 1);
        // Text first: the question is what the picture is *for*, and a backend that reads parts in
        // order (most local VLMs do) then reads the prompt before the picture.
        if let Some(text) = self.content.as_ref().filter(|text| !text.is_empty()) {
            parts.push(serde_json::json!({"type": "text", "text": text}));
        }
        for image in &self.images {
            parts.push(serde_json::json!({
                "type": "image_url",
                "image_url": {"url": image.url},
            }));
        }
        Some(serde_json::Value::Array(parts))
    }

    /// What this message says in text, with each picture standing in as `[name (mime)]` and, when
    /// one has already been paid for, the description it was given (`#362`).
    ///
    /// Every reader that has only text — the compaction handoff, the transcript, `session_search`'s
    /// index, the Markdown export, the digest a judgement pass reads — goes through this, so a
    /// picture is never silently dropped from the account of a session, and a compacted turn does
    /// not forget what the picture showed while the description sits unread on the part.
    pub fn text_with_pictures(&self) -> String {
        let mut out = self.content.clone().unwrap_or_default();
        for image in &self.images {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(&image.label());
            if let Some(seen) = image.seen.as_deref().filter(|text| !text.is_empty()) {
                out.push_str(" — ");
                out.push_str(seen);
            }
        }
        out
    }

    fn text(role: Role, text: impl Into<String>) -> Self {
        Self {
            role,
            content: Some(text.into()),
            reasoning: None,
            finish_reason: None,
            tool_calls: Vec::new(),
            tool_call_id: None,
            images: Vec::new(),
            seq: None,
        }
    }
}

#[cfg(test)]
mod picture_tests {
    use super::*;

    /// The whole session history goes through this struct on every request. If adding pictures
    /// changed the JSON of a message with none, every warm prefix cache in the fleet would be
    /// thrown away on upgrade — so this asserts the bytes, not the shape.
    #[test]
    fn a_text_only_message_serialises_exactly_as_it_did_before_pictures_existed() {
        assert_eq!(
            serde_json::to_string(&Message::user("hi")).unwrap(),
            r#"{"role":"user","content":"hi"}"#
        );
        assert_eq!(
            serde_json::to_string(&Message::tool_result("call-1", "ok")).unwrap(),
            r#"{"role":"tool","content":"ok","tool_call_id":"call-1"}"#
        );
    }

    #[test]
    fn a_picture_becomes_an_image_url_part_and_no_key_of_its_own() {
        let m = Message::user("what is this?").with_image(ImagePart::new(
            "shot.png",
            "image/png",
            "data:image/png;base64,AAAA",
        ));
        let content = m.wire_content().expect("pictures make parts");
        assert_eq!(
            content,
            serde_json::json!([
                {"type": "text", "text": "what is this?"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}},
            ])
        );
        // The store's shape is not the wire's: the key stays off the wire entirely.
        let stored = serde_json::to_value(&m).unwrap();
        assert_eq!(stored["images"][0]["name"], "shot.png");
        assert!(stored.get("content").is_some());
    }

    #[test]
    fn a_picture_with_no_words_is_a_parts_array_with_only_the_picture() {
        let mut m = Message::user(String::new());
        m.content = None;
        let m = m.with_image(ImagePart::new(
            "",
            "image/png",
            "data:image/png;base64,AAAA",
        ));
        assert_eq!(
            m.wire_content().unwrap(),
            serde_json::json!([
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}
            ])
        );
    }

    #[test]
    fn an_empty_text_does_not_become_an_empty_text_part() {
        // A text part holding "" is a part some backends reject, and it says nothing.
        let m = Message::user("").with_image(ImagePart::new(
            "a.png",
            "image/png",
            "data:image/png;base64,AAAA",
        ));
        let parts = m.wire_content().unwrap();
        assert_eq!(parts.as_array().unwrap().len(), 1);
        assert_eq!(parts[0]["type"], "image_url");
    }

    #[test]
    fn stripping_the_pictures_leaves_the_words() {
        let m = Message::user("look")
            .with_image(ImagePart::new(
                "a.png",
                "image/png",
                "data:image/png;base64,AAAA",
            ))
            .without_images();
        assert!(m.images.is_empty());
        assert_eq!(m.wire_content().unwrap(), serde_json::json!("look"));
    }

    #[test]
    fn the_text_form_names_each_picture_instead_of_dropping_it() {
        let m = Message::user("look").with_image(ImagePart::new(
            "shot.png",
            "image/png",
            "data:image/png;base64,AAAA",
        ));
        assert_eq!(m.text_with_pictures(), "look [shot.png (image/png)]");
        // Two messages are the same only when they carry the same pictures.
        assert_ne!(Message::user("look"), m);
    }

    /// `#362`: the description is part of what the message says, not a private field on the part.
    /// Every reader that only has text — the handoff, the transcript, the search index — reads
    /// this, so an already-paid-for description cannot fall out of the account of a session.
    #[test]
    fn the_text_form_carries_the_description_the_picture_was_given() {
        let m = Message::user("what is this?").with_image(
            ImagePart::new("shot.png", "image/png", "data:image/png;base64,AAAA")
                .with_seen("a red square with the word STOP"),
        );
        let text = m.text_with_pictures();
        assert!(text.contains("what is this?"), "{text}");
        assert!(text.contains("[shot.png (image/png)]"), "{text}");
        assert!(text.contains("a red square with the word STOP"), "{text}");

        // A picture with no words of its own is not nothing: the label is what says a turn had one.
        let bare = Message::user("").with_image(ImagePart::new(
            "shot.png",
            "image/png",
            "data:image/png;base64,AAAA",
        ));
        assert_eq!(bare.text_with_pictures(), "[shot.png (image/png)]");
    }
}
