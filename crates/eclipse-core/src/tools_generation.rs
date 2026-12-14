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
            GenerateImageTool::new(renderer, roots.write_root().to_path_buf()).with_hook(hook),
        ),
        // It writes a file into the workspace, so it sits under the policy that guards every other
        // writer — registering it `Allow` would let `[tools] write_file = "deny"` be bypassed
        // through a render (`#780`).
        cfg.tools.write_file,
    );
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
