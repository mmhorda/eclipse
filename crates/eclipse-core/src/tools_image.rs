//! `view_image`: hand a picture to the model that is reading the answer (`#1190`).
//!
//! A tool result used to be a `String`, so an agent that produced a screenshot, a render, a chart
//! or a scanned page was blind to its own output, and every check had to be a plugin calling a
//! vision model itself. This is the first tool on the other side of that change: it reads a file
//! inside the workspace, checks the bytes really are a picture, and returns it as part of the
//! result. The model sees it on the next request; nothing here calls a vision model.
//!
//! Two refusals are deliberate. A file is judged by its bytes, not its extension — and by the same
//! function the attach path uses, so a tool cannot hand the model something `eclipse run --image`
//! would have refused. A picture over the wire limit is refused rather than shrunk: a tool that
//! silently re-encoded would hand the model something other than the file the run produced.

use crate::message::ImagePart;
use crate::tools::{
    confine_read, path_facts_in, str_arg, CallScope, ReadRoots, Tool, ToolError, ToolOutput,
};
use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::io::AsyncReadExt;

/// The `view_image` tool: a picture from any directory this run may read (`#1348`).
pub struct ViewImage {
    roots: ReadRoots,
}

impl ViewImage {
    pub(crate) fn new(roots: ReadRoots) -> Self {
        Self { roots }
    }

    async fn answer(&self, args: Value) -> Result<ToolOutput, ToolError> {
        let path = confine_read(self.roots.as_slice(), str_arg(&args, "path")?)?;
        let fail = |e: std::io::Error| ToolError::Failed(format!("{}: {e}", path.display()));
        // `#1288`: the description promises `MAX_PICTURE_BYTES`, while `ImagePart` only enforces
        // the 32 MiB upload ceiling — so a 20 MiB screenshot was read whole, base64-encoded and
        // carried in every later request. Refuse before reading, and name both numbers: the model
        // can act on a number, and it cannot act on a silent downscale.
        let limit = crate::message::MAX_PICTURE_BYTES;
        let refuse = |size: u64| {
            ToolError::Failed(format!(
                "{}: {size} bytes is past the {limit} bytes ({} MiB) a picture may be; nothing was attached",
                path.display(),
                limit / (1024 * 1024)
            ))
        };
        let size = tokio::fs::metadata(&path).await.map_err(fail)?.len();
        if size > limit as u64 {
            return Err(refuse(size));
        }
        // The file can grow between the check and the read; bound the read itself instead of
        // trusting the metadata.
        let mut bytes = Vec::new();
        tokio::fs::File::open(&path)
            .await
            .map_err(fail)?
            .take(limit as u64 + 1)
            .read_to_end(&mut bytes)
            .await
            .map_err(fail)?;
        if bytes.len() > limit {
            return Err(refuse(bytes.len() as u64));
        }
        let (mime, _) = crate::attachments::kind("", &bytes).map_err(ToolError::Failed)?;
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "picture".to_string());
        let image = ImagePart::from_bytes(&name, mime, &bytes).map_err(ToolError::Failed)?;
        // A header read, not a decode: the number is only there to tell the model what it has.
        let shape = match crate::attachments::dimensions(&bytes) {
            Some((w, h)) => format!("{w}×{h}, "),
            None => String::new(),
        };
        Ok(ToolOutput {
            text: format!(
                "{} ({} bytes, {mime}, {shape}{} KiB) — the picture is attached to this result.",
                path.display(),
                bytes.len(),
                bytes.len().div_ceil(1024)
            ),
            images: vec![image],
        })
    }
}

#[async_trait]
impl Tool for ViewImage {
    fn name(&self) -> &str {
        "view_image"
    }

    fn description(&self) -> &str {
        "Look at a picture this run may read — in the workspace, or an attachment's original whose \
         path the turn names: PNG, JPEG, WebP or GIF, at most 2 MiB. Point it at a screenshot, a \
         render or a chart the run produced and the picture comes back with the result, so the next \
         turn can read it. The text gives the path, the type, the pixel size and the weight; a file \
         that is not one of those four types is refused by its bytes."
    }

    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{
            "path":{"type":"string","description":"Path relative to the workspace, or an absolute path under a directory this run may read"}
        },"required":["path"]})
    }

    fn describe_call(&self, args: &Value) -> String {
        format!("look at {}", args["path"].as_str().unwrap_or("?"))
    }

    fn facts(&self, args: &Value) -> Vec<String> {
        path_facts_in(self.roots.as_slice(), args.get("path"))
    }

    /// Text-only callers get the description of the picture, never a claim that the model saw it.
    async fn call(&self, args: Value) -> Result<String, ToolError> {
        Ok(self.answer(args).await?.text)
    }

    async fn call_output(
        &self,
        args: Value,
        _scope: &CallScope<'_>,
    ) -> Result<ToolOutput, ToolError> {
        self.answer(args).await
    }
}

/// Registered wherever `read_file` is: it reads a file, confined the same way, under the same
/// policy. A workspace that refuses reads has nothing to look at.
pub fn register(
    registry: &mut crate::tools::ToolRegistry,
    roots: ReadRoots,
    policy: crate::config::Policy,
) {
    registry.register(std::sync::Arc::new(ViewImage::new(roots)), policy);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 1×1 PNG, as bytes: the smallest thing that is genuinely a picture to the type check.
    fn png() -> Vec<u8> {
        crate::message::decode_base64(
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==",
        )
        .expect("the fixture is base64")
    }

    #[tokio::test]
    async fn view_image_hands_back_the_picture_it_read() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("shot.png"), png()).unwrap();
        let tool = ViewImage::new(ReadRoots::new(tmp.path(), []));
        let out = tool
            .answer(json!({"path": "shot.png"}))
            .await
            .expect("the file is a picture");
        assert_eq!(out.images.len(), 1);
        assert_eq!(out.images[0].mime, "image/png");
        assert!(out.images[0].url.starts_with("data:image/png;base64,"));
        // The text has to say what the model is looking at: the size is read from the header.
        assert!(out.text.contains("1×1"), "{}", out.text);
        assert!(out.text.contains("shot.png"), "{}", out.text);
    }

    /// `#1348`: the picture a message names lives in the store, outside the workspace — and the tool
    /// that exists to look at it has to open it there. This is the exact call that failed on a real
    /// turn: `view_image` on the path the turn's own text printed.
    #[tokio::test]
    async fn view_image_reads_a_picture_under_a_read_root() {
        let ws = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let kept = store.path().join("37ce0a3b-image.png");
        std::fs::write(&kept, png()).unwrap();
        let tool = ViewImage::new(ReadRoots::new(ws.path(), [store.path().to_path_buf()]));
        let out = tool
            .answer(json!({"path": kept.display().to_string()}))
            .await
            .expect("the original is under a read root");
        assert_eq!(out.images.len(), 1);
        assert!(out.text.contains("image.png"), "{}", out.text);
    }

    /// The answer has to survive the dispatcher: `dispatch` is what the loop calls, and a field
    /// that only existed on the private path would be a picture the model never sees.
    #[tokio::test]
    async fn a_picture_survives_the_dispatcher() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("shot.png"), png()).unwrap();
        let mut registry = crate::tools::ToolRegistry::new(4096);
        register(
            &mut registry,
            ReadRoots::new(tmp.path(), []),
            crate::config::Policy::Allow,
        );
        let out = registry
            .dispatch(
                "view_image",
                r#"{"path":"shot.png"}"#,
                &crate::tools::AllowAll,
            )
            .await;
        assert!(!out.is_error, "{}", out.output);
        assert_eq!(out.images.len(), 1);
        let wire = crate::message::Message::tool_result_with("c1", out.output, out.images)
            .wire_content()
            .expect("a result with a picture has content");
        let parts = wire
            .as_array()
            .expect("a picture makes the content an array");
        assert_eq!(parts[0]["type"], "text");
        assert_eq!(parts[1]["type"], "image_url");
        assert!(parts[1]["image_url"]["url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,"));
    }

    #[tokio::test]
    async fn view_image_refuses_bytes_that_are_not_a_picture() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("notes.png"),
            b"this is text with a picture's name",
        )
        .unwrap();
        let tool = ViewImage::new(ReadRoots::new(tmp.path(), []));
        let err = tool
            .answer(json!({"path": "notes.png"}))
            .await
            .expect_err("an extension is not a type");
        assert!(err.to_string().contains("not a picture"), "{err}");
    }

    #[tokio::test]
    async fn view_image_will_not_read_outside_the_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let tool = ViewImage::new(ReadRoots::new(&tmp.path().join("work"), []));
        std::fs::create_dir_all(tmp.path().join("work")).unwrap();
        let err = tool
            .answer(json!({"path": "../../etc/passwd"}))
            .await
            .expect_err("the path escapes the workspace");
        assert!(
            err.to_string()
                .contains("outside every directory this run may read"),
            "{err}"
        );
    }

    /// `#1288`: the description promises 2 MiB and `ImagePart` only guards the 32 MiB upload
    /// ceiling, so a 20 MiB screenshot was read whole, base64-encoded and carried in every later
    /// request. The refusal names the file's size and the limit: the model can act on a number.
    #[tokio::test]
    async fn view_image_refuses_a_picture_past_the_limit_it_advertises() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("huge.png");
        let mut file = std::fs::File::create(&path).unwrap();
        std::io::Write::write_all(&mut file, &png()).unwrap();
        // Sparse: the file reports the size without a tmpfs ever holding those bytes.
        file.set_len(3 * 1024 * 1024).unwrap();
        drop(file);
        let tool = ViewImage::new(ReadRoots::new(tmp.path(), []));
        let err = tool
            .answer(json!({"path": "huge.png"}))
            .await
            .expect_err("the file is past the picture limit");
        let said = err.to_string();
        assert!(
            said.contains(&(3 * 1024 * 1024).to_string()),
            "the file's size is named: {said}"
        );
        assert!(
            said.contains(&crate::message::MAX_PICTURE_BYTES.to_string()),
            "the limit is named: {said}"
        );
    }

    /// Under the ceiling the picture still attaches: the refusal is a limit, not a downscale.
    #[tokio::test]
    async fn a_picture_under_the_limit_still_attaches() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("shot.png");
        let mut file = std::fs::File::create(&path).unwrap();
        std::io::Write::write_all(&mut file, &png()).unwrap();
        file.set_len((crate::message::MAX_PICTURE_BYTES / 2) as u64)
            .unwrap();
        drop(file);
        let tool = ViewImage::new(ReadRoots::new(tmp.path(), []));
        let out = tool
            .answer(json!({"path": "shot.png"}))
            .await
            .expect("half the limit is a picture the tool may carry");
        assert_eq!(out.images.len(), 1);
    }

    /// The number in the description is the number the tool enforces — a prose promise that drifts
    /// from the constant is a promise the model cannot trust.
    #[test]
    fn the_description_names_the_limit_the_tool_enforces() {
        let tool = ViewImage::new(ReadRoots::new(&std::env::temp_dir(), []));
        let limit = crate::message::MAX_PICTURE_BYTES / (1024 * 1024);
        assert!(
            tool.description().contains(&format!("at most {limit} MiB")),
            "the description must advertise the limit it enforces: {}",
            tool.description()
        );
    }
}
