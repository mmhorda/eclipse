//! Built-in generation tool: `generate_image` (`#1850`).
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

/// The `generate_image` tool: one picture per call, written inside the workspace.
pub struct GenerateImageTool {
    renderer: Arc<Renderer>,
    root: PathBuf,
    models: Vec<String>,
    aspects: Vec<String>,

    /// The `[generation.gpu]` pair (`#1853`); `None` when neither command is set.
    hook: Option<Arc<dyn crate::comfy::RenderHook>>,
    description: String,
}

impl GenerateImageTool {
    pub fn new(renderer: Arc<Renderer>, root: PathBuf) -> Self {
        let models = crate::comfy::Template::models_in(&renderer.template_dir, "image");
        let aspects: Vec<String> = renderer.image.aspect_buckets.keys().cloned().collect();
        let description = format!(
            "Generate a picture from a text prompt on the local ComfyUI (route `{}`). Writes a PNG \
             inside the workspace and returns its path plus the `MEDIA:` line a chat surface \
             draws. Renders take minutes, not seconds. Models: {}. Canvases: {}.",
            renderer.route.route_name,
            models.join(", "),
            aspects.join(", ")
        );
        Self {
            renderer,
            root,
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
        let aspect = args
            .get("aspect")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("landscape")
            .to_string();
        let model = args
            .get("model")
            .and_then(Value::as_str)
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
        let requested = args
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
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

        let rendered = self
            .renderer
            .render_image(prompt, &aspect, seed, model.as_deref(), self.hook.clone())
            .await
            .map_err(ToolError::Failed)?;

        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(|e| {
                ToolError::Failed(format!("cannot create the directory for `{display}`: {e}"))
            })?;
        }
        land(&dest, &rendered.bytes, &display).await?;

        let abs = tokio::fs::canonicalize(&dest)
            .await
            .unwrap_or_else(|_| dest.clone());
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
            abs.display()
        ))
    }
}

/// Write `bytes` to `dest` through a `.part` sibling, so a crash leaves no half file.
async fn land(dest: &Path, bytes: &[u8], display: &str) -> Result<(), ToolError> {
    let temp = dest.with_extension(format!(
        "part{}",
        crate::token::random_hex(4).unwrap_or_else(|_| "0000".into())
    ));
    if let Err(e) = tokio::fs::write(&temp, bytes).await {
        let _ = tokio::fs::remove_file(&temp).await;
        return Err(ToolError::Failed(format!("cannot write `{display}`: {e}")));
    }
    if let Err(e) = tokio::fs::rename(&temp, dest).await {
        let _ = tokio::fs::remove_file(&temp).await;
        return Err(ToolError::Failed(format!("cannot write `{display}`: {e}")));
    }
    Ok(())
}

/// Register `generate_image` when `[generation] comfyui` names a route.
///
/// A configured route with an unresolvable name is a `problems` entry — the runtime says so once
/// rather than advertising a tool that cannot work. A missing template does **not** unregister the
/// tool: the operator asked for generation, so the call fails naming the file, and `doctor`
/// warns about it in advance.
/// `generate_video` (`#1851`): one clip per call, on the same cards as the pictures.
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
             (`image`), a first and last frame (`image` + `last_image`), or a reference image \
             (`ref_image`). The file is written into the workspace and handed back as a MEDIA line.",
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

    /// The frames argument is a path read through the read roots, so an attachment outside the
    /// workspace can be used but `..` cannot.
    async fn stage(&self, args: &Value, key: &str) -> Result<Option<String>, ToolError> {
        let Some(raw) = args
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Ok(None);
        };
        let path = crate::tools::confine_read(self.roots.as_slice(), raw)
            .map_err(|e| ToolError::Failed(format!("`{key}`: {e}")))?;
        let bytes = tokio::fs::read(&path).await.map_err(|e| {
            ToolError::Failed(format!("cannot read `{key}` at `{}`: {e}", path.display()))
        })?;
        // The server keeps the name, so the name has to be a safe one: the tool's own prefix and a
        // random suffix, never the caller's string.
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
        let staged = self
            .renderer
            .upload_image(bytes, &name)
            .await
            .map_err(ToolError::Failed)?;
        Ok(Some(staged))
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
                "description": "Optional path (inside the workspace) to a first frame: the clip starts from it."
            },
            "last_image": {
                "type": "string",
                "description": "Optional path to a last frame; requires `image`. The clip is the motion between the two."
            },
            "ref_image": {
                "type": "string",
                "description": "Optional path to a reference image for identity (reference-to-video); cannot be combined with `image`."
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
        let model = args
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        // Modes are exclusive: two at once is a caller mistake, not a pick to make silently.
        let wants_image = args
            .get("image")
            .and_then(Value::as_str)
            .is_some_and(|v| !v.trim().is_empty());
        let wants_last = args
            .get("last_image")
            .and_then(Value::as_str)
            .is_some_and(|v| !v.trim().is_empty());
        let wants_ref = args
            .get("ref_image")
            .and_then(Value::as_str)
            .is_some_and(|v| !v.trim().is_empty());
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

        let requested = args
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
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

        let first_frame = self.stage(&args, "image").await?;
        let last_frame = self.stage(&args, "last_image").await?;
        let request = crate::comfy::VideoRequest {
            prompt: prompt.clone(),
            model,
            seconds,
            seed,
            first_frame,
            last_frame,
        };
        if wants_ref {
            // A reference variant is a template (`<model>-ref2v`), and this build ships none: the
            // load fails by naming the file, which is the #1850 contract doing its job.
            return Err(ToolError::Failed(format!(
                "`ref_image` needs a reference-to-video template: this build ships none — add \
                 `<template dir>/video/{}-ref2v.json` and it appears here with no code change",
                self.renderer.video.model
            )));
        }
        // Progress on stderr: a 90-minute render must not look like a hang at a TUI. A cron report
        // captures the answer, not stderr, and that is said in docs/USER.md.
        eprintln!(
            "[generate_video] {} ({:?}), {}s, {} frames at {}x{} — waiting up to {}s",
            request.template_stem(&self.renderer.video.model),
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

        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(|e| {
                ToolError::Failed(format!("cannot create the directory for `{display}`: {e}"))
            })?;
        }
        land(&dest, &rendered.bytes, &display).await?;

        let abs = tokio::fs::canonicalize(&dest)
            .await
            .unwrap_or_else(|_| dest.clone());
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
            abs.display()
        ))
    }
}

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
            GenerateImageTool::new(renderer.clone(), roots.write_root().to_path_buf())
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
                GenerateVideoTool::new(renderer, roots.write_root().to_path_buf(), roots.clone())
                    .with_hook(hook),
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
        // `ref_image` alone is refused before the read, and names the template that would make it
        // real: this build ships no reference-to-video variant, and saying so beats rendering with
        // the fl2va weights and calling it the same thing.
        let err = tool
            .call(json!({"prompt": "a gull", "ref_image": "missing.png"}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("ref2v"), "{err}");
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
}
