//! Built-in generation tools: `generate_image` (`#1850`), `generate_video` (`#1851`) and
//! `generate_music` (`#1852`).
//!
//! Registered only when `[generation] comfyui` names a route — an empty key is a build with no
//! generation, never a tool whose every call fails, the same rule `[audio]` follows (`#648`).
//!
//! The tool is thin on purpose: the graph, the canvases and the knobs live in a template file
//! (`comfy::Template`), and everything it knows about ComfyUI lives in `comfy::Renderer`. What is
//! here is the tool contract — arguments, workspace confinement, the file it writes, and the
//! hand-off line a chat surface draws the picture from.

use crate::comfy::{prompt_slug, seed_now, Renderer};
use crate::config::{Config, EnvFn};
use crate::tools::{ReadRoots, Tool, ToolError, ToolRegistry};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Read one picture argument through the read roots (`#1851`, `#1868`): the path is confined, the
/// size is checked from `metadata` *before* the read (the read roots include the inbox and the
/// workspace, so the file is not necessarily a picture — a mistaken multi-gigabyte path used to be
/// pulled into memory whole), and the bytes come back with the path so a caller can look at them
/// before spending an upload.
async fn read_picture(
    renderer: &Renderer,
    roots: &crate::tools::ReadRoots,
    args: &Value,
    key: &str,
) -> Result<Option<(PathBuf, Vec<u8>)>, ToolError> {
    let Some(raw) = crate::tools::opt_str_arg(args, key)?
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };
    let path = crate::tools::confine_read(roots.as_slice(), raw)
        .map_err(|e| ToolError::Failed(format!("`{key}`: {e}")))?;
    let meta = tokio::fs::metadata(&path).await.map_err(|e| {
        ToolError::Failed(format!("cannot read `{key}` at `{}`: {e}", path.display()))
    })?;
    if !meta.is_file() {
        return Err(ToolError::Failed(format!(
            "`{key}` at `{}` is not a file",
            path.display()
        )));
    }
    if meta.len() > renderer.max_bytes as u64 {
        return Err(ToolError::Failed(format!(
            "`{key}` is {} bytes, over the {}-byte `[generation] max_bytes` ceiling — pass a \
             picture, not the file you meant",
            meta.len(),
            renderer.max_bytes
        )));
    }
    // `#2844`: the metadata gate above is advisory — the file can grow, or be swapped, between it
    // and the read, and `tokio::fs::read` pulled however many bytes were there. Bound the read
    // itself the way `#2659` does in `tools_audio.rs` and `ViewImage` does in `tools_image.rs`.
    let bytes = {
        use tokio::io::AsyncReadExt;
        let mut bytes = Vec::new();
        tokio::fs::File::open(&path)
            .await
            .map_err(|e| {
                ToolError::Failed(format!("cannot read `{key}` at `{}`: {e}", path.display()))
            })?
            .take(renderer.max_bytes as u64 + 1)
            .read_to_end(&mut bytes)
            .await
            .map_err(|e| {
                ToolError::Failed(format!("cannot read `{key}` at `{}`: {e}", path.display()))
            })?;
        if bytes.len() > renderer.max_bytes {
            return Err(ToolError::Failed(format!(
                "`{key}` is {} bytes, over the {}-byte `[generation] max_bytes` ceiling — pass a \
                 picture, not the file you meant",
                bytes.len(),
                renderer.max_bytes
            )));
        }
        bytes
    };
    Ok(Some((path, bytes)))
}

/// Stage one picture on the server and answer the name it is stored under. The server keeps the
/// name, so it has to be a safe one: the tool's own prefix and a random suffix, never the caller's
/// string.
async fn upload_picture(
    renderer: &Renderer,
    path: &Path,
    bytes: &[u8],
    key: &str,
) -> Result<String, ToolError> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .filter(|e| matches!(e.as_str(), "png" | "jpg" | "jpeg" | "webp"))
        .unwrap_or_else(|| "png".to_string());
    let name = format!(
        "eclipse-{key}-{}.{ext}",
        crate::token::random_hex(6).unwrap_or_else(|_| "000000".into())
    );
    renderer
        .upload_image(bytes.to_vec(), &name)
        .await
        .map_err(ToolError::Failed)
}

/// The template `comfy::render_image` will load for this request (`#2358`), resolved here so the
/// tool can validate it *before* it uploads a source picture. The rule is `render_image`'s: an
/// explicit `model` wins, an edit adds the `-edit` suffix to it, and the configured model is the
/// fallback — with the same suffix when the call is an edit.
fn image_template_stem(renderer: &Renderer, model: Option<&str>, editing: bool) -> String {
    let configured = renderer.image.model.trim();
    let configured = if configured.is_empty() {
        crate::config::DEFAULT_IMAGE_MODEL
    } else {
        configured
    };
    let edit = crate::comfy::EDIT_SUFFIX;
    match model.map(str::trim) {
        Some(name) if !name.is_empty() && editing && !name.ends_with(edit) => {
            format!("{name}{edit}")
        }
        Some(name) if !name.is_empty() => name.to_string(),
        _ if editing && !configured.ends_with(edit) => format!("{configured}{edit}"),
        _ => configured.to_string(),
    }
}

/// The template `comfy::render_video` will load for this request (`#2358`), resolved here for the
/// same reason as [`image_template_stem`]. `mode` is `VideoRequest::mode` (`plain`, `i2v`,
/// `firstlast`, `ref2v`), which the tool knows from which frame arguments were given.
fn video_template_stem(renderer: &Renderer, model: Option<&str>, mode: &str) -> String {
    let configured = renderer.video.model.trim();
    let configured = if configured.is_empty() {
        crate::config::DEFAULT_VIDEO_MODEL
    } else {
        configured
    };
    match model.map(str::trim) {
        Some(name) if !name.is_empty() => name.to_string(),
        _ if mode == "plain" => configured.to_string(),
        _ => format!("{configured}-{mode}"),
    }
}

/// The `generate_image` tool: one picture per call, written inside the workspace.
pub struct GenerateImageTool {
    renderer: Arc<Renderer>,
    root: PathBuf,
    /// `#1868`: the source picture of an edit is read through the same read roots as the video
    /// lane's first frame — the workspace and the attachment inbox, and nothing else.
    roots: crate::tools::ReadRoots,
    models: Vec<String>,
    aspects: Vec<String>,

    /// The `[generation.gpu]` pair (`#1853`); `None` when neither command is set.
    hook: Option<Arc<dyn crate::comfy::RenderHook>>,
    description: String,
}

impl GenerateImageTool {
    pub fn new(renderer: Arc<Renderer>, root: PathBuf, roots: crate::tools::ReadRoots) -> Self {
        let models = crate::comfy::Template::models_in(&renderer.template_dir, "image");
        let aspects: Vec<String> = renderer.image.aspect_buckets.keys().cloned().collect();
        let description = format!(
            "Generate a picture from a text prompt on the local ComfyUI (route `{}`), or edit an \
             existing one by passing `image`. Writes a PNG inside the workspace and returns its \
             path plus the `MEDIA:` line a chat surface draws. An edit keeps the source's own \
             canvas and composition: describe the change, not the whole picture. Renders take \
             minutes, not seconds. Models: {}. Canvases (text-to-image only): {}.",
            renderer.route.route_name,
            models.join(", "),
            aspects.join(", ")
        );
        Self {
            renderer,
            root,
            roots,
            models,
            aspects,
            hook: None,
            description,
        }
    }

    /// Attach the evict/hand-back pair, so a render on a shared card frees it first.
    pub fn with_hook(mut self, hook: Option<Arc<dyn crate::comfy::RenderHook>>) -> Self {
        self.hook = hook;
        self
    }
}

#[async_trait]
impl Tool for GenerateImageTool {
    fn name(&self) -> &str {
        "generate_image"
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Value {
        let mut properties = json!({
            "prompt": {
                "type": "string",
                "description": "What the picture should show, in natural language."
            },
            "aspect": {
                "type": "string",
                "description": "Canvas bucket (default \"landscape\").",
                "default": "landscape"
            },
            "seed": {
                "type": "integer",
                "description": "Optional seed; the same seed and prompt reproduce the same picture."
            },
            "image": {
                "type": "string",
                "description": "Optional path to a source picture (workspace or an attachment the install can read, PNG/JPEG/WebP). With it the call is an instruction edit of that picture; without it, text-to-image."
            },
            "path": {
                "type": "string",
                "description": "Optional output file path inside the workspace. Defaults to a new file named from the prompt."
            }
        });
        // The enums are derived from what is on disk and in the config, so a dropped template
        // appears in the schema with no code change.
        if !self.aspects.is_empty() {
            properties["aspect"]["enum"] = json!(self.aspects);
        }
        if !self.models.is_empty() {
            properties["model"] = json!({
                "type": "string",
                "description": "Optional workflow template (file stem under the image template directory). Defaults to `[generation.image] model`.",
                "enum": self.models,
            });
        }
        json!({
            "type": "object",
            "properties": properties,
            "required": ["prompt"]
        })
    }

    fn describe_call(&self, args: &Value) -> String {
        let aspect = args
            .get("aspect")
            .and_then(Value::as_str)
            .unwrap_or("landscape");
        let model = args
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or(self.renderer.image.model.as_str());
        let prompt = args
            .get("prompt")
            .and_then(Value::as_str)
            .unwrap_or_default();
        format!(
            "generate_image ({model}, {aspect}): {}",
            crate::tools::truncate(prompt.trim().to_string(), 80)
        )
    }

    async fn call(&self, args: Value) -> Result<String, ToolError> {
        let prompt = crate::tools::str_arg(&args, "prompt")?;
        let prompt = prompt.trim();
        if prompt.is_empty() {
            return Err(ToolError::InvalidArgs(
                "`prompt` is required and cannot be empty".into(),
            ));
        }
        // `#1868`: the two modes are decided by the arguments, before anything is read or dialled.
        let wants_aspect = args.get("aspect").and_then(Value::as_str).is_some();
        let wants_image =
            crate::tools::opt_str_arg(&args, "image")?.is_some_and(|v| !v.trim().is_empty());
        let aspect = crate::tools::opt_str_arg(&args, "aspect")?
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("landscape")
            .to_string();
        let model = crate::tools::opt_str_arg(&args, "model")?
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let seed = match args.get("seed") {
            Some(Value::Number(n)) => n.as_u64().ok_or_else(|| {
                ToolError::InvalidArgs(format!("`seed` must be a non-negative integer, got {n}"))
            })?,
            Some(Value::Null) | None => seed_now(),
            Some(other) => {
                return Err(ToolError::InvalidArgs(format!(
                    "`seed` must be an integer, got {other}"
                )))
            }
        };

        // Confinement happens before the render: a path outside the workspace is refused without
        // spending four minutes of GPU time to find out.
        let requested = crate::tools::opt_str_arg(&args, "path")?
            .map(str::trim)
            .filter(|s| !s.is_empty());
        // `#1952`: a newline here would forge the `MEDIA:` line the answer carries (`speak` refuses
        // the same thing), so it is refused before a render is spent.
        if let Some(p) = requested {
            check_media_arg(p, "generate_image")?;
        }
        let (dest, display) = match requested {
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
                let suffix = crate::token::random_hex(4).unwrap_or_else(|_| "0000".into());
                let name = format!("image-{}-{suffix}.png", prompt_slug(prompt));
                (self.root.join(&name), name)
            }
        };
        if tokio::fs::symlink_metadata(&dest).await.is_ok() {
            return Err(ToolError::Failed(format!(
                "`{display}` already exists: `generate_image` does not overwrite a file. Pick \
                 another name, or delete it first"
            )));
        }

        // `#1868`: with a source picture the call is an edit, and an edit takes its canvas from
        // that picture — a bucket would centre-crop the composition, so asking for both is a
        // caller mistake rather than a preference to resolve silently. Both checks come before the
        // upload: a refusal that has already pushed 20 MB to the server is not a refusal.
        if wants_aspect && wants_image {
            return Err(ToolError::InvalidArgs(format!(
                "`aspect` and `image` are two different modes: an edit keeps the source picture's \
                 canvas (`{aspect}` would crop it). Drop `aspect`."
            )));
        }
        if !wants_image
            && model
                .as_deref()
                .is_some_and(|name| name.ends_with(crate::comfy::EDIT_SUFFIX))
        {
            return Err(ToolError::InvalidArgs(
                "`model` names an edit template and no `image` was given: an edit needs the \
                 picture it edits"
                    .into(),
            ));
        }
        let mut request =
            crate::comfy::ImageRequest::new(prompt, &aspect, seed).with_model(model.as_deref());
        // `#2358`: the template is read before the source picture is uploaded. `render_image` used
        // to be the first thing to read it, so a `model` whose file is missing or does not parse
        // was refused after the picture had been posted to `/upload/image` — and `comfy.rs` has no
        // input-deletion endpoint to clear it with. `render_image` loads it again; this is the same
        // file, checked while nothing has been spent.
        crate::comfy::Template::load(
            &self.renderer.template_dir,
            "image",
            &image_template_stem(&self.renderer, model.as_deref(), wants_image),
        )
        .map_err(ToolError::Failed)?;
        if let Some((path, bytes)) =
            read_picture(&self.renderer, &self.roots, &args, "image").await?
        {
            // The canvas is read from the file, before the upload: a file that is not a picture is
            // refused here rather than after 20 MB went over the wire.
            let dims = crate::comfy::image_dims(&bytes).ok_or_else(|| {
                ToolError::Failed(
                    "`image` is not a PNG, JPEG or WebP this build can size — an edit needs the \
                     source's canvas before it can build the graph"
                        .to_string(),
                )
            })?;
            let reference = upload_picture(&self.renderer, &path, &bytes, "image").await?;
            request = request.with_reference(&reference, dims);
        }
        let rendered = self
            .renderer
            .render_image(&request, self.hook.clone())
            .await
            .map_err(ToolError::Failed)?;

        // `#1953`: the directory, the lock, the existence re-check and the write all live in
        // `land`, after the render — the check above only saves the render when it can.
        land(
            &dest,
            &rendered.bytes,
            &display,
            &self.root,
            "generate_image",
        )
        .await?;

        let abs = media_path(&dest, &display, "generate_image").await?;
        let warning = if rendered.warnings.is_empty() {
            String::new()
        } else {
            format!("\nwarning: {}", rendered.warnings.join("; "))
        };
        Ok(format!(
            "wrote `{display}` ({} bytes, {}x{}, prompt `{}`){warning}\nMEDIA:{}",
            rendered.bytes.len(),
            rendered.final_dims.0,
            rendered.final_dims.1,
            rendered.prompt_id,
            abs
        ))
    }
}

/// Write `bytes` to `dest` through a `.part` sibling, so a crash leaves no half file.
///
/// `#1953`: the existence check that runs before the render cannot be trusted by the time the bytes
/// arrive — a render takes minutes — so the edit lock, the re-check, the re-resolution of the
/// parent and the write all happen here, after it, exactly as `speak` does
/// (`tools_audio.rs::land_bytes`). `rename` used to replace a file a concurrent call had planted,
/// and both `tokio::fs::write` and `rename` followed a symlink swapped in during the render;
/// `create_new` on the temporary path and the canonicalized parent close that.
async fn land(
    dest: &Path,
    bytes: &[u8],
    display: &str,
    root: &Path,
    tool: &str,
) -> Result<(), ToolError> {
    // Not held across the render: that would serialise every generation behind the slowest one.
    let _edit = crate::tools::lock_for_edit(dest).await;
    if tokio::fs::symlink_metadata(dest).await.is_ok() {
        return Err(ToolError::Failed(format!(
            "`{display}` already exists: `{tool}` does not overwrite a file. Pick another name, \
             or delete it first"
        )));
    }
    let parent = dest
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| root.to_path_buf());
    // `#2120`: `create_dir_all` used to run before the parent was canonicalized, so a directory
    // swapped for a link during the render had the new subdirectories created on the far side and
    // the check only reported the escape afterwards. The deepest existing ancestor is proved
    // inside the workspace first; the parent is still re-resolved below, for the write itself.
    crate::tools::create_dir_all_confined(&parent, root)
        .await
        .map_err(|e| {
            ToolError::Failed(format!("cannot create the directory for `{display}`: {e}"))
        })?;
    let resolved_parent = tokio::fs::canonicalize(&parent).await.map_err(|e| {
        ToolError::Failed(format!("cannot resolve the directory for `{display}`: {e}"))
    })?;
    if !resolved_parent.starts_with(root) {
        return Err(ToolError::Failed(format!(
            "`{display}` now resolves outside workspace `{}` (its parent is `{}`); `{tool}` writes \
             inside the workspace only",
            root.display(),
            resolved_parent.display()
        )));
    }
    let landed = match dest.file_name() {
        Some(name) => resolved_parent.join(name),
        None => {
            return Err(ToolError::Failed(format!(
                "`{display}` has no file name to write"
            )))
        }
    };
    let temp = landed.with_extension(format!(
        "part{}",
        crate::token::random_hex(4).unwrap_or_else(|_| "0000".into())
    ));
    let body = bytes.to_vec();
    let label = display.to_string();
    // One blocking closure for the create-exclusive write, the rename and the cleanup, as
    // `tools::replace_file` does: a cancelled future must not leave a `.part` behind (`#1889`).
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        use std::io::Write;
        let cleanup = |temp: &Path| {
            let _ = std::fs::remove_file(temp);
        };
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .map_err(|e| format!("cannot write `{label}`: {e}"))?;
        if let Err(e) = file.write_all(&body) {
            drop(file);
            cleanup(&temp);
            return Err(format!("cannot write `{label}`: {e}"));
        }
        drop(file);
        if let Err(e) = std::fs::rename(&temp, &landed) {
            cleanup(&temp);
            return Err(format!("cannot write `{label}`: {e}"));
        }
        Ok(())
    })
    .await
    .map_err(|e| ToolError::Failed(format!("cannot write `{display}`: {e}")))?
    .map_err(ToolError::Failed)
}

/// The absolute path a result's `MEDIA:` line names (`#1952`): canonicalized, and refused when it
/// carries a newline that would forge a second line of the answer. `path` is checked the same way
/// before a render starts, so this only catches a name a directory component added.
async fn media_path(dest: &Path, display: &str, tool: &str) -> Result<String, ToolError> {
    let absolute = tokio::fs::canonicalize(dest)
        .await
        .unwrap_or_else(|_| dest.to_path_buf());
    let abs = absolute.display().to_string();
    if abs.contains('\n') || abs.contains('\r') {
        return Err(ToolError::Failed(format!(
            "`{display}` resolved to a path that cannot be written on one `MEDIA:` line, so \
             `{tool}` cannot hand it back"
        )));
    }
    Ok(abs)
}

/// `#1952`: the answer carries the output path on a `MEDIA:` line, so a newline in the caller's
/// `path` would forge one and `deliver::files` would read it as an attachment. The same refusal
/// `speak` makes, before any render is spent.
fn check_media_arg(p: &str, tool: &str) -> Result<(), ToolError> {
    if p.contains('\n') || p.contains('\r') {
        return Err(ToolError::InvalidArgs(format!(
            "`path` must be a single line — a newline in it would break the `MEDIA:` line \
             `{tool}` carries"
        )));
    }
    Ok(())
}

/// The `generate_video` tool (`#1851`): one clip per call, on the same cards as the pictures.
pub struct GenerateVideoTool {
    renderer: Arc<Renderer>,
    root: PathBuf,
    roots: crate::tools::ReadRoots,
    models: Vec<String>,
    /// The lane's own deadline, so the reply can say what the wait was bounded by.
    timeout_secs: u64,
    hook: Option<Arc<dyn crate::comfy::RenderHook>>,
    description: String,
}

impl GenerateVideoTool {
    pub fn new(renderer: Arc<Renderer>, root: PathBuf, roots: crate::tools::ReadRoots) -> Self {
        let models = crate::comfy::Template::models_in(&renderer.template_dir, "video");
        let (width, height) = (renderer.video.width, renderer.video.height);
        let description = format!(
            "Render a short video clip on the local ComfyUI (MiniMax H3, joint audio+video). \
             {width}x{height} at {} fps; `duration_s` is 1..15 and a clip takes minutes — a long \
             one takes the better part of an hour. Optionally condition on a first frame \
             (`image`), a first and last frame (`image` + `last_image`), or keep a subject's \
             identity from one reference picture (`ref_image`) — name it in the prompt as \
             `<Picture 1>` and describe the shot. The file is written into the workspace and \
             handed back as a MEDIA line.",
            renderer.video.fps
        );
        Self {
            timeout_secs: renderer.video.timeout_secs,
            renderer,
            root,
            roots,
            models,
            hook: None,
            description,
        }
    }

    pub fn with_hook(mut self, hook: Option<Arc<dyn crate::comfy::RenderHook>>) -> Self {
        self.hook = hook;
        self
    }

    /// Post one picture `read_picture` has already read and checked, answering the name the server
    /// stores it under. All three keys of a call are read before any is posted (`#2016`).
    async fn upload(
        &self,
        picture: Option<(PathBuf, Vec<u8>)>,
        key: &str,
    ) -> Result<Option<String>, ToolError> {
        match picture {
            Some((path, bytes)) => Ok(Some(
                upload_picture(&self.renderer, &path, &bytes, key).await?,
            )),
            None => Ok(None),
        }
    }
}

#[async_trait]
impl Tool for GenerateVideoTool {
    fn name(&self) -> &str {
        "generate_video"
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Value {
        let mut properties = json!({
            "prompt": {
                "type": "string",
                "description": "What happens in the clip, in natural language. H3 also renders the sound, so describe it if it matters."
            },
            "duration_s": {
                "type": "integer",
                "description": "Clip length in seconds, 1..15. Defaults to `[generation.video] duration`.",
                "minimum": 1,
                "maximum": 15
            },
            "image": {
                "type": "string",
                "description": "Optional path to a first frame (workspace or an attachment the install can read): the clip starts from it."
            },
            "last_image": {
                "type": "string",
                "description": "Optional path to a last frame; requires `image`. The clip is the motion between the two."
            },
            "ref_image": {
                "type": "string",
                "description": "Optional path to a reference picture: the clip keeps that subject's identity (face, hair, wardrobe) instead of starting from it. Cannot be combined with `image` or `last_image`; name it in the prompt as `<Picture 1>`."
            },
            "seed": {
                "type": "integer",
                "description": "Optional seed; the same seed and prompt reproduce the same clip."
            },
            "path": {
                "type": "string",
                "description": "Optional output file path inside the workspace (.mp4). Defaults to a new file named from the prompt."
            }
        });
        if !self.models.is_empty() {
            properties["model"] = json!({
                "type": "string",
                "description": "Optional video template (file stem under the video template directory). Defaults to `[generation.video] model`, plus the mode's suffix.",
                "enum": self.models,
            });
        }
        json!({
            "type": "object",
            "properties": properties,
            "required": ["prompt"]
        })
    }

    fn describe_call(&self, args: &Value) -> String {
        let seconds = args
            .get("duration_s")
            .and_then(Value::as_u64)
            .unwrap_or(self.renderer.video.duration as u64);
        let prompt = args
            .get("prompt")
            .and_then(Value::as_str)
            .unwrap_or_default();
        format!(
            "generate_video ({seconds}s): {}",
            crate::tools::truncate(prompt.trim().to_string(), 80)
        )
    }

    async fn call(&self, args: Value) -> Result<String, ToolError> {
        let prompt = crate::tools::str_arg(&args, "prompt")?;
        let prompt = prompt.trim().to_string();
        if prompt.is_empty() {
            return Err(ToolError::InvalidArgs(
                "`prompt` is required and cannot be empty".into(),
            ));
        }
        // The range is checked here, before anything is staged or dialled: the Hermes music plugin
        // once held a shared card for hours because a nonsense duration reached the queue.
        let seconds = match args.get("duration_s") {
            Some(Value::Number(n)) => {
                let asked = n.as_u64().ok_or_else(|| {
                    ToolError::InvalidArgs(format!(
                        "`duration_s` must be a whole number of seconds, got {n}"
                    ))
                })?;
                if !(1..=crate::config::MAX_VIDEO_SECONDS as u64).contains(&asked) {
                    return Err(ToolError::InvalidArgs(format!(
                        "`duration_s` is {asked}s: the model renders 1..{}s per clip; a longer \
                         piece is several clips",
                        crate::config::MAX_VIDEO_SECONDS
                    )));
                }
                asked as u32
            }
            Some(Value::Null) | None => self.renderer.video.clamp_seconds(None),
            Some(other) => {
                return Err(ToolError::InvalidArgs(format!(
                    "`duration_s` must be an integer, got {other}"
                )))
            }
        };
        let model = crate::tools::opt_str_arg(&args, "model")?
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        // Modes are exclusive: two at once is a caller mistake, not a pick to make silently.
        let wants_image =
            crate::tools::opt_str_arg(&args, "image")?.is_some_and(|v| !v.trim().is_empty());
        let wants_last =
            crate::tools::opt_str_arg(&args, "last_image")?.is_some_and(|v| !v.trim().is_empty());
        let wants_ref =
            crate::tools::opt_str_arg(&args, "ref_image")?.is_some_and(|v| !v.trim().is_empty());
        if wants_ref && (wants_image || wants_last) {
            return Err(ToolError::InvalidArgs(
                "`ref_image` and `image` are two different modes: reference-to-video keeps the \
                 identity, first-frame conditions the motion. Pass one."
                    .into(),
            ));
        }
        if wants_last && !wants_image {
            return Err(ToolError::InvalidArgs(
                "`last_image` needs `image`: a last frame alone is not a mode the model has".into(),
            ));
        }
        let seed = match args.get("seed") {
            Some(Value::Number(n)) => n.as_u64().ok_or_else(|| {
                ToolError::InvalidArgs(format!("`seed` must be a non-negative integer, got {n}"))
            })?,
            Some(Value::Null) | None => seed_now(),
            Some(other) => {
                return Err(ToolError::InvalidArgs(format!(
                    "`seed` must be an integer, got {other}"
                )))
            }
        };

        let requested = crate::tools::opt_str_arg(&args, "path")?
            .map(str::trim)
            .filter(|s| !s.is_empty());
        // `#1952`: a newline here would forge the `MEDIA:` line the answer carries (`speak` refuses
        // the same thing), so it is refused before a render is spent.
        if let Some(p) = requested {
            check_media_arg(p, "generate_video")?;
        }
        let (dest, display) = match requested {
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
                let suffix = crate::token::random_hex(4).unwrap_or_else(|_| "0000".into());
                let name = format!("video-{}-{suffix}.mp4", prompt_slug(&prompt));
                (self.root.join(&name), name)
            }
        };
        if tokio::fs::symlink_metadata(&dest).await.is_ok() {
            return Err(ToolError::Failed(format!(
                "`{display}` already exists: `generate_video` does not overwrite a file. Pick \
                 another name, or delete it first"
            )));
        }

        // `#2016`: every frame is read and checked before the first one is uploaded. Reading and
        // posting each key in turn meant a `last_image` that was missing, outside the read roots or
        // over `max_bytes` was refused *after* `image` had already landed on the server — and this
        // build's ComfyUI client (`comfy.rs`) has no input-deletion endpoint to clear an orphan
        // with. Nothing is posted unless all three files are readable.
        let first = read_picture(&self.renderer, &self.roots, &args, "image").await?;
        let last = read_picture(&self.renderer, &self.roots, &args, "last_image").await?;
        // `#1869`: a reference is its own mode, not an edit of the frames — the ref2va checkpoint
        // conditions identity rather than motion, and the template it names carries the reference
        // tokens through every sampling step.
        let ref_picture = read_picture(&self.renderer, &self.roots, &args, "ref_image").await?;
        // `#2123`: "readable" is not "a picture". `read_picture` settles the path, the read roots
        // and the size, and `generate_image` then reads a canvas out of the bytes — but nothing
        // checked a *frame*, so an `image` naming `.env` or a text file was posted to
        // `/upload/image` and stayed there (`comfy.rs` has no input-deletion endpoint). The wire's
        // own sniffer decides, and it covers PNG, JPEG, WebP and GIF, so every format the graph's
        // `LoadImage` can take still goes.
        for (key, frame) in [
            ("image", first.as_ref()),
            ("last_image", last.as_ref()),
            ("ref_image", ref_picture.as_ref()),
        ] {
            let Some((path, bytes)) = frame else { continue };
            if crate::attachments::kind("", bytes).is_ok() {
                continue;
            }
            return Err(ToolError::Failed(format!(
                "`{key}` at `{}` is not a PNG, JPEG, WebP or GIF picture: the frames are \
                 uploaded to the renderer and kept there, so nothing that is not a picture is sent",
                path.display()
            )));
        }
        // `#2358`: the template is read before any frame is uploaded, for the reason `generate_image`
        // gives — a missing or unparsable `model` used to be refused inside `render_video`, after the
        // frames had been posted to `/upload/image` and orphaned there.
        let mode = if ref_picture.is_some() {
            "ref2v"
        } else if last.is_some() {
            "firstlast"
        } else if first.is_some() {
            "i2v"
        } else {
            "plain"
        };
        crate::comfy::Template::load(
            &self.renderer.template_dir,
            "video",
            &video_template_stem(&self.renderer, model.as_deref(), mode),
        )
        .map_err(ToolError::Failed)?;
        let first_frame = self.upload(first, "image").await?;
        let last_frame = self.upload(last, "last_image").await?;
        let reference = self.upload(ref_picture, "ref_image").await?;
        let request = crate::comfy::VideoRequest {
            prompt: prompt.clone(),
            model,
            seconds,
            seed,
            first_frame,
            last_frame,
            reference,
        };
        // Progress on stderr: a 90-minute render must not look like a hang at a TUI. A cron report
        // captures the answer, not stderr, and that is said in docs/USER.md.
        eprintln!(
            "[generate_video] {} ({:?}), {}s, {} frames at {}x{} — waiting up to {}s",
            request
                .model
                .as_deref()
                .unwrap_or(&request.template_stem(&self.renderer.video.model)),
            request.mode(),
            seconds,
            self.renderer.video.frames(seconds),
            self.renderer.video.width,
            self.renderer.video.height,
            self.timeout_secs
        );
        let rendered = self
            .renderer
            .render_video(&request, self.hook.clone())
            .await
            .map_err(ToolError::Failed)?;

        // `#1953`: the directory, the lock, the existence re-check and the write all live in
        // `land`, after the render — the check above only saves the render when it can.
        land(
            &dest,
            &rendered.bytes,
            &display,
            &self.root,
            "generate_video",
        )
        .await?;

        let abs = media_path(&dest, &display, "generate_video").await?;
        let warning = if rendered.warnings.is_empty() {
            String::new()
        } else {
            format!("\nwarning: {}", rendered.warnings.join("; "))
        };
        Ok(format!(
            "wrote `{display}` ({} bytes, {}s at {} fps, {}x{}, prompt `{}`){warning}\nMEDIA:{}",
            rendered.bytes.len(),
            seconds,
            self.renderer.video.fps,
            rendered.final_dims.0,
            rendered.final_dims.1,
            rendered.prompt_id,
            abs
        ))
    }
}

/// `#1852`: the language codes a song may ask for, and the word written into the style tags.
///
/// YuE 2 has no language input at all: the vocal language comes from the style string, and putting
/// it first is the official prompting convention. A code outside this list is refused rather than
/// silently rendering English phonemes over foreign lyrics.
const MUSIC_LANGUAGES: &[(&str, &str)] = &[
    ("en", "English"),
    ("cs", "Czech"),
    ("sk", "Slovak"),
    ("ru", "Russian"),
    ("uk", "Ukrainian"),
    ("de", "German"),
    ("fr", "French"),
    ("es", "Spanish"),
    ("it", "Italian"),
    ("pt", "Portuguese"),
    ("pl", "Polish"),
    ("nl", "Dutch"),
    ("ja", "Japanese"),
    ("ko", "Korean"),
    ("zh", "Chinese"),
];

/// The mp3/opus COMBO values this ComfyUI offers, checked against the live server's node defs.
pub const MP3_QUALITIES: &[&str] = &["V0", "128k", "320k"];
pub const OPUS_QUALITIES: &[&str] = &["64k", "96k", "128k", "192k", "320k"];

/// `generate_music` (`#1852`): one song per call, on the same cards as the pictures.
pub struct GenerateMusicTool {
    renderer: Arc<Renderer>,
    root: PathBuf,
    models: Vec<String>,
    timeout_secs: u64,
    hook: Option<Arc<dyn crate::comfy::RenderHook>>,
    description: String,
}

impl GenerateMusicTool {
    pub fn new(renderer: Arc<Renderer>, root: PathBuf) -> Self {
        let models = crate::comfy::Template::models_in(&renderer.template_dir, "music");
        let description = "Write and render a full song (vocals + instrumental) on the local ComfyUI (YuE 2 3B). \
             `prompt` is the style: language first, then genre, vocal character, tempo, \
             instruments. `lyrics` are section-tagged. The song may stop before the cap; a render \
             takes 5–15 minutes. Output is `flac` (default), `mp3` or `opus`, written into the \
             workspace and handed back as a MEDIA line. YuE 2 is CC-BY-NC-4.0: unmonetised videos \
             only, and credit `Music: YuE2 (m-a-p/YuE2-3B, CC BY-NC 4.0)`."
            .to_string();
        Self {
            timeout_secs: renderer.music.timeout_secs,
            renderer,
            root,
            models,
            hook: None,
            description,
        }
    }

    pub fn with_hook(mut self, hook: Option<Arc<dyn crate::comfy::RenderHook>>) -> Self {
        self.hook = hook;
        self
    }
}

fn music_language(code: &str) -> Option<&'static str> {
    MUSIC_LANGUAGES
        .iter()
        .find(|(c, _)| *c == code)
        .map(|(_, name)| *name)
}

#[async_trait]
impl Tool for GenerateMusicTool {
    fn name(&self) -> &str {
        "generate_music"
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Value {
        let mut properties = json!({
            "prompt": {
                "type": "string",
                "description": "The style, in YuE 2's official order: language, genre, vocal character, tempo, instruments, e.g. 'Czech, warm female vocal, synthpop, 100 BPM, analog synths'. Optional — `[generation.music] default_tags` is used when it is absent."
            },
            "lyrics": {
                "type": "string",
                "description": "Section-tagged lyrics (`[Verse 1]`, `[Chorus]`). Defaults to `[generation.music] default_lyrics`; pass `[Instrumental]` for no vocals."
            },
            "bpm": {
                "type": "integer",
                "description": "Advisory tempo written into the style tags, 30..300. The model drifts a few BPM up regardless; re-roll the seed rather than repeating the tag."
            },
            "key": {
                "type": "string",
                "description": "Musical key, e.g. `E major` or `C# minor`."
            },
            "language": {
                "type": "string",
                "description": "Lyrics language code: en, cs, sk, ru, uk, de, fr, es, it, pt, pl, nl, ja, ko, zh, or `auto` for none. Rendered as the first style tag; defaults to `[generation.music] language`."
            },
            "duration_s": {
                "type": "integer",
                "description": "A cap on the song's length in seconds, never above 300 or `[generation.music] duration_cap_s`. The model may finish earlier.",
                "minimum": 1,
                "maximum": 300
            },
            "format": {
                "type": "string",
                "description": "Output format: `flac` (lossless master, default), `mp3` or `opus`.",
                "enum": ["flac", "mp3", "opus"]
            },
            "quality": {
                "type": "string",
                "description": "Quality for mp3 (`V0`, `128k`, `320k`) or opus (`64k`..`320k`); FLAC ignores it."
            },
            "seed": {
                "type": "integer",
                "description": "Optional seed; the same seed, style and lyrics reproduce the same song."
            },
            "path": {
                "type": "string",
                "description": "Optional output file path inside the workspace. Defaults to a new file named from the prompt."
            }
        });
        if !self.models.is_empty() {
            properties["model"] = json!({
                "type": "string",
                "description": "Optional music template (file stem under the music template directory). Defaults to `[generation.music] model`.",
                "enum": self.models,
            });
        }
        // `prompt` is not required: `[generation.music] default_tags` can supply the style, and a
        // schema that demanded it made that config key unreachable.
        json!({
            "type": "object",
            "properties": properties,
            "required": []
        })
    }

    fn describe_call(&self, args: &Value) -> String {
        let prompt = args
            .get("prompt")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let seconds = args
            .get("duration_s")
            .and_then(Value::as_u64)
            .unwrap_or(u64::from(self.renderer.music.duration_cap_s));
        format!(
            "generate_music (≤{}s): {}",
            seconds,
            crate::tools::truncate(prompt.trim().to_string(), 80)
        )
    }

    async fn call(&self, args: Value) -> Result<String, ToolError> {
        // `prompt` is optional on purpose: `[generation.music] default_tags` exists to make a bare
        // call produce a song, and while `prompt` was mandatory that key could never apply.
        let prompt = match crate::tools::opt_str_arg(&args, "prompt")?
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(prompt) => prompt.to_string(),
            None => {
                let fallback = self.renderer.music.default_tags.trim();
                if fallback.is_empty() {
                    return Err(ToolError::InvalidArgs(
                        "`prompt` is required: pass the style tags, or set \
                         `[generation.music] default_tags` on the install"
                            .into(),
                    ));
                }
                fallback.to_string()
            }
        };
        // Every value is checked BEFORE anything is dialled: a rejection after the eviction would
        // cost the resident model its place for nothing (`#1852` acceptance 3).
        let bpm = match args.get("bpm") {
            Some(Value::Number(n)) => {
                let asked = n.as_u64().ok_or_else(|| {
                    ToolError::InvalidArgs(format!("`bpm` must be a whole number, got {n}"))
                })?;
                if !(30..=300).contains(&asked) {
                    return Err(ToolError::InvalidArgs(format!(
                        "`bpm` is {asked}: YuE 2 reads tempo in the range 30..300"
                    )));
                }
                Some(asked as u32)
            }
            Some(Value::Null) | None => None,
            Some(other) => {
                return Err(ToolError::InvalidArgs(format!(
                    "`bpm` must be an integer, got {other}"
                )))
            }
        };
        let key = match crate::tools::opt_str_arg(&args, "key")?
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(key) => {
                if !crate::config::MusicGenerationConfig::key_is_valid(key) {
                    return Err(ToolError::InvalidArgs(format!(
                        "`key` is `{key}`: write a key like `E major` or `C# minor`"
                    )));
                }
                Some(key.to_string())
            }
            None => None,
        };
        // Omitted means the install's own `[generation.music] language`, or no tag when that is
        // empty or `auto` — the config key exists to be the default, not to be dead weight.
        let configured_language = self.renderer.music.language.trim().to_ascii_lowercase();
        let language = match crate::tools::opt_str_arg(&args, "language")?
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                (!configured_language.is_empty() && configured_language != "auto")
                    .then(|| configured_language.clone())
            }) {
            Some(code) => {
                let code = code.to_ascii_lowercase();
                if code == "auto" {
                    None
                } else if let Some(name) = music_language(&code) {
                    Some(name)
                } else {
                    let known: Vec<&str> = MUSIC_LANGUAGES.iter().map(|(code, _)| *code).collect();
                    return Err(ToolError::InvalidArgs(format!(
                        "`language` is `{code}`: use `auto` or one of {}",
                        known.join(", ")
                    )));
                }
            }
            None => None,
        };
        let cap = self.renderer.music.clamp_seconds(None);
        let seconds = match args.get("duration_s") {
            Some(Value::Number(n)) => {
                let asked = n.as_u64().ok_or_else(|| {
                    ToolError::InvalidArgs(format!(
                        "`duration_s` must be a whole number of seconds, got {n}"
                    ))
                })?;
                if asked == 0 || asked > u64::from(crate::config::MAX_MUSIC_SECONDS) {
                    return Err(ToolError::InvalidArgs(format!(
                        "`duration_s` is {asked}s: the model renders at most \
                         {}s per song; a longer piece is several renders",
                        crate::config::MAX_MUSIC_SECONDS
                    )));
                }
                if asked > u64::from(self.renderer.music.duration_cap_s) {
                    return Err(ToolError::InvalidArgs(format!(
                        "`duration_s` is {asked}s, above `[generation.music] duration_cap_s` = {}s; \
                         raise the config key or ask for less",
                        self.renderer.music.duration_cap_s
                    )));
                }
                asked as u32
            }
            Some(Value::Null) | None => cap,
            Some(other) => {
                return Err(ToolError::InvalidArgs(format!(
                    "`duration_s` must be an integer, got {other}"
                )))
            }
        };
        let format = crate::tools::opt_str_arg(&args, "format")?
            .map(|f| f.trim().to_ascii_lowercase())
            .filter(|f| !f.is_empty())
            .unwrap_or_else(|| self.renderer.music.format.clone());
        if !matches!(format.as_str(), "flac" | "mp3" | "opus") {
            return Err(ToolError::InvalidArgs(format!(
                "`format` is `{format}`: use flac, mp3 or opus"
            )));
        }
        // Read once, before the format decides anything: a wrong type has to be refused even when
        // the format ignores it, or `"quality": true` with FLAC would pass unnoticed.
        let quality_arg = crate::tools::opt_str_arg(&args, "quality")?
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .map(str::to_string);
        // A quality the node's COMBO does not list is refused server-side, after the eviction —
        // which is exactly the cost this check exists to avoid.
        let quality = match format.as_str() {
            "mp3" => {
                let asked = quality_arg.clone().unwrap_or_else(|| {
                    let configured = self.renderer.music.quality.trim();
                    if MP3_QUALITIES.contains(&configured) {
                        configured.to_string()
                    } else {
                        "320k".to_string()
                    }
                });
                if !MP3_QUALITIES.contains(&asked.as_str()) {
                    return Err(ToolError::InvalidArgs(format!(
                        "`quality` is `{asked}`: this server's mp3 saver offers {}",
                        MP3_QUALITIES.join(", ")
                    )));
                }
                asked
            }
            "opus" => {
                let asked = quality_arg.clone().unwrap_or_else(|| {
                    let configured = self.renderer.music.quality.trim();
                    if OPUS_QUALITIES.contains(&configured) {
                        configured.to_string()
                    } else {
                        "192k".to_string()
                    }
                });
                if !OPUS_QUALITIES.contains(&asked.as_str()) {
                    return Err(ToolError::InvalidArgs(format!(
                        "`quality` is `{asked}`: this server's opus saver offers {}",
                        OPUS_QUALITIES.join(", ")
                    )));
                }
                asked
            }
            _ => self.renderer.music.quality.clone(),
        };
        let seed = match args.get("seed") {
            Some(Value::Number(n)) => n.as_u64().ok_or_else(|| {
                ToolError::InvalidArgs(format!("`seed` must be a non-negative integer, got {n}"))
            })?,
            Some(Value::Null) | None => seed_now(),
            Some(other) => {
                return Err(ToolError::InvalidArgs(format!(
                    "`seed` must be an integer, got {other}"
                )))
            }
        };
        // The style string: language first, then the caller's tags, then tempo and key. This is the
        // whole of how YuE 2 is steered — there is no BPM node input.
        let mut style = prompt.clone();
        if let Some(name) = language {
            if !style.to_lowercase().starts_with(&name.to_lowercase()) {
                style = format!("{name}, {style}");
            }
        }
        let bpm = self.renderer.music.clamp_bpm(bpm);
        style = format!("{style}, {bpm} BPM");
        let key = key.unwrap_or_else(|| self.renderer.music.key.clone());
        if !key.is_empty() {
            style = format!("{style}, {key}");
        }
        style = style.split_whitespace().collect::<Vec<_>>().join(" ");
        // `String::truncate` panics when the byte index is not a char boundary, and every language
        // this lane accepts puts multi-byte characters in the style: cut at the last boundary at or
        // below 600 instead.
        if style.len() > 600 {
            let mut cut = 600;
            while !style.is_char_boundary(cut) {
                cut -= 1;
            }
            style.truncate(cut);
            style = style.trim_end().to_string();
        }

        let mut lyrics = crate::tools::opt_str_arg(&args, "lyrics")?
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| self.renderer.music.default_lyrics.clone());
        if lyrics
            .trim()
            .trim_matches(['[', ']'])
            .split_whitespace()
            .next()
            .is_some_and(|first| {
                first.eq_ignore_ascii_case("instrumental") || first.eq_ignore_ascii_case("inst.")
            })
        {
            // YuE 2's instrumental spec is EMPTY lyrics; "[Instrumental]" is the house spelling.
            lyrics = String::new();
        }

        let requested = crate::tools::opt_str_arg(&args, "path")?
            .map(str::trim)
            .filter(|s| !s.is_empty());
        // `#1952`: a newline here would forge the `MEDIA:` line the answer carries (`speak` refuses
        // the same thing), so it is refused before a render is spent.
        if let Some(p) = requested {
            check_media_arg(p, "generate_music")?;
        }
        let (dest, display) = match requested {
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
                let suffix = crate::token::random_hex(4).unwrap_or_else(|_| "0000".into());
                let name = format!("music-{}-{suffix}.{format}", prompt_slug(&prompt));
                (self.root.join(&name), name)
            }
        };
        if tokio::fs::symlink_metadata(&dest).await.is_ok() {
            return Err(ToolError::Failed(format!(
                "`{display}` already exists: `generate_music` does not overwrite a file. Pick \
                 another name, or delete it first"
            )));
        }
        let model = crate::tools::opt_str_arg(&args, "model")?
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let request = crate::comfy::MusicRequest {
            prompt: prompt.clone(),
            model,
            style,
            lyrics,
            max_duration: seconds,
            seed,
            format: format.clone(),
            quality,
        };
        eprintln!(
            "[generate_music] {} (up to {}s, {}) — waiting up to {}s",
            request
                .model
                .as_deref()
                .unwrap_or(&self.renderer.music.model),
            seconds,
            format,
            self.timeout_secs
        );
        let rendered = self
            .renderer
            .render_music(&request, self.hook.clone())
            .await
            .map_err(ToolError::Failed)?;

        // `#1953`: the directory, the lock, the existence re-check and the write all live in
        // `land`, after the render — the check above only saves the render when it can.
        land(
            &dest,
            &rendered.bytes,
            &display,
            &self.root,
            "generate_music",
        )
        .await?;
        let abs = media_path(&dest, &display, "generate_music").await?;
        let warning = if rendered.warnings.is_empty() {
            String::new()
        } else {
            format!("\nwarning: {}", rendered.warnings.join("; "))
        };
        Ok(format!(
            "wrote `{display}` ({} bytes, {}, cap {}s, seed {seed}){warning}\nMEDIA:{}",
            rendered.bytes.len(),
            format,
            seconds,
            abs
        ))
    }
}

/// Register the generation tools when `[generation] comfyui` names a route.
///
/// A configured route with an unresolvable name is a `problems` entry — the runtime says so once
/// rather than advertising a tool that cannot work. A missing template does **not** unregister the
/// tool: the operator asked for generation, so the call fails naming the file, and `doctor`
/// warns about it in advance.
pub fn register(
    registry: &mut ToolRegistry,
    cfg: &Config,
    env: EnvFn,
    roots: ReadRoots,
    problems: &mut Vec<String>,
) {
    if !cfg.generation.is_configured() {
        return;
    }
    let Some(route) = crate::comfy::GenerationRoute::from_config(cfg) else {
        problems.push(format!(
            "`[generation] comfyui` names `{}`, which is not a declared route",
            cfg.generation.comfyui.trim()
        ));
        return;
    };
    let renderer = match Renderer::new(
        route,
        cfg.generation.image.clone(),
        cfg.generation.video.clone(),
        cfg.generation.music.clone(),
        cfg.generation_template_dir(env),
        cfg.generation_output_dir(env),
        cfg.generation.max_bytes,
    ) {
        Ok(renderer) => Arc::new(renderer),
        Err(e) => {
            problems.push(e);
            return;
        }
    };
    // `#1853`: the hand-off is a command pair, so one build serves a box whose cards are shared and
    // one where they are not. Both empty adds nothing at all.
    let hook: Option<Arc<dyn crate::comfy::RenderHook>> =
        crate::comfy::CommandHook::from_config(&cfg.generation.gpu)
            .map(|hook| Arc::new(hook) as Arc<dyn crate::comfy::RenderHook>);
    registry.register(
        Arc::new(
            GenerateImageTool::new(
                renderer.clone(),
                roots.write_root().to_path_buf(),
                roots.clone(),
            )
            .with_hook(hook.clone()),
        ),
        // It writes a file into the workspace, so it sits under the policy that guards every other
        // writer — registering it `Allow` would let `[tools] write_file = "deny"` be bypassed
        // through a render (`#780`).
        cfg.tools.write_file,
    );
    // `#1851`: the video lane is off unless asked for. A clip can hold the cards for an hour, so
    // an install that never wanted video must not gain a tool that can.
    if cfg.generation.video.enabled {
        registry.register(
            Arc::new(
                GenerateVideoTool::new(
                    renderer.clone(),
                    roots.write_root().to_path_buf(),
                    roots.clone(),
                )
                .with_hook(hook.clone()),
            ),
            cfg.tools.write_file,
        );
    }
    // `#1852`: the music lane, off unless asked for — a song holds a shared card for minutes.
    if cfg.generation.music.enabled {
        registry.register(
            Arc::new(
                GenerateMusicTool::new(renderer, roots.write_root().to_path_buf()).with_hook(hook),
            ),
            cfg.tools.write_file,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::ToolRegistry;

    fn env(key: &str) -> Option<String> {
        match key {
            "HOME" => Some("/home/probe".to_string()),
            "ECLIPSE_HOME" => None,
            _ => None,
        }
    }

    fn config_with(comfyui: &str) -> Config {
        crate::config::parse_text(&format!(
            "[provider]\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"m\"\n\
             \n[[provider.route]]\nname = \"comfy\"\nbase_url = \"http://127.0.0.1:8188\"\n\
             model = \"comfyui\"\n\n[generation]\ncomfyui = \"{comfyui}\"\n"
        ))
        .expect("the probe config loads")
    }

    fn registry_for(cfg: &Config) -> (ToolRegistry, Vec<String>) {
        let mut registry = ToolRegistry::new(64);
        let mut problems = Vec::new();
        let roots = ReadRoots::new(std::path::Path::new("/tmp"), Vec::new());
        register(&mut registry, cfg, &env, roots, &mut problems);
        (registry, problems)
    }

    /// The `[audio]` rule (`#648`): an unconfigured section advertises nothing rather than a tool
    /// whose every call fails.
    #[test]
    fn an_empty_comfyui_key_registers_nothing() {
        let (registry, problems) = registry_for(&config_with(""));
        assert!(
            !registry.names().iter().any(|n| n == "generate_image"),
            "{:?}",
            registry.names()
        );
        assert!(problems.is_empty(), "{problems:?}");
    }

    /// `#1851` acceptance 1 and 3: the video lane registers nothing until `enabled`, and a duration
    /// outside the model's range is refused before any HTTP — the dead port proves nothing dialled.
    #[tokio::test]
    async fn the_video_lane_is_off_until_enabled_and_refuses_a_bad_duration_first() {
        let mut cfg = config_with("comfy");
        let (registry, _) = registry_for(&cfg);
        assert!(
            !registry.names().iter().any(|n| n == "generate_video"),
            "off by default: {:?}",
            registry.names()
        );

        cfg.generation.video.enabled = true;
        let (registry, problems) = registry_for(&cfg);
        assert!(problems.is_empty(), "{problems:?}");
        let descriptor = registry
            .descriptors()
            .into_iter()
            .find(|d| d.name == "generate_video")
            .expect("the lane is offered once enabled");
        assert_eq!(descriptor.policy, cfg.tools.write_file);
        // The argument rules are the tool's, so the tool is built directly against a dead port:
        // a dial would be a connection error, and every refusal below must arrive before one.
        let dir = std::env::temp_dir();
        let mut video = cfg.generation.video.clone();
        video.enabled = true;
        let renderer = std::sync::Arc::new(
            Renderer::new(
                crate::comfy::GenerationRoute {
                    route_name: "comfy".into(),
                    base_url: "http://127.0.0.1:9".into(),
                    api_key: None,
                    timeout: std::time::Duration::from_secs(5),
                },
                cfg.generation.image.clone(),
                video,
                cfg.generation.music.clone(),
                dir.join("no-templates"),
                None,
                4096,
            )
            .expect("the renderer builds"),
        );
        let roots = ReadRoots::new(&dir, Vec::new());
        let tool = GenerateVideoTool::new(renderer, dir.join("workspace"), roots);

        let err = tool
            .call(json!({"prompt": "a gull", "duration_s": 16}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("1..15"), "{err}");
        let err = tool
            .call(json!({"prompt": "a gull", "last_image": "b.png"}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("needs `image`"), "{err}");
        let err = tool
            .call(json!({"prompt": "a gull", "image": "a.png", "ref_image": "r.png"}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("two different modes"), "{err}");
        // `#1869`: `ref_image` alone is a mode of its own, so it is no longer refused as
        // unsupported — the read is what fails, and it names the key.
        let err = tool
            .call(json!({"prompt": "a gull", "ref_image": "missing.png"}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("`ref_image`"), "{err}");
        assert!(
            !err.to_string().contains("ref2v"),
            "the refusal must not promise a template that would not work: {err}"
        );
    }

    #[test]
    fn a_configured_route_registers_the_tool_with_the_policy_it_writes_under() {
        let mut cfg = config_with("comfy");
        let (registry, problems) = registry_for(&cfg);
        assert!(problems.is_empty(), "{problems:?}");
        let policy = |registry: &ToolRegistry| {
            registry
                .descriptors()
                .into_iter()
                .find(|d| d.name == "generate_image")
                .expect("the tool is offered once the lane is configured")
                .policy
        };
        // It writes into the workspace, so it sits under `[tools] write_file` (`#780`) — the key
        // is the gate, not a literal.
        assert_eq!(policy(&registry), cfg.tools.write_file);
        cfg.tools.write_file = crate::config::Policy::Deny;
        let (denied, _) = registry_for(&cfg);
        assert_eq!(policy(&denied), crate::config::Policy::Deny);
    }

    /// The `model` enum and the `aspect` enum are derived from the files and the config, so a
    /// dropped template appears in the schema with no code change (`#1850`, acceptance 4).
    #[test]
    fn a_dropped_template_appears_in_the_model_enum() {
        let dir = std::env::temp_dir().join(format!(
            "eclipse-gen-enum-{}",
            crate::token::random_hex(4).unwrap_or_else(|_| "0000".into())
        ));
        let lane = dir.join("image");
        std::fs::create_dir_all(&lane).unwrap();
        std::fs::write(
            lane.join("trivial.json"),
            r#"{
                "_meta": {"slots": {"prompt": "string"}},
                "1": {"class_type": "PrimitiveString", "inputs": {"value": "{{prompt}}"}},
                "2": {"class_type": "SaveImage", "inputs": {"images": ["1", 0]}}
            }"#,
        )
        .unwrap();

        let mut cfg = config_with("comfy");
        cfg.generation.template_dir = dir.display().to_string();
        let (registry, problems) = registry_for(&cfg);
        assert!(problems.is_empty(), "{problems:?}");
        let schema = registry
            .descriptors()
            .into_iter()
            .find(|d| d.name == "generate_image")
            .expect("registered")
            .parameters;
        let models = schema["properties"]["model"]["enum"]
            .as_array()
            .expect("a model enum");
        assert!(
            models.iter().any(|m| m == "trivial"),
            "the dropped template is in the enum: {schema}"
        );
        let aspects = schema["properties"]["aspect"]["enum"]
            .as_array()
            .expect("an aspect enum");
        assert!(aspects.iter().any(|a| a == "landscape"), "{schema}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- `#1868`: the image edit lane ---------------------------------------

    /// A PNG header with the given canvas, which is all `image_dims` needs to size an edit.
    fn png_of(w: u32, h: u32) -> Vec<u8> {
        let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 13];
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&w.to_be_bytes());
        bytes.extend_from_slice(&h.to_be_bytes());
        bytes.extend_from_slice(&[8, 2, 0, 0, 0]);
        bytes
    }

    fn image_tool(dir: &std::path::Path) -> GenerateImageTool {
        let workspace = dir.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let renderer = std::sync::Arc::new(
            Renderer::new(
                crate::comfy::GenerationRoute {
                    route_name: "comfy".into(),
                    base_url: "http://127.0.0.1:1".into(),
                    api_key: None,
                    timeout: std::time::Duration::from_secs(5),
                },
                crate::config::ImageGenerationConfig::default(),
                crate::config::VideoGenerationConfig::default(),
                crate::config::MusicGenerationConfig::default(),
                dir.join("templates"),
                None,
                1 << 20,
            )
            .expect("the probe renderer builds"),
        );
        let roots = ReadRoots::new(&workspace, Vec::new());
        GenerateImageTool::new(renderer, roots.write_root().to_path_buf(), roots)
    }

    /// `#1868`: the two modes are exclusive and both refusals arrive before the upload — an edit
    /// cannot be asked for a bucket, and an edit template cannot be asked for without its source.
    #[tokio::test]
    async fn an_edit_refuses_an_aspect_and_an_edit_template_refuses_a_missing_source() {
        let dir = std::env::temp_dir().join(format!(
            "eclipse-image-edit-{}",
            crate::token::random_hex(4).unwrap_or_else(|_| "0000".into())
        ));
        let tool = image_tool(&dir);
        let workspace = dir.join("workspace");
        let source = workspace.join("mug.png");
        std::fs::write(&source, png_of(800, 600)).unwrap();

        let err = tool
            .call(json!({
                "prompt": "replace the mug",
                "image": source.display().to_string(),
                "aspect": "portrait"
            }))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Drop `aspect`"), "{err}");

        let err = tool
            .call(json!({"prompt": "replace the mug", "model": "qwen-image-2.1-edit"}))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("needs the picture it edits"),
            "{err}"
        );

        // A file that is not a picture still names the reason rather than guessing a canvas.
        let not_a_picture = workspace.join("notes.png");
        std::fs::write(&not_a_picture, b"SECRET").unwrap();
        let err = tool
            .call(
                json!({"prompt": "replace the mug", "image": not_a_picture.display().to_string()}),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("canvas"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `#2358`: the template is read before a source picture is uploaded, in both lanes, so a
    /// `model` whose file is missing is refused while nothing has been posted. The route is a dead
    /// port: had the upload run first, the answer would be that connection failure instead.
    #[tokio::test]
    async fn a_missing_template_is_refused_before_the_picture_is_uploaded() {
        let mut cfg = config_with("comfy");
        cfg.generation.video.enabled = true;
        let dir = scratch("template-before-upload");
        let source = dir.join("mug.png");
        std::fs::write(&source, png_of(800, 600)).unwrap();
        let renderer = std::sync::Arc::new(
            Renderer::new(
                crate::comfy::GenerationRoute {
                    route_name: "comfy".into(),
                    base_url: "http://127.0.0.1:9".into(),
                    api_key: None,
                    timeout: std::time::Duration::from_secs(2),
                },
                cfg.generation.image.clone(),
                cfg.generation.video.clone(),
                cfg.generation.music.clone(),
                dir.join("no-templates"),
                None,
                1 << 20,
            )
            .expect("the probe renderer builds"),
        );
        let args = json!({
            "prompt": "make it blue",
            "image": source.display().to_string(),
            "model": "no-such-template"
        });

        let image = GenerateImageTool::new(
            std::sync::Arc::clone(&renderer),
            dir.clone(),
            ReadRoots::new(&dir, Vec::new()),
        );
        let err = image.call(args).await.unwrap_err().to_string();
        assert!(err.contains("no template"), "{err}");
        assert!(
            !err.contains("connect"),
            "the picture was uploaded before the template was read: {err}"
        );

        let video = GenerateVideoTool::new(renderer, dir.clone(), ReadRoots::new(&dir, Vec::new()));
        let err = video
            .call(json!({
                "prompt": "a gull",
                "image": source.display().to_string(),
                "model": "no-such-template"
            }))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("no template"), "{err}");
        assert!(
            !err.contains("connect"),
            "a frame was uploaded before the template was read: {err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- `#1852`: the music lane -------------------------------------------

    /// A renderer pointed at a port nothing listens on, so any dial is an error: every refusal in
    /// these tests has to arrive before one.
    fn music_tool(cfg: &Config, dir: std::path::PathBuf) -> GenerateMusicTool {
        let renderer = std::sync::Arc::new(
            Renderer::new(
                crate::comfy::GenerationRoute {
                    route_name: "comfy".into(),
                    base_url: "http://127.0.0.1:9".into(),
                    api_key: None,
                    timeout: std::time::Duration::from_secs(2),
                },
                cfg.generation.image.clone(),
                cfg.generation.video.clone(),
                cfg.generation.music.clone(),
                dir,
                None,
                4096,
            )
            .expect("the probe renderer builds"),
        );
        GenerateMusicTool::new(renderer, std::path::PathBuf::from("/tmp"))
    }

    fn music_error(tool: &GenerateMusicTool, args: Value) -> String {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime");
        match rt.block_on(tool.call(args)) {
            Ok(answer) => panic!("expected a refusal, got: {answer}"),
            Err(e) => format!("{e}"),
        }
    }

    /// Acceptance 3: a BPM outside 30..300 and a duration above the model's cap are refused with
    /// the range named, before anything is dialled (the port is dead, so a dial would say so).
    #[test]
    fn an_out_of_range_tempo_or_duration_is_refused_before_any_http() {
        let cfg = config_with("comfy");
        let tool = music_tool(&cfg, std::env::temp_dir());

        let slow = music_error(&tool, json!({"prompt": "synthwave", "bpm": 12}));
        assert!(slow.contains("30..300"), "{slow}");
        let fast = music_error(&tool, json!({"prompt": "synthwave", "bpm": 400}));
        assert!(fast.contains("30..300"), "{fast}");
        let long = music_error(&tool, json!({"prompt": "synthwave", "duration_s": 400}));
        assert!(long.contains("300"), "{long}");
        // Above the config's own cap is its own sentence, naming the key to change.
        let above_cap = music_error(&tool, json!({"prompt": "synthwave", "duration_s": 240}));
        assert!(above_cap.contains("duration_cap_s"), "{above_cap}");
        // Not an error, but the same rule: `bpm` has to be a whole number.
        let float = music_error(&tool, json!({"prompt": "synthwave", "bpm": 120.5}));
        assert!(float.contains("whole number"), "{float}");
    }

    /// A key is a musical key or nothing: the style string is the only place YuE 2 hears it.
    #[test]
    fn a_key_outside_the_regex_is_refused() {
        let cfg = config_with("comfy");
        let tool = music_tool(&cfg, std::env::temp_dir());
        // `E  major` is accepted: the range check is on the letters, not the spacing (`\s+`).
        // An empty key is not an error: it means "use `[generation.music] key`".
        for bad in ["H major", "E", "E majorish", "Em"] {
            let err = music_error(&tool, json!({"prompt": "synthwave", "key": bad}));
            assert!(err.contains("C# minor"), "for `{bad}`: {err}");
        }
        assert!(crate::config::MusicGenerationConfig::key_is_valid(
            "E major"
        ));
        assert!(crate::config::MusicGenerationConfig::key_is_valid(
            "C# minor"
        ));
        assert!(crate::config::MusicGenerationConfig::key_is_valid(
            "Bb major"
        ));
        assert!(!crate::config::MusicGenerationConfig::key_is_valid(
            "e Major"
        ));
    }

    /// The quality COMBO is the server's, checked client-side: a rejected value would otherwise
    /// surface after the model was already evicted.
    #[test]
    fn a_quality_outside_the_nodes_list_is_refused_with_the_list() {
        let cfg = config_with("comfy");
        let tool = music_tool(&cfg, std::env::temp_dir());
        let mp3 = music_error(
            &tool,
            json!({"prompt": "synthwave", "format": "mp3", "quality": "192k"}),
        );
        assert!(mp3.contains("V0"), "{mp3}");
        let opus = music_error(
            &tool,
            json!({"prompt": "synthwave", "format": "opus", "quality": "V0"}),
        );
        assert!(opus.contains("64k"), "{opus}");
        let fmt = music_error(&tool, json!({"prompt": "synthwave", "format": "wav"}));
        assert!(fmt.contains("flac, mp3 or opus"), "{fmt}");
    }

    /// An unknown language code would render English phonemes over foreign lyrics, silently.
    #[test]
    fn an_unknown_language_code_is_refused_with_the_list() {
        let cfg = config_with("comfy");
        let tool = music_tool(&cfg, std::env::temp_dir());
        let err = music_error(&tool, json!({"prompt": "synthwave", "language": "xx"}));
        assert!(err.contains("use `auto` or one of en, cs"), "{err}");
    }

    /// Acceptance 5: dropping a second template into `<template_dir>/music/` puts it in the enum
    /// with no code change — and the lane is off until `enabled`, like video.
    #[test]
    fn the_music_lane_is_off_until_enabled_and_a_dropped_template_joins_the_enum() {
        let mut cfg = config_with("comfy");
        let (registry, _) = registry_for(&cfg);
        assert!(
            !registry.names().iter().any(|n| n == "generate_music"),
            "off by default: {:?}",
            registry.names()
        );

        let dir = std::env::temp_dir().join(format!(
            "eclipse-music-enum-{}",
            crate::token::random_hex(4).unwrap_or_else(|_| "0000".into())
        ));
        let lane = dir.join("music");
        std::fs::create_dir_all(&lane).unwrap();
        std::fs::write(
            lane.join("trivial.json"),
            r#"{
                "_meta": {"slots": {"prompt": "string"}},
                "1": {"class_type": "PrimitiveString", "inputs": {"value": "{{prompt}}"}},
                "2": {"class_type": "SaveAudio", "inputs": {"audio": ["1", 0]}}
            }"#,
        )
        .unwrap();

        cfg.generation.music.enabled = true;
        cfg.generation.template_dir = dir.display().to_string();
        let (registry, problems) = registry_for(&cfg);
        assert!(problems.is_empty(), "{problems:?}");
        let descriptor = registry
            .descriptors()
            .into_iter()
            .find(|d| d.name == "generate_music")
            .expect("registered once enabled");
        assert_eq!(descriptor.policy, cfg.tools.write_file);
        let models = descriptor.parameters["properties"]["model"]["enum"]
            .as_array()
            .expect("a model enum");
        assert!(
            models.iter().any(|m| m == "trivial"),
            "the dropped template is in the enum: {models:?}"
        );
        assert!(
            models.iter().any(|m| m == "yue2"),
            "the shipped template is there on a fresh install: {models:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A template that names a slot this lane cannot fill fails at load with both lists, before a
    /// request is made — the `#1850` contract, exercised on the music lane.
    #[test]
    fn a_template_asking_for_an_unfillable_slot_fails_before_any_http() {
        let cfg = config_with("comfy");
        let dir = std::env::temp_dir().join(format!(
            "eclipse-music-slot-{}",
            crate::token::random_hex(4).unwrap_or_else(|_| "0000".into())
        ));
        let lane = dir.join("music");
        std::fs::create_dir_all(&lane).unwrap();
        // `loras` is not something this lane has: the refusal names the slot and the fill list.
        std::fs::write(
            lane.join("yue2.json"),
            r#"{
                "_meta": {"slots": {"prompt": "string", "loras": "string"}},
                "1": {"class_type": "PrimitiveString", "inputs": {"value": "{{prompt}}"}},
                "2": {"class_type": "SaveAudio", "inputs": {"audio": ["1", 0], "x": "{{loras}}"}}
            }"#,
        )
        .unwrap();
        let tool = music_tool(&cfg, dir.clone());
        let err = music_error(&tool, json!({"prompt": "synthwave"}));
        assert!(err.contains("loras"), "{err}");
        assert!(err.contains("filename_prefix"), "the fill list: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The format picks the saver: a template with only FLAC refuses `mp3` by naming the formats it
    /// does offer, rather than queueing a graph whose save node cannot be collected.
    #[test]
    fn a_format_with_no_saver_in_the_template_is_refused() {
        let cfg = config_with("comfy");
        let dir = std::env::temp_dir().join(format!(
            "eclipse-music-saver-{}",
            crate::token::random_hex(4).unwrap_or_else(|_| "0000".into())
        ));
        let lane = dir.join("music");
        std::fs::create_dir_all(&lane).unwrap();
        std::fs::write(
            lane.join("yue2.json"),
            r#"{
                "_meta": {"slots": {"prompt": "string"}},
                "1": {"class_type": "PrimitiveString", "inputs": {"value": "{{prompt}}"}},
                "2": {"class_type": "SaveAudio", "inputs": {"audio": ["1", 0]}}
            }"#,
        )
        .unwrap();
        let tool = music_tool(&cfg, dir.clone());
        let err = music_error(&tool, json!({"prompt": "synthwave", "format": "opus"}));
        assert!(err.contains("cannot save `opus`"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A style long enough to be cut, with the cut landing inside a multi-byte character: the old
    /// `String::truncate(600)` panicked there, which on an unattended box is the process dying
    /// mid-request. Every language this lane accepts puts such characters in the style.
    #[test]
    fn a_style_over_the_cap_is_cut_on_a_character_boundary_not_through_one() {
        let cfg = config_with("comfy");
        let tool = music_tool(&cfg, std::env::temp_dir());
        // 3-byte characters, so the byte at index 600 is the middle of one.
        let prompt = "č".repeat(400);
        let err = music_error(&tool, json!({ "prompt": prompt }));
        // Reaching the dial is the pass: a panic would have unwound before this line.
        assert!(
            !err.contains("boundary") && !err.contains("panicked"),
            "the style should have been cut cleanly, got: {err}"
        );
    }

    /// The read roots include the inbox and the workspace, so the path may not be a picture at all:
    /// the size is checked from metadata before the file is pulled into memory.
    #[test]
    fn an_oversized_first_frame_is_refused_before_it_is_read() {
        let cfg = config_with("comfy");
        let dir = std::env::temp_dir().join(format!(
            "eclipse-stage-{}",
            crate::token::random_hex(4).unwrap_or_else(|_| "0000".into())
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("huge.png"), vec![0u8; 8192]).unwrap();

        let mut video = cfg.generation.video.clone();
        video.enabled = true;
        let renderer = std::sync::Arc::new(
            Renderer::new(
                crate::comfy::GenerationRoute {
                    route_name: "comfy".into(),
                    base_url: "http://127.0.0.1:9".into(),
                    api_key: None,
                    timeout: std::time::Duration::from_secs(2),
                },
                cfg.generation.image.clone(),
                video,
                cfg.generation.music.clone(),
                dir.join("no-templates"),
                None,
                4096,
            )
            .expect("the renderer builds"),
        );
        let roots = ReadRoots::new(&dir, Vec::new());
        let tool = GenerateVideoTool::new(renderer, dir.join("workspace"), roots);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime");
        let err = rt
            .block_on(tool.call(json!({ "prompt": "a gull", "image": "huge.png" })))
            .unwrap_err()
            .to_string();
        assert!(err.contains("max_bytes"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `#1833`'s rule, applied to the optional fields: a wrong type is a refusal that names the
    /// field, not a field treated as omitted with a render then run on defaults.
    #[test]
    fn a_wrongly_typed_optional_field_is_refused_instead_of_ignored() {
        let cfg = config_with("comfy");
        let tool = music_tool(&cfg, std::env::temp_dir());
        for (args, field) in [
            (json!({ "prompt": "synthwave", "format": 123 }), "format"),
            (json!({ "prompt": "synthwave", "quality": true }), "quality"),
            (
                json!({ "prompt": "synthwave", "language": ["cs"] }),
                "language",
            ),
            (json!({ "prompt": "synthwave", "lyrics": 7 }), "lyrics"),
            (json!({ "prompt": "synthwave", "path": 1 }), "path"),
            (json!({ "prompt": "synthwave", "key": 5 }), "key"),
        ] {
            let err = music_error(&tool, args);
            assert!(
                err.contains(&format!("`{field}` must be a string")),
                "for `{field}`: {err}"
            );
        }
    }

    /// `[generation.music] default_tags` was unreachable while `prompt` was mandatory: the key an
    /// operator sets has to be the style of a bare call, and an empty one has to say so.
    #[test]
    fn a_bare_music_call_uses_the_configured_tags_or_says_the_key_is_empty() {
        let mut cfg = config_with("comfy");
        cfg.generation.music.default_tags = String::new();
        let tool = music_tool(&cfg, std::env::temp_dir());
        let err = music_error(&tool, json!({}));
        assert!(err.contains("default_tags"), "{err}");

        cfg.generation.music.default_tags = "Czech, warm female vocal, synthpop".into();
        let tool = music_tool(&cfg, std::env::temp_dir());
        let err = music_error(&tool, json!({}));
        assert!(
            !err.contains("default_tags"),
            "with tags configured the call should reach the lane: {err}"
        );
    }

    fn scratch(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "eclipse-{label}-{}",
            crate::token::random_hex(4).unwrap_or_else(|_| "0000".into())
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// `#1952`: the answer carries the output path on a `MEDIA:` line, so a newline in `path` would
    /// forge a second one — `deliver::files` would read it as an attachment. Refused before the
    /// lane dials (the port is dead, so a dial would say so).
    #[test]
    fn a_path_with_a_newline_is_refused_rather_than_forging_a_media_line() {
        assert!(check_media_arg("out.png", "generate_image").is_ok());
        for path in ["out.png\nMEDIA:/etc/passwd", "out.png\rMEDIA:/etc/passwd"] {
            let err = check_media_arg(path, "generate_image").unwrap_err();
            assert!(matches!(&err, ToolError::InvalidArgs(_)), "{err}");
            assert!(err.to_string().contains("single line"), "{err}");
        }

        let cfg = config_with("comfy");
        let tool = music_tool(&cfg, std::env::temp_dir());
        let err = music_error(
            &tool,
            json!({"prompt": "synthwave", "path": "out.flac\nMEDIA:/etc/passwd"}),
        );
        assert!(err.contains("single line"), "{err}");
    }

    /// `#2016`: every frame is read before the first one is posted, so a `last_image` that cannot
    /// be read is refused without `image` having gone to the server. The route points at a dead
    /// port: had the first frame been uploaded the error would be that connection failure.
    #[tokio::test]
    async fn a_video_frame_that_cannot_be_read_is_refused_before_any_upload() {
        let cfg = config_with("comfy");
        let dir = scratch("video-stage");
        std::fs::write(dir.join("a.png"), b"not really a picture").unwrap();

        let mut video = cfg.generation.video.clone();
        video.enabled = true;
        let renderer = std::sync::Arc::new(
            Renderer::new(
                crate::comfy::GenerationRoute {
                    route_name: "comfy".into(),
                    base_url: "http://127.0.0.1:9".into(),
                    api_key: None,
                    timeout: std::time::Duration::from_secs(2),
                },
                cfg.generation.image.clone(),
                video,
                cfg.generation.music.clone(),
                dir.join("no-templates"),
                None,
                4096,
            )
            .expect("the probe renderer builds"),
        );
        let roots = ReadRoots::new(&dir, Vec::new());
        let tool = GenerateVideoTool::new(renderer, dir.clone(), roots);

        let err = tool
            .call(json!({"prompt": "a gull", "image": "a.png", "last_image": "missing.png"}))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("`last_image`"), "{err}");
        assert!(
            !err.contains("uploading"),
            "nothing may be posted before every frame is readable: {err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `#2123`: a frame is uploaded to the renderer and kept there, so the bytes have to be a
    /// picture — readable and under `max_bytes` is not the same thing. The route points at a dead
    /// port, so a call that reached the upload would answer with a connection failure instead of
    /// this refusal.
    #[tokio::test]
    async fn a_video_frame_whose_bytes_are_not_a_picture_is_refused_before_any_upload() {
        let cfg = config_with("comfy");
        let dir = scratch("video-not-a-picture");
        std::fs::write(dir.join("env.png"), b"TOKEN=sekrit\n").unwrap();

        let mut video = cfg.generation.video.clone();
        video.enabled = true;
        let renderer = std::sync::Arc::new(
            Renderer::new(
                crate::comfy::GenerationRoute {
                    route_name: "comfy".into(),
                    base_url: "http://127.0.0.1:9".into(),
                    api_key: None,
                    timeout: std::time::Duration::from_secs(2),
                },
                cfg.generation.image.clone(),
                video,
                cfg.generation.music.clone(),
                dir.join("no-templates"),
                None,
                4096,
            )
            .expect("the probe renderer builds"),
        );
        let roots = ReadRoots::new(&dir, Vec::new());
        let tool = GenerateVideoTool::new(renderer, dir.clone(), roots);

        let err = tool
            .call(json!({"prompt": "a gull", "image": "env.png"}))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("`image`") && err.contains("not a PNG, JPEG, WebP or GIF picture"),
            "the refusal names the frame and what it is not: {err}"
        );
        assert!(
            !err.contains("connect"),
            "nothing was uploaded, so no connection was attempted: {err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `#1953`: the write happens after a render that takes minutes, so `land` re-checks the
    /// destination under the edit lock and creates its temporary file exclusively. A file that
    /// appeared during the render is not replaced, and a refusal leaves no `.part` sibling behind.
    #[tokio::test]
    async fn a_landed_render_never_overwrites_and_leaves_no_part_file() {
        let root = scratch("land");
        let fresh = root.join("out.png");

        land(&fresh, b"bytes", "out.png", &root, "generate_image")
            .await
            .unwrap();
        assert_eq!(std::fs::read(&fresh).unwrap(), b"bytes".to_vec());
        let parts: Vec<String> = std::fs::read_dir(&root)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .filter(|name| name.contains(".part"))
            .collect();
        assert!(
            parts.is_empty(),
            "a temporary file was left behind: {parts:?}"
        );

        let why = land(&fresh, b"other", "out.png", &root, "generate_image")
            .await
            .unwrap_err()
            .to_string();
        assert!(why.contains("already exists"), "{why}");
        assert_eq!(
            std::fs::read(&fresh).unwrap(),
            b"bytes".to_vec(),
            "the file that appeared during the render was replaced"
        );

        // A parent that resolves outside the workspace is refused, as `speak` refuses it.
        let outside = scratch("land-outside");
        let escape = outside.join("x.png");
        let why = land(&escape, b"x", "x.png", &root, "generate_image")
            .await
            .unwrap_err()
            .to_string();
        assert!(why.contains("outside workspace"), "{why}");
        assert!(!escape.exists());

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
    }

    /// `#2844`: `read_picture` gated on `metadata().len()` and then read the file **unbounded**, so
    /// a file that grew — or a path whose reported length is not its length — crossed
    /// `[generation] max_bytes` without the cap ever being consulted. `#2659` bounded the same read
    /// in `tools_audio.rs`; this one was missed.
    ///
    /// `/proc/version` is the deterministic shape of the race: `metadata().len()` is **0** (the
    /// gate passes) and the read yields ~200 bytes — so a 16-byte `max_bytes` had to refuse it.
    /// The old `tokio::fs::read` returned every one of those bytes as a picture.
    #[tokio::test]
    async fn a_picture_that_outgrows_its_metadata_is_refused_at_the_cap_and_not_read_whole() {
        let dir = std::env::temp_dir();
        let renderer = Renderer::new(
            crate::comfy::GenerationRoute {
                route_name: "comfy".into(),
                base_url: "http://127.0.0.1:9".into(),
                api_key: None,
                timeout: std::time::Duration::from_secs(5),
            },
            crate::config::ImageGenerationConfig::default(),
            crate::config::VideoGenerationConfig::default(),
            crate::config::MusicGenerationConfig::default(),
            dir.join("no-templates"),
            None,
            16,
        )
        .expect("the renderer builds");

        let meta = std::fs::metadata("/proc/version").expect("/proc/version exists on Linux");
        assert_eq!(
            meta.len(),
            0,
            "the premise: the length the gate reads is zero"
        );
        assert!(
            std::fs::read("/proc/version").map(|b| b.len()).unwrap_or(0) > 16,
            "and the bytes it yields are past the 16-byte cap"
        );

        // The read root is `/` so the confined path is `/proc/version` itself.
        let roots = ReadRoots::new(std::path::Path::new("/"), Vec::new());
        let err = read_picture(
            &renderer,
            &roots,
            &json!({"image": "proc/version"}),
            "image",
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("over the 16-byte `[generation] max_bytes` ceiling"),
            "the read itself was bounded and refused: {err}"
        );
        assert!(
            err.contains("213 bytes") || err.contains(" bytes"),
            "and it says how many bytes arrived: {err}"
        );
    }
}
