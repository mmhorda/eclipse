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
use crate::tools::{confine, path_facts, str_arg, CallScope, Tool, ToolError, ToolOutput};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// The `view_image` tool, confined to one workspace.
pub struct ViewImage {
    root: PathBuf,
}

impl ViewImage {
    pub(crate) fn new(root: PathBuf) -> Self {
        Self { root }
    }

    async fn answer(&self, args: Value) -> Result<ToolOutput, ToolError> {
        let path = confine(&self.root, str_arg(&args, "path")?)?;
        let fail = |e: std::io::Error| ToolError::Failed(format!("{}: {e}", path.display()));
        let bytes = tokio::fs::read(&path).await.map_err(fail)?;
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
        "Look at a picture inside the workspace: PNG, JPEG, WebP or GIF, at most 2 MiB. Point it at \
         a screenshot, a render or a chart the run produced and the picture comes back with the \
         result, so the next turn can read it. The text gives the path, the type, the pixel size \
         and the weight; a file that is not one of those four types is refused by its bytes."
    }

    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{
            "path":{"type":"string","description":"Path relative to the workspace"}
        },"required":["path"]})
    }

    fn describe_call(&self, args: &Value) -> String {
        format!("look at {}", args["path"].as_str().unwrap_or("?"))
    }

    fn facts(&self, args: &Value) -> Vec<String> {
        path_facts(&self.root, args.get("path"))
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
    workspace: &Path,
    policy: crate::config::Policy,
) {
    registry.register(
        std::sync::Arc::new(ViewImage::new(workspace.to_path_buf())),
        policy,
    );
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
        let tool = ViewImage::new(tmp.path().to_path_buf());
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

    /// The answer has to survive the dispatcher: `dispatch` is what the loop calls, and a field
    /// that only existed on the private path would be a picture the model never sees.
    #[tokio::test]
    async fn a_picture_survives_the_dispatcher() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("shot.png"), png()).unwrap();
        let mut registry = crate::tools::ToolRegistry::new(4096);
        register(&mut registry, tmp.path(), crate::config::Policy::Allow);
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
        let tool = ViewImage::new(tmp.path().to_path_buf());
        let err = tool
            .answer(json!({"path": "notes.png"}))
            .await
            .expect_err("an extension is not a type");
        assert!(err.to_string().contains("not a picture"), "{err}");
    }

    #[tokio::test]
    async fn view_image_will_not_read_outside_the_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let tool = ViewImage::new(tmp.path().join("work"));
        std::fs::create_dir_all(tmp.path().join("work")).unwrap();
        let err = tool
            .answer(json!({"path": "../../etc/passwd"}))
            .await
            .expect_err("the path escapes the workspace");
        assert!(err.to_string().contains("outside the workspace"), "{err}");
    }
}
