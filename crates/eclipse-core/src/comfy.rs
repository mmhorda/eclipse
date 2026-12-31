//! ComfyUI client and the workflow-template engine (`#1850`).
//!
//! Generation is **model-agnostic by design**: a model's graph is a JSON template file under
//! `<template_dir>/<lane>/<model>.json`, and this module contains no node structure of any kind.
//! Adding a model is dropping a file; swapping an architecture is `model` plus that file.
//!
//! The template is ComfyUI's API format — the same object `POST /prompt` takes. Inputs the filler
//! substitutes are written as `{{name}}`; a `_meta` block declares the slots (so the tool schema
//! and the doctor check are derived from the template itself), the canvas buckets, and the
//! optional upscale tail.
//!
//! Every failure that a person can act on names the file, the node and the input: a template that
//! is missing, unparseable or still holds a `{{slot}}` fails **before** any HTTP call, a graph the
//! server does not understand is refused from `/object_info` **before** anything is queued, and a
//! timeout interrupts the job rather than leaving the GPU rendering for nobody.

use crate::config::ImageGenerationConfig;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::Mutex;

/// The image template shipped beside the binary, so a fresh install renders before anyone has
/// written a file. `template_dir` wins whenever it holds the same name.
/// The image lane's shipped templates, compiled in for the same reason as the video lane's: a
const BUILTIN_IMAGE_TEMPLATES: &[(&str, &str)] = &[
    (
        crate::config::DEFAULT_IMAGE_MODEL,
        include_str!("../templates/generation/image/qwen-image-2.1.json"),
    ),
    (
        "qwen-image-2.1-edit",
        include_str!("../templates/generation/image/qwen-image-2.1-edit.json"),
    ),
];
/// `#1851`: the video lane's shipped templates, compiled in for the same reason — a fresh install
/// renders without first copying three files.
const BUILTIN_VIDEO_TEMPLATES: &[(&str, &str)] = &[
    (
        "minimax-h3",
        include_str!("../templates/generation/video/minimax-h3.json"),
    ),
    (
        "minimax-h3-i2v",
        include_str!("../templates/generation/video/minimax-h3-i2v.json"),
    ),
    (
        "minimax-h3-firstlast",
        include_str!("../templates/generation/video/minimax-h3-firstlast.json"),
    ),
    (
        "minimax-h3-ref2v",
        include_str!("../templates/generation/video/minimax-h3-ref2v.json"),
    ),
];

/// `#1852`: the music lane's shipped template, compiled in like the video lane's — a fresh install
/// renders a song without first copying a file.
const BUILTIN_MUSIC_TEMPLATES: &[(&str, &str)] = &[(
    "yue2",
    include_str!("../templates/generation/music/yue2.json"),
)];

/// Every graph compiled into this binary, as `(lane, name, text)`. The `model` enum, this listing
/// and the `generation templates` verb all read this one list, so a graph cannot be shipped in one
/// place and invisible in another.
pub fn builtin_templates() -> Vec<(&'static str, &'static str, &'static str)> {
    let mut all = Vec::new();
    for (lane, set) in [
        ("image", BUILTIN_IMAGE_TEMPLATES),
        ("video", BUILTIN_VIDEO_TEMPLATES),
        ("music", BUILTIN_MUSIC_TEMPLATES),
    ] {
        for (name, text) in set {
            all.push((lane, *name, *text));
        }
    }
    all
}

/// The template text for a lane/model pair that ships with the binary, or `None`.
fn builtin_template(lane: &str, model: &str) -> Option<&'static str> {
    if lane == "image" {
        return BUILTIN_IMAGE_TEMPLATES
            .iter()
            .find(|(name, _)| *name == model)
            .map(|(_, text)| *text);
    }
    if lane == "music" {
        return BUILTIN_MUSIC_TEMPLATES
            .iter()
            .find(|(name, _)| *name == model)
            .map(|(_, text)| *text);
    }
    BUILTIN_VIDEO_TEMPLATES
        .iter()
        .find(|(name, _)| *name == model)
        .filter(|_| lane == "video")
        .map(|(_, text)| *text)
}

/// The shortest deadline a render gets, whatever the route's `timeout_secs` says: a chat-shaped
/// 120 s route default is a fifth of one image on the live box.
pub const MIN_RENDER_DEADLINE: Duration = Duration::from_secs(600);

/// How long to wait between `/history` polls.
const POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Consecutive `/history` misses after which the prompt is declared lost — but only when `/queue`
/// does not hold it either (server restarted mid-job).
const LOST_AFTER_MISSES: u32 = 10;

/// A job whose output file is older than this before the job started is somebody else's file.
const STALE_SLACK: Duration = Duration::from_secs(10);

/// Ceiling on a ComfyUI JSON or error body read into memory (`#2090`).
///
/// `/object_info` on a full install is megabytes — every class type and every COMBO list — so the
/// cap is generous. What it stops is the other shape: a misconfigured endpoint or a proxy in front
/// of one answering `/system_stats`, `/prompt`, `/history/<id>` or `/queue` with an unbounded body,
/// which `resp.text()` allocated whole before a 400- or 2000-character snippet was taken from it.
/// The binary lanes (`/view`, `audio.rs`) already stream under a byte ceiling of their own.
const JSON_READ_CAP: usize = 16 * 1024 * 1024;

/// One render at a time, for the whole process and every lane: two jobs on one card is how both
/// fail. `#1851`/`#1852` share this lock; there is deliberately no per-lane one.
static RENDER_LOCK: Mutex<()> = Mutex::const_new(());

/// The route that serves ComfyUI: `base_url` is the ComfyUI HTTP root, not an OpenAI `/v1` base.
#[derive(Debug, Clone)]
pub struct GenerationRoute {
    pub route_name: String,
    pub base_url: String,
    pub api_key: Option<String>,
    pub timeout: Duration,
}

impl GenerationRoute {
    /// Resolve `[generation] comfyui` against the declared routes. `None` means the lane is off.
    pub fn from_config(cfg: &crate::config::Config) -> Option<Self> {
        let name = cfg.generation.comfyui.trim();
        if name.is_empty() {
            return None;
        }
        let found = cfg.route_named(name)?;
        Some(Self {
            route_name: found.name,
            base_url: found
                .config
                .base_url
                .trim()
                .trim_end_matches('/')
                .to_string(),
            api_key: found.config.api_key.filter(|k| !k.trim().is_empty()),
            // A render is minutes, not a chat turn: the route's timeout is a floor, not the answer.
            timeout: Duration::from_secs(found.config.timeout_secs.max(1)).max(MIN_RENDER_DEADLINE),
        })
    }
}

/// What a template `_meta` says a slot holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotKind {
    Str,
    Integer,
    Float,
}

impl SlotKind {
    fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "string" | "str" => Ok(SlotKind::Str),
            "integer" | "int" => Ok(SlotKind::Integer),
            "float" | "number" => Ok(SlotKind::Float),
            other => Err(format!(
                "slot kind `{other}` is not one this build fills (string, integer, float)"
            )),
        }
    }
}

/// The template's optional upscale tail: which nodes implement it, which node saves, and what the
/// save node reads instead when the tail is off.
#[derive(Debug, Clone)]
pub struct UpscaleTail {
    pub nodes: Vec<String>,
    pub save_node: String,
    pub bypass_to: Value,
}

/// A workflow template, loaded and validated against its own `_meta`.
#[derive(Debug, Clone)]
pub struct Template {
    pub lane: String,
    pub model: String,
    /// The file it was read from, or `<built in>`.
    pub source: String,
    pub slots: BTreeMap<String, SlotKind>,
    pub buckets: BTreeMap<String, String>,
    pub tail: Option<UpscaleTail>,
    pub save_node: String,
    /// `#1852`: format → the save node this template uses for it, as a full node definition. The
    /// lane picks one by `format`; a format with no entry is refused before anything is queued.
    pub savers: BTreeMap<String, Value>,
    graph: Value,
}

impl Template {
    /// Read `<dir>/<lane>/<model>.json`, falling back to the built-in template of the same name.
    ///
    /// A missing file is a failure that names the path and the two ways out; the *load* of a
    /// config does not consult this, so a configured route with a missing template registers the
    /// tool and fails the call before any HTTP — with `doctor` saying so in advance.
    pub fn load(dir: &Path, lane: &str, model: &str) -> Result<Self, String> {
        for part in [lane, model] {
            if part.trim().is_empty() || part.contains(['/', '\\']) || part == "." || part == ".." {
                return Err(format!(
                    "`{part}` is not a template name: the lane and the model are single path \
                     segments under `{}`",
                    dir.display()
                ));
            }
        }
        let path = dir.join(lane).join(format!("{model}.json"));
        let (text, source) = match std::fs::read_to_string(&path) {
            Ok(text) => (text, path.display().to_string()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if let Some(text) = builtin_template(lane, model) {
                    (text.to_string(), "<built in>".to_string())
                } else {
                    return Err(format!(
                        "no template `{}` for lane `{lane}` model `{model}` — drop one there \
                         (ComfyUI API format with a `_meta` block), or point \
                         `[generation.{lane}] model` at a file that exists",
                        path.display()
                    ));
                }
            }
            Err(e) => {
                return Err(format!("cannot read template `{}`: {e}", path.display()));
            }
        };
        Self::parse(lane, model, &text, &source)
    }

    /// Parse a template document: the graph plus its `_meta` contract.
    pub fn parse(lane: &str, model: &str, text: &str, source: &str) -> Result<Self, String> {
        let mut doc: Value = serde_json::from_str(text)
            .map_err(|e| format!("template `{source}` is not valid JSON: {e}"))?;
        let object = doc
            .as_object_mut()
            .ok_or_else(|| format!("template `{source}` is not a JSON object of nodes"))?;
        let meta = object
            .remove("_meta")
            .ok_or_else(|| {
                format!(
                    "template `{source}` has no `_meta` block: it declares the slots this lane \
                     fills, the canvas buckets and the optional upscale tail"
                )
            })?
            .as_object()
            .cloned()
            .ok_or_else(|| format!("template `{source}`: `_meta` is not an object"))?;

        let mut slots = BTreeMap::new();
        let declared = meta
            .get("slots")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                format!("template `{source}`: `_meta.slots` is missing — name every `{{name}}` it fills")
            })?;
        for (name, kind) in declared {
            let raw = kind.as_str().ok_or_else(|| {
                format!(
                    "template `{source}`: slot `{name}` needs a kind string (string/integer/float)"
                )
            })?;
            let kind = SlotKind::parse(raw)
                .map_err(|e| format!("template `{source}`: slot `{name}`: {e}"))?;
            slots.insert(name.clone(), kind);
        }
        if !slots.contains_key("prompt") {
            return Err(format!(
                "template `{source}` declares no `prompt` slot, which every lane fills"
            ));
        }

        let mut buckets = BTreeMap::new();
        if let Some(map) = meta.get("buckets").and_then(Value::as_object) {
            for (name, spec) in map {
                let spec = spec.as_str().ok_or_else(|| {
                    format!("template `{source}`: bucket `{name}` must be a `\"WxH->WxH\"` string")
                })?;
                // Parse now so a typo in a shipped template is a load error, not a bad render.
                parse_bucket(spec)
                    .map_err(|e| format!("template `{source}`: bucket `{name}`: {e}"))?;
                buckets.insert(name.clone(), spec.to_string());
            }
        }

        let tail = match meta.get("upscale_tail") {
            None => None,
            Some(raw) => {
                let raw = raw.as_object().ok_or_else(|| {
                    format!("template `{source}`: `_meta.upscale_tail` is not an object")
                })?;
                let nodes = raw
                    .get("nodes")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect::<Vec<_>>()
                    })
                    .filter(|nodes| !nodes.is_empty())
                    .ok_or_else(|| {
                        format!("template `{source}`: `_meta.upscale_tail.nodes` names no node")
                    })?;
                let save_node = raw
                    .get("save_node")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        format!("template `{source}`: `_meta.upscale_tail.save_node` is missing")
                    })?
                    .to_string();
                let bypass_to = raw.get("bypass_to").cloned().ok_or_else(|| {
                    format!(
                        "template `{source}`: `_meta.upscale_tail.bypass_to` is missing — the \
                         save node's `images` input when the tail is off"
                    )
                })?;
                Some(UpscaleTail {
                    nodes,
                    save_node,
                    bypass_to,
                })
            }
        };

        let savers = match meta.get("savers") {
            None => BTreeMap::new(),
            Some(raw) => {
                let raw = raw.as_object().ok_or_else(|| {
                    format!("template `{source}`: `_meta.savers` is not an object")
                })?;
                let mut savers = BTreeMap::new();
                for (format, node) in raw {
                    let class =
                        node.get("class_type")
                            .and_then(Value::as_str)
                            .ok_or_else(|| {
                                format!(
                            "template `{source}`: saver `{format}` needs a `class_type` string"
                        )
                            })?;
                    if !class.starts_with("Save") {
                        return Err(format!(
                            "template `{source}`: saver `{format}` names class `{class}`, and a \
                             saver has to be a node that writes a file (`Save…`)"
                        ));
                    }
                    if node.get("inputs").and_then(Value::as_object).is_none() {
                        return Err(format!(
                            "template `{source}`: saver `{format}` has no `inputs` object"
                        ));
                    }
                    savers.insert(format.clone(), node.clone());
                }
                savers
            }
        };

        let save_node = match object.iter().find(|(_, node)| {
            node.get("class_type")
                .and_then(Value::as_str)
                .is_some_and(|class| class.starts_with("Save"))
        }) {
            Some((id, _)) => id.clone(),
            None => {
                return Err(format!(
                    "template `{source}` has no save node: a node whose `class_type` starts with \
                     `Save` is what the output is collected from"
                ))
            }
        };

        Ok(Self {
            lane: lane.to_string(),
            model: model.to_string(),
            source: source.to_string(),
            slots,
            buckets,
            tail,
            save_node,
            savers,
            graph: doc,
        })
    }

    /// The template stems a directory offers, sorted: the `model` enum's source.
    pub fn models_in(dir: &Path, lane: &str) -> Vec<String> {
        let mut names = Self::models_on_disk(dir, lane);
        // `#1851`, `#1852`: a fresh install has no template directory and still offers the shipped
        // lanes — which is what makes a template swap a one-file change. Every lane, image
        // included: an enum that omits the graph the default names is a worse lie than no enum.
        for (_, name, _) in builtin_templates()
            .into_iter()
            .filter(|(l, _, _)| *l == lane)
        {
            if !names.iter().any(|n| n == name) {
                names.push(name.to_string());
            }
        }
        names.sort();
        names
    }

    fn models_on_disk(dir: &Path, lane: &str) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir.join(lane))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let path = entry.path();
                (path.extension().and_then(|e| e.to_str()) == Some("json"))
                    .then(|| {
                        path.file_stem()
                            .and_then(|s| s.to_str())
                            .map(str::to_string)
                    })
                    .flatten()
            })
            .collect();
        if lane == "image"
            && !names
                .iter()
                .any(|n| n == crate::config::DEFAULT_IMAGE_MODEL)
            && !dir.join(lane).join("qwen-image-2.1.json").is_file()
        {
            names.push(crate::config::DEFAULT_IMAGE_MODEL.to_string());
        }
        names.sort();
        names.dedup();
        names
    }

    /// Fill the graph: substitute every declared slot, drop the upscale tail when it is off, and
    /// refuse anything still holding a `{{...}}`.
    pub fn fill(&self, values: &BTreeMap<String, Value>, upscale: bool) -> Result<Value, String> {
        let mut graph = self.graph.clone();
        if !upscale {
            if let Some(tail) = &self.tail {
                if let Some(nodes) = graph.as_object_mut() {
                    for id in &tail.nodes {
                        nodes.remove(id);
                    }
                }
                let save = graph
                    .get_mut(&tail.save_node)
                    .and_then(|node| node.get_mut("inputs"))
                    .and_then(Value::as_object_mut)
                    .ok_or_else(|| {
                        format!(
                            "template `{}`: save node `{}` has no `inputs` object to rewire",
                            self.source, tail.save_node
                        )
                    })?;
                save.insert("images".to_string(), tail.bypass_to.clone());
            }
        }
        // The graph is checked *before* it is filled: a placeholder the template names but no value
        // covers is the template's mistake and gets a sentence about that. Scanning after filling
        // instead was wrong in the other direction — a prompt or a lyric containing `{{…}}` (a
        // literal brace pair in someone's words) failed as if the template were broken.
        if let Some(missing) = unfilled_placeholder(&graph, values) {
            return Err(format!(
                "template `{}` uses `{{{{{missing}}}}}` and `_meta.slots` declares no such slot — \
                 declare it, or drop it from the graph",
                self.source
            ));
        }
        substitute(&mut graph, values);
        Ok(graph)
    }

    /// `#1852`: swap the save node for the one this format names. The id does not move, so the
    /// collection anchor and `@save` marker stay valid; the node body comes from the template, so
    /// the lane still builds no graph of its own.
    pub fn with_saver(
        &self,
        mut graph: Value,
        format: &str,
        values: &BTreeMap<String, Value>,
    ) -> Result<Value, String> {
        let Some(saver) = self.savers.get(format) else {
            let offered: Vec<&str> = self.savers.keys().map(String::as_str).collect();
            return Err(format!(
                "template `{}` cannot save `{format}`: it offers {}",
                self.source,
                if offered.is_empty() {
                    "no formats at all (`_meta.savers` is missing)".to_string()
                } else {
                    offered.join(", ")
                }
            ));
        };
        let mut saver = saver.clone();
        if let Some(missing) = unfilled_placeholder(&saver, values) {
            return Err(format!(
                "template `{}`: saver `{format}` uses `{{{{{missing}}}}}` and the lane fills no \
                 such value",
                self.source
            ));
        }
        substitute(&mut saver, values);
        let nodes = graph
            .as_object_mut()
            .ok_or_else(|| format!("template `{}` is not an object of nodes", self.source))?;
        nodes.insert(self.save_node.clone(), saver);
        Ok(graph)
    }

    /// The canvas for `aspect`: `[generation]`'s own list wins, the template's `_meta` is next.
    pub fn bucket(
        &self,
        aspect: &str,
        configured: &BTreeMap<String, String>,
    ) -> Result<Bucket, String> {
        let spec = configured
            .get(aspect)
            .or_else(|| self.buckets.get(aspect))
            .ok_or_else(|| {
                let mut known: Vec<&str> = configured.keys().map(String::as_str).collect();
                known.extend(self.buckets.keys().map(String::as_str));
                known.sort_unstable();
                known.dedup();
                format!(
                    "`{aspect}` is not a canvas bucket; `{}` declares {}. Set \
                     `[generation.image] aspect_buckets.{aspect}` to `\"WxH->WxH\"` to add it",
                    self.source,
                    known.join(", ")
                )
            })?;
        parse_bucket(spec)
    }
}

/// A canvas: the size sampled natively, and the size delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bucket {
    pub native: (u32, u32),
    pub final_dims: (u32, u32),
}

/// Parse `"1376x768->3840x2160"`. The arrow is optional (`"1024x1024"` samples and delivers one
/// size), and both sides must be non-zero so a typo cannot ask for a 0-pixel render.
pub fn parse_bucket(spec: &str) -> Result<Bucket, String> {
    let spec = spec.trim();
    let (native, final_dims) = match spec.split_once("->") {
        Some((a, b)) => (a.trim(), b.trim()),
        None => (spec, spec),
    };
    let dims = |raw: &str| -> Result<(u32, u32), String> {
        let (w, h) = raw
            .split_once(['x', 'X'])
            .ok_or_else(|| format!("`{raw}` is not `WxH`"))?;
        let w: u32 = w
            .trim()
            .parse()
            .map_err(|_| format!("`{raw}`: width is not a number"))?;
        let h: u32 = h
            .trim()
            .parse()
            .map_err(|_| format!("`{raw}`: height is not a number"))?;
        if w == 0 || h == 0 {
            return Err(format!("`{raw}`: a canvas cannot be 0 pixels"));
        }
        Ok((w, h))
    };
    Ok(Bucket {
        native: dims(native)?,
        final_dims: dims(final_dims)?,
    })
}

/// Substitute `{{name}}` in every string value: a whole-string placeholder takes the value's own
/// JSON type (so `"{{width}}"` becomes a number), and an embedded one is replaced as text.
fn substitute(value: &mut Value, values: &BTreeMap<String, Value>) {
    match value {
        Value::Object(map) => {
            for inner in map.values_mut() {
                substitute(inner, values);
            }
        }
        Value::Array(items) => {
            for item in items {
                substitute(item, values);
            }
        }
        Value::String(text) => {
            if let Some(name) = whole_placeholder(text) {
                if let Some(replacement) = values.get(name) {
                    *value = replacement.clone();
                    return;
                }
            }
            *text = substitute_text(text, values);
        }
        _ => {}
    }
}

/// One left-to-right pass over a template string.
///
/// It used to `replace` each name in turn over the whole string, which meant a *value* containing
/// `{{another_slot}}` was expanded by a later iteration — a prompt with a literal brace pair could
/// pull a checkpoint filename into itself. Here each token is looked up once and a replacement's
/// text is never rescanned.
fn substitute_text(text: &str, values: &BTreeMap<String, Value>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else {
            // An unclosed `{{` is a template typo; leave it as written so it reads like one.
            out.push_str(&rest[start..]);
            return out;
        };
        let name = after[..end].trim();
        match values.get(name) {
            Some(replacement) => out.push_str(&scalar_text(replacement)),
            None => out.push_str(&rest[start..start + 2 + end + 2]),
        }
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    out
}

/// The first placeholder in `value` that `values` cannot fill — the template's own mistake.
fn unfilled_placeholder(value: &Value, values: &BTreeMap<String, Value>) -> Option<String> {
    match value {
        Value::String(text) => {
            let mut rest = text.as_str();
            while let Some(start) = rest.find("{{") {
                let after = &rest[start + 2..];
                let end = after.find("}}")?;
                let name = after[..end].trim();
                if !name.is_empty() && !values.contains_key(name) {
                    return Some(name.to_string());
                }
                rest = &after[end + 2..];
            }
            None
        }
        Value::Array(items) => items
            .iter()
            .find_map(|item| unfilled_placeholder(item, values)),
        Value::Object(map) => map
            .values()
            .find_map(|inner| unfilled_placeholder(inner, values)),
        _ => None,
    }
}

/// `"{{width}}"` → `Some("width")`; anything else → `None`.
fn whole_placeholder(text: &str) -> Option<&str> {
    let trimmed = text.trim();
    let inner = trimmed.strip_prefix("{{")?.strip_suffix("}}")?;
    (!inner.contains(['{', '}'])).then_some(inner.trim())
}

/// A fill value as text, for a placeholder embedded in a longer string.
fn scalar_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// A hook pair around the render, so the GPU hand-off (`#1853`) is a seam rather than client code.
#[async_trait::async_trait]
pub trait RenderHook: Send + Sync {
    /// Before anything is queued: evict a resident model, wait for VRAM. An `Err` means the cards
    /// were not freed, so the render must not start — starting anyway is the OOM.
    async fn before_render(&self, lane: &str) -> Result<(), String>;
    /// After the job ends, successfully or not: hand the card back. A failure here is a warning
    /// beside the finished render, never a lost render: a bad hand-back is not worth the picture.
    async fn after_render(&self, lane: &str, ok: bool) -> Option<String>;
}

/// The configured `pre_render`/`post_render` argv pair, run without a shell (`#1853`).
///
/// No shell means no interpolation surprise and no wrapper to leak: the argv is what runs, and a
/// timed-out hook is killed with its process group, which is the `#1800` lesson applied here.
pub struct CommandHook {
    pre: Vec<String>,
    post: Vec<String>,
    timeout: Duration,
}

impl CommandHook {
    /// `None` when both commands are empty: an unconfigured hand-off adds no work at all.
    pub fn from_config(gpu: &crate::config::GenerationGpuConfig) -> Option<Self> {
        gpu.is_configured().then(|| Self {
            pre: gpu.pre_render.clone(),
            post: gpu.post_render.clone(),
            timeout: Duration::from_secs(gpu.timeout_secs.max(1)),
        })
    }
}

#[async_trait::async_trait]
impl RenderHook for CommandHook {
    async fn before_render(&self, lane: &str) -> Result<(), String> {
        if self.pre.is_empty() {
            return Ok(());
        }
        run_hook(&self.pre, self.timeout, "pre_render", lane)
            .await
            .map(|_| ())
    }

    async fn after_render(&self, lane: &str, ok: bool) -> Option<String> {
        if self.post.is_empty() {
            return None;
        }
        let _ = ok;
        run_hook(&self.post, self.timeout, "post_render", lane)
            .await
            .err()
            .map(|e| {
                format!(
                    "{e} — the render stands, but nothing was handed back; the next run may find \
                     the cards still held"
                )
            })
    }
}

/// Run one hook argv, killing its process group when the deadline passes.
async fn run_hook(
    argv: &[String],
    timeout: Duration,
    key: &str,
    lane: &str,
) -> Result<String, String> {
    let Some(program) = argv.first() else {
        return Err(format!("`[generation.gpu] {key}` names no program"));
    };
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(&argv[1..])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.as_std_mut().process_group(0);
    }
    let child = cmd.spawn().map_err(|e| {
        format!("`[generation.gpu] {key}` (`{program}`, {lane}) could not start: {e}")
    })?;
    let pid = child.id();
    match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(out)) if out.status.success() => {
            let said = String::from_utf8_lossy(&out.stderr).trim().to_string();
            Ok(if said.is_empty() {
                program.clone()
            } else {
                said
            })
        }
        Ok(Ok(out)) => {
            let said = String::from_utf8_lossy(&out.stderr).trim().to_string();
            Err(format!(
                "`[generation.gpu] {key}` (`{})` {}: {}",
                argv.join(" "),
                out.status,
                crate::tools::truncate(said, 400)
            ))
        }
        Ok(Err(e)) => Err(format!(
            "`[generation.gpu] {key}` (`{program}`) could not be waited on: {e}"
        )),
        Err(_) => {
            // The whole group, because the hook is usually a script that starts the real worker.
            #[cfg(unix)]
            if let Some(pid) = pid {
                unsafe {
                    libc::kill(-(pid as i32), libc::SIGKILL);
                }
            }
            Err(format!(
                "`[generation.gpu] {key}` (`{}`) did not finish within {}s and was killed",
                argv.join(" "),
                timeout.as_secs()
            ))
        }
    }
}

/// A finished render, before it is written anywhere.
#[derive(Debug, Clone)]
pub struct Rendered {
    pub bytes: Vec<u8>,
    pub prompt_id: String,
    pub filename: String,
    pub native: (u32, u32),
    pub final_dims: (u32, u32),
    /// Hooks that failed after the work was done: a hand-back that did not happen is a warning
    /// beside the render, not a reason to lose it.
    pub warnings: Vec<String>,
}

/// One clip to render (`#1851`). Plain T2V leaves every image empty; the mode is decided by which
/// ones are named, and the template variant follows from that — not from a flag.
#[derive(Debug, Clone, Default)]
pub struct VideoRequest {
    pub prompt: String,
    pub model: Option<String>,
    /// Clip length in seconds, already clamped to the model's range by the caller.
    pub seconds: u32,
    pub seed: u64,
    /// The first frame (I2V) and the last frame (first+last): already staged on the server.
    pub first_frame: Option<String>,
    pub last_frame: Option<String>,
    /// `#1869`: a reference picture (Ref2VA) — identity conditioning, already staged on the server.
    pub reference: Option<String>,
}

impl VideoRequest {
    /// `plain` / `i2v` / `firstlast` / `ref2v`: what the template file is named after.
    pub fn mode(&self) -> &'static str {
        if self.reference.is_some() {
            return "ref2v";
        }
        match (self.first_frame.is_some(), self.last_frame.is_some()) {
            (_, true) => "firstlast",
            (true, false) => "i2v",
            (false, false) => "plain",
        }
    }

    /// The template stem: the plain one is the configured model, the modes are suffixed variants.
    pub fn template_stem(&self, configured: &str) -> String {
        match self.mode() {
            "plain" => configured.to_string(),
            mode => format!("{configured}-{mode}"),
        }
    }
}

/// `#1852`: one song. The style string carries language, genre, vocal character and tempo (YuE 2
/// has no separate inputs for them), and `format` picks the template's saver.
#[derive(Debug, Clone, Default)]
pub struct MusicRequest {
    pub prompt: String,
    pub model: Option<String>,
    /// The style tag line: language first, then genre, vocal, tempo, instruments.
    pub style: String,
    /// Section-tagged lyrics (`[Verse 1]`, `[Chorus]`). Empty = instrumental.
    pub lyrics: String,
    /// A cap, not a target: the model may finish the song earlier.
    pub max_duration: u32,
    pub seed: u64,
    /// `flac` | `mp3` | `opus`, already checked against the template's savers.
    pub format: String,
    /// `SaveAudioMP3` / `SaveAudioOpus` quality, checked against the template's own list.
    pub quality: String,
}

/// `#3202`: cancels a queued ComfyUI job when the future that queued it is dropped without ever
/// reaching its own `cancel`.
///
/// `run_job` awaits `wait_for`, and a caller's per-call cancel (`#3087`) drops that future rather
/// than letting it return: the job stayed queued and the GPU went on rendering it. `Drop` cannot
/// await, so the guard hands the two requests to a detached task. Disarmed the moment the job ends
/// by itself, so a finished render is never interrupted.
struct JobCancelGuard<'a> {
    renderer: &'a Renderer,
    /// Owned, not borrowed: the guard lives until the `Rendered` this call returns, which carries
    /// the id out with it.
    prompt_id: String,
    armed: bool,
}

impl<'a> JobCancelGuard<'a> {
    fn new(renderer: &'a Renderer, prompt_id: &str) -> Self {
        Self {
            renderer,
            prompt_id: prompt_id.to_string(),
            armed: true,
        }
    }

    /// The job reached an answer of its own: nothing here may interrupt it any more.
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for JobCancelGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.renderer.cancel_detached(&self.prompt_id);
        }
    }
}

/// `#3202`: the same hand-off for the post-render hook.
///
/// `after_render` is what puts the resident writer back on its cards (`#1853`). A generation future
/// dropped mid-render never reached the line that awaits it, so the hook was skipped and the next
/// run found the cards still held. Armed before the job is queued and disarmed once the hook has
/// run for real; `Drop` gives it to a detached task with `ok = false`, which is the truth about a
/// render nobody waited for.
struct HookGuard {
    hook: Option<Arc<dyn RenderHook>>,
    lane: &'static str,
    armed: bool,
}

impl HookGuard {
    fn new(hook: &Option<Arc<dyn RenderHook>>, lane: &'static str) -> Self {
        Self {
            hook: hook.clone(),
            lane,
            armed: hook.is_some(),
        }
    }

    /// The render reached its own ending: the hook ran, or the caller is about to run it.
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for HookGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Some(hook) = self.hook.clone() else {
            return;
        };
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let lane = self.lane;
        tokio::spawn(async move {
            let _ = hook.after_render(lane, false).await;
        });
    }
}

/// The ComfyUI client: plain HTTP against the root, no OpenAI dialect.
#[derive(Debug, Clone)]
pub struct Renderer {
    pub route: GenerationRoute,
    pub image: ImageGenerationConfig,
    pub video: crate::config::VideoGenerationConfig,
    pub music: crate::config::MusicGenerationConfig,
    pub template_dir: PathBuf,
    pub output_dir: Option<PathBuf>,
    pub max_bytes: usize,
    client: reqwest::Client,
}

/// `#1868`: one picture. `reference` present makes the call an instruction edit — a different
/// template and a different canvas rule, the same one-tool-two-modes shape the video lane has.
#[derive(Debug, Clone, Default)]
pub struct ImageRequest {
    pub prompt: String,
    /// The canvas bucket; consulted only for text-to-image.
    pub aspect: String,
    pub seed: u64,
    pub model: Option<String>,
    /// The source picture, already staged on the server by the caller.
    pub reference: Option<String>,
    /// The source picture's own canvas, read from its header before the upload: an edit is
    /// composed on the source's grid, never on an aspect bucket.
    pub source_dims: Option<(u32, u32)>,
}

/// The suffix that turns a text-to-image stem into its edit variant.
pub const EDIT_SUFFIX: &str = "-edit";

impl ImageRequest {
    pub fn new(prompt: impl Into<String>, aspect: impl Into<String>, seed: u64) -> Self {
        Self {
            prompt: prompt.into(),
            aspect: aspect.into(),
            seed,
            ..Self::default()
        }
    }

    pub fn with_model(mut self, model: Option<&str>) -> Self {
        self.model = model.map(str::to_string);
        self
    }

    /// An edit of `reference`, whose canvas was read from the file as `dims`.
    pub fn with_reference(mut self, reference: &str, dims: (u32, u32)) -> Self {
        self.reference = Some(reference.to_string());
        self.source_dims = Some(dims);
        self
    }

    /// `text` / `edit`: what the template file is named after.
    pub fn mode(&self) -> &'static str {
        if self.reference.is_some() {
            "edit"
        } else {
            "text"
        }
    }

    /// The template stem: the text one is the configured model, the edit variant is suffixed.
    pub fn template_stem(&self, configured: &str) -> String {
        match (self.reference.is_some(), configured.ends_with(EDIT_SUFFIX)) {
            (true, false) => format!("{configured}{EDIT_SUFFIX}"),
            _ => configured.to_string(),
        }
    }
}

/// The grid an edit samples on: the source's aspect at about `resolution²` pixels, snapped to a
/// multiple of 32 — the rule `TextEncodeQwenImage21` itself applies to `image_1`, restated here so
/// the answer can name the canvas it actually wrote.
pub fn reference_grid(dims: (u32, u32)) -> (u32, u32) {
    const SIDE: f64 = 1024.0;
    let (w, h) = (dims.0.max(1) as f64, dims.1.max(1) as f64);
    let scale = (SIDE * SIDE / (w * h)).sqrt();
    let snap = |v: f64| -> u32 {
        let snapped = (v * scale / 32.0).round() as u32 * 32;
        snapped.max(32)
    };
    (snap(w), snap(h))
}

/// The pixel size written in a PNG, JPEG or WebP header, or `None` for anything else.
///
/// An edit takes its canvas from the source, so the lane has to know it before the graph is
/// built — and it cannot ask the server, because the graph is validated before anything is queued.
pub fn image_dims(bytes: &[u8]) -> Option<(u32, u32)> {
    const PNG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    if bytes.starts_with(&PNG) {
        // Signature, then the IHDR length and type (8 bytes), then width and height.
        let be = |at: usize| -> Option<u32> {
            Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
        };
        if bytes.get(12..16)? != b"IHDR" {
            return None;
        }
        return Some((be(16)?, be(20)?));
    }
    if bytes.starts_with(&[0xff, 0xd8]) {
        // The frame header is one of the SOFn markers; several are "not a frame".
        let mut at = 2usize;
        while at < bytes.len() {
            // `#2846`: a marker is preceded by any number of `0xFF` fill bytes (`0xFF 0xFF
            // 0xC0`), and a segment that is a marker on its own — `0x01` (TEM) and `0xD0`–`0xD9`
            // (RSTn, SOI, EOI) — has no length field after it. Assuming `at + 1` is the marker
            // and `at + 2..4` the length read a segment's own payload as a length.
            while at < bytes.len() && bytes[at] == 0xff {
                at += 1;
            }
            if at >= bytes.len() {
                return None;
            }
            let marker = bytes[at];
            at += 1;
            let standalone = marker == 0x01 || (0xd0..=0xd9).contains(&marker);
            if standalone {
                continue;
            }
            let len = u16::from_be_bytes(bytes.get(at..at + 2)?.try_into().ok()?) as usize;
            let is_frame = matches!(marker, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf);
            if is_frame {
                // The frame header sits after the two length bytes: precision, height, width.
                let h = u16::from_be_bytes(bytes.get(at + 3..at + 5)?.try_into().ok()?);
                let w = u16::from_be_bytes(bytes.get(at + 5..at + 7)?.try_into().ok()?);
                return Some((u32::from(w), u32::from(h)));
            }
            at += len;
        }
        return None;
    }
    if bytes.starts_with(b"RIFF") && bytes.get(8..12)? == b"WEBP" {
        let chunk = bytes.get(12..16)?;
        return match chunk {
            b"VP8X" => {
                // Three little-endian bytes each, minus one: the field is the size less one.
                let side = |at: usize| -> Option<u32> {
                    let b = bytes.get(at..at + 3)?;
                    Some((u32::from(b[0]) | (u32::from(b[1]) << 8) | (u32::from(b[2]) << 16)) + 1)
                };
                Some((side(24)?, side(27)?))
            }
            // Lossy: the frame header carries 14-bit dimensions after the 3-byte start code,
            // with the keyframe flag clear of the two fields.
            b"VP8 " => {
                let at = 26usize;
                Some((
                    u32::from(u16::from_le_bytes([*bytes.get(at)?, *bytes.get(at + 1)?]) & 0x3fff),
                    u32::from(
                        u16::from_le_bytes([*bytes.get(at + 2)?, *bytes.get(at + 3)?]) & 0x3fff,
                    ),
                ))
            }
            // Lossless: 14 bits each, packed across four bytes.
            b"VP8L" => {
                let b = bytes.get(21..25)?;
                let bits = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
                Some(((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1))
            }
            _ => None,
        };
    }
    None
}

impl Renderer {
    pub fn new(
        route: GenerationRoute,
        image: ImageGenerationConfig,
        video: crate::config::VideoGenerationConfig,
        music: crate::config::MusicGenerationConfig,
        template_dir: PathBuf,
        output_dir: Option<PathBuf>,
        max_bytes: u64,
    ) -> Result<Self, String> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| format!("cannot build the ComfyUI HTTP client: {e}"))?;
        Ok(Self {
            route,
            image,
            video,
            music,
            template_dir,
            output_dir,
            max_bytes: max_bytes.max(1) as usize,
            client,
        })
    }

    /// The base URL's path with `path` joined onto it, keeping its query and fragment.
    ///
    /// `#2221`: this was `format!("{}{}", base_url, path)`, so a `base_url` carrying a query —
    /// `?access_token=…`, which the config comments and tests expect — put `/object_info`,
    /// `/prompt` and `/view` *inside* the query value and every request missed. `AudioRoute`
    /// has joined onto `Url::path` since `#1881`.
    pub fn url(&self, path: &str) -> String {
        let base = self.route.base_url.trim();
        match reqwest::Url::parse(base) {
            Ok(mut url) => {
                let joined = format!(
                    "{}/{}",
                    url.path().trim_end_matches('/'),
                    path.trim_start_matches('/')
                );
                url.set_path(&joined);
                url.to_string()
            }
            Err(_) => format!("{}{}", base.trim_end_matches('/'), path),
        }
    }

    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let mut req = self.client.request(method, self.url(path));
        if let Some(key) = &self.route.api_key {
            req = req.bearer_auth(key);
        }
        req
    }

    /// A JSON or error body, read a chunk at a time under [`JSON_READ_CAP`] (`#2090`).
    ///
    /// `resp.text()` allocated the whole answer before the caller looked at it — for a body whose
    /// only use is a 400-character snippet or a `prompt_id`. A read that breaks off, and a body
    /// over the ceiling, are both `Err`: the callers that only want a snippet keep their old
    /// `unwrap_or_default`, and `is_lost` keeps refusing to read a partial answer as "the job is
    /// gone".
    async fn body_text(mut resp: reqwest::Response) -> Result<String, ()> {
        let mut raw = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(|_| ())? {
            if raw.len() + chunk.len() > JSON_READ_CAP {
                return Err(());
            }
            raw.extend_from_slice(&chunk);
        }
        Ok(String::from_utf8_lossy(&raw).into_owned())
    }

    /// `/system_stats`, for `setup` and `doctor`: the ComfyUI version it answers with.
    pub async fn probe(&self) -> Result<String, String> {
        let resp = self
            .request(reqwest::Method::GET, "/system_stats")
            .send()
            .await
            .map_err(|e| {
                format!(
                    "`{}` did not answer: {}",
                    shown_url(&self.route.base_url),
                    redacted_error(&e)
                )
            })?;
        let status = resp.status();
        let text = Self::body_text(resp).await.unwrap_or_default();
        if !status.is_success() {
            return Err(format!(
                "`{}` answered HTTP {status}: {}",
                shown_url(&self.route.base_url),
                crate::tools::truncate(text, 400)
            ));
        }
        let value: Value = serde_json::from_str(&text).map_err(|e| {
            format!(
                "`{}` answered something that is not JSON: {e}",
                shown_url(&self.route.base_url)
            )
        })?;
        let version = value
            .get("system")
            .and_then(|s| s.get("comfyui_version"))
            .and_then(Value::as_str)
            .unwrap_or("version unknown");
        Ok(version.to_string())
    }

    /// `/object_info`, which answers every class type and every COMBO list the server has.
    pub async fn object_info(&self) -> Result<Value, String> {
        let resp = self
            .request(reqwest::Method::GET, "/object_info")
            .send()
            .await
            .map_err(|e| {
                format!(
                    "`{}` did not answer /object_info: {}",
                    shown_url(&self.route.base_url),
                    redacted_error(&e)
                )
            })?;
        let status = resp.status();
        let text = Self::body_text(resp).await.unwrap_or_default();
        if !status.is_success() {
            return Err(format!("/object_info answered HTTP {status}"));
        }
        serde_json::from_str(&text).map_err(|e| format!("/object_info is not JSON: {e}"))
    }

    /// Render one picture (`#1850`, `#1868`). Every failure before the queue names what to change.
    pub async fn render_image(
        &self,
        request: &ImageRequest,
        hook: Option<Arc<dyn RenderHook>>,
    ) -> Result<Rendered, String> {
        let configured = self.image.model.trim();
        let configured = if configured.is_empty() {
            crate::config::DEFAULT_IMAGE_MODEL
        } else {
            configured
        };
        let editing = request.reference.is_some();
        let stem = match request.model.as_deref().map(str::trim) {
            Some(name) if !name.is_empty() && editing && !name.ends_with(EDIT_SUFFIX) => {
                format!("{name}{EDIT_SUFFIX}")
            }
            Some(name) if !name.is_empty() => name.to_string(),
            _ => request.template_stem(configured),
        };
        let mut graph;
        let bucket;
        // Template first: a missing or broken file is a config error, not a reason to touch a GPU.
        {
            let template = Template::load(&self.template_dir, "image", &stem)?;
            // `#1868`: an edit's canvas is the SOURCE picture's grid, never an aspect bucket —
            // a bucket centre-crops the composition (measured: a quarter of a 3:4 photo).
            bucket = match &request.reference {
                Some(_) => {
                    let dims = request.source_dims.ok_or_else(|| {
                        format!(
                            "template `{stem}` is an edit and takes its canvas from the source \
                             picture, but the caller read no size from the file — an edit cannot \
                             fall back to an aspect bucket without cropping the source"
                        )
                    })?;
                    let grid = reference_grid(dims);
                    Bucket {
                        native: grid,
                        final_dims: grid,
                    }
                }
                None => template.bucket(&request.aspect, &self.image.aspect_buckets)?,
            };
            let mut values: BTreeMap<String, Value> = BTreeMap::new();
            insert_str(&mut values, "prompt", &request.prompt);
            insert_num(&mut values, "seed", request.seed);
            // `#1868`: one reference per edit is the shape this build ships; more is a tool-shape
            // decision (one tool with `images: []` or several tools), tracked separately.
            if let Some(reference) = &request.reference {
                insert_str(&mut values, "image_1", reference);
            }
            insert_num(&mut values, "width", bucket.native.0);
            insert_num(&mut values, "height", bucket.native.1);
            insert_num(
                &mut values,
                "final_width",
                if self.image.upscale {
                    bucket.final_dims.0
                } else {
                    bucket.native.0
                },
            );
            insert_num(
                &mut values,
                "final_height",
                if self.image.upscale {
                    bucket.final_dims.1
                } else {
                    bucket.native.1
                },
            );
            insert_num(&mut values, "steps", self.image.steps);
            values.insert("cfg".into(), Value::from(self.image.cfg_scale));
            insert_str(&mut values, "sampler", &self.image.sampler);
            insert_str(&mut values, "scheduler", &self.image.scheduler);
            insert_str(&mut values, "unet", &self.image.unet);
            insert_str(&mut values, "clip", &self.image.clip);
            insert_str(&mut values, "vae", &self.image.vae);
            insert_str(&mut values, "upscale_model", &self.image.upscale_model);
            // The same contract the video and music lanes keep: a template that declares a slot
            // this lane cannot fill is refused here, before the card. Without it an image template
            // asking for `negative_prompt` reached the queue and failed as an unfilled placeholder,
            // which blamed `_meta.slots` for something it had declared.
            let unknown: Vec<&str> = template
                .slots
                .keys()
                .filter(|name| !values.contains_key(*name))
                .map(String::as_str)
                .collect();
            if !unknown.is_empty() {
                return Err(format!(
                    "template `{}` declares {} the image lane cannot fill ({}); this build fills {}",
                    stem,
                    if unknown.len() == 1 { "a slot" } else { "slots" },
                    unknown.join(", "),
                    values.keys().cloned().collect::<Vec<_>>().join(", ")
                ));
            }
            // Only the slots the template declares reach the graph; an undeclared one is dropped
            // here and would otherwise be a leftover `{{…}}`, which `fill` refuses by name.
            let declared: BTreeMap<String, Value> = values
                .into_iter()
                .filter(|(name, _)| template.slots.contains_key(name))
                .collect();
            graph = template.fill(&declared, self.image.upscale)?;
            graph = attach_save_marker(graph, &template.save_node);
        }

        // One render at a time, process-wide.
        let guard = RENDER_LOCK.try_lock().map_err(|_| {
            "a generation job is already running in this process — wait for it to finish"
                .to_string()
        })?;

        // The server's own opinion of the graph, fetched before anything is evicted or queued: a
        // COMBO value it does not have would otherwise be rejected *after* the GPU was cleared.
        let info = self.object_info().await?;
        validate_graph(&graph, &info)?;

        if let Some(hook) = &hook {
            hook.before_render("image").await?;
        }
        let started = SystemTime::now();
        // `#3202`: armed for the length of the render, so a dropped future still hands the card
        // back (`HookGuard`).
        let mut handback = HookGuard::new(&hook, "image");
        let result = self
            .run_job(&graph, &bucket, started, self.route.timeout)
            .await;
        handback.disarm();
        let warning = match (&hook, &result) {
            (Some(hook), _) => hook.after_render("image", result.is_ok()).await,
            (None, _) => None,
        };
        drop(guard);
        match result {
            Ok(mut rendered) => {
                if let Some(warning) = warning {
                    rendered.warnings.push(warning);
                }
                Ok(rendered)
            }
            // A failed hand-back on a failed render used to be dropped with the `warnings` field:
            // the caller heard only the render error and nothing about the resident model still
            // being away from its cards.
            Err(e) => Err(match warning {
                Some(warning) => {
                    format!("{e} — and the hand-back after it did not finish: {warning}")
                }
                None => e,
            }),
        }
    }

    /// Render one clip (`#1851`). The graph comes from the template the mode names; nothing about H3
    /// lives in Rust, which is what makes a second video architecture a file.
    pub async fn render_video(
        &self,
        request: &VideoRequest,
        hook: Option<Arc<dyn RenderHook>>,
    ) -> Result<Rendered, String> {
        let configured = self.video.model.trim();
        let configured = if configured.is_empty() {
            crate::config::DEFAULT_VIDEO_MODEL
        } else {
            configured
        };
        let stem = match request.model.as_deref().map(str::trim) {
            Some(name) if !name.is_empty() => name.to_string(),
            _ => request.template_stem(configured),
        };
        if request.last_frame.is_some() && request.first_frame.is_none() {
            return Err(
                "`last_image` needs `image`: a last frame alone is not a mode H3 has (give the \
                 first frame too, or drop `last_image`)"
                    .to_string(),
            );
        }
        let frames = self.video.frames(request.seconds);
        // The canvas: the two-pass template samples at half the final size and reconstructs it.
        let final_dims = (self.video.width, self.video.height);
        let native = (
            (self.video.width / 2).max(32),
            (self.video.height / 2).max(32),
        );
        let bucket = Bucket { native, final_dims };
        let graph =
            {
                let template = Template::load(&self.template_dir, "video", &stem)?;
                let mut values: BTreeMap<String, Value> = BTreeMap::new();
                insert_str(&mut values, "prompt", &request.prompt);
                insert_num(&mut values, "seed", request.seed);
                // The refine pass must not reuse pass 1's noise.
                insert_num(&mut values, "refine_seed", request.seed.wrapping_add(1));
                insert_num(&mut values, "width", native.0);
                insert_num(&mut values, "height", native.1);
                insert_num(&mut values, "final_width", final_dims.0);
                insert_num(&mut values, "final_height", final_dims.1);
                insert_num(&mut values, "frames", frames);
                insert_num(&mut values, "fps", self.video.fps);
                insert_str(&mut values, "unet", &self.video.unet_fl2v);
                insert_str(&mut values, "clip", &self.video.clip);
                insert_str(&mut values, "vae_video", &self.video.vae_video);
                insert_str(&mut values, "vae_audio", &self.video.vae_audio);
                if let Some(frame) = &request.first_frame {
                    insert_str(&mut values, "first_frame", frame);
                }
                if let Some(frame) = &request.last_frame {
                    insert_str(&mut values, "last_frame", frame);
                }
                // `#1869`: the ref2va checkpoint is a config key, and its template names it.
                insert_str(&mut values, "unet_ref2v", &self.video.unet_ref2v);
                if let Some(reference) = &request.reference {
                    insert_str(&mut values, "reference", reference);
                }
                // A template that declares a slot this lane cannot fill is refused at load, so a
                // variant asking for `unet_ref2v` fails loudly instead of rendering with H3's fl2va.
                let unknown: Vec<&str> = template
                    .slots
                    .keys()
                    .filter(|name| !values.contains_key(*name))
                    .map(String::as_str)
                    .collect();
                if !unknown.is_empty() {
                    return Err(format!(
                    "template `{stem}` declares {} the video lane cannot fill ({}); this build \
                     fills {}",
                    if unknown.len() == 1 { "a slot" } else { "slots" },
                    unknown.join(", "),
                    values.keys().cloned().collect::<Vec<_>>().join(", ")
                ));
                }
                let declared: BTreeMap<String, Value> = values
                    .into_iter()
                    .filter(|(name, _)| template.slots.contains_key(name))
                    .collect();
                let graph = template.fill(&declared, false)?;
                attach_save_marker(graph, &template.save_node)
            };

        let guard = RENDER_LOCK.try_lock().map_err(|_| {
            "a generation job is already running in this process — wait for it to finish"
                .to_string()
        })?;
        let info = self.object_info().await?;
        validate_graph(&graph, &info)?;

        if let Some(hook) = &hook {
            hook.before_render("video").await?;
        }
        let started = SystemTime::now();
        let timeout = Duration::from_secs(self.video.timeout_secs.max(1));
        let mut handback = HookGuard::new(&hook, "video");
        let result = self.run_job(&graph, &bucket, started, timeout).await;
        handback.disarm();
        let warning = match &hook {
            Some(hook) => hook.after_render("video", result.is_ok()).await,
            None => None,
        };
        drop(guard);
        match result {
            Ok(mut rendered) => {
                if let Some(warning) = warning {
                    rendered.warnings.push(warning);
                }
                Ok(rendered)
            }
            Err(e) => Err(match warning {
                Some(warning) => {
                    format!("{e} — and the hand-back after it did not finish: {warning}")
                }
                None => e,
            }),
        }
    }

    /// `#1852`: render one song. Everything is clamped and the saver chosen before the queue, so a
    /// bad format or an unknown quality costs no eviction.
    pub async fn render_music(
        &self,
        request: &MusicRequest,
        hook: Option<Arc<dyn RenderHook>>,
    ) -> Result<Rendered, String> {
        let configured = self.music.model.trim();
        let configured = if configured.is_empty() {
            crate::config::DEFAULT_MUSIC_MODEL
        } else {
            configured
        };
        let stem = match request.model.as_deref().map(str::trim) {
            Some(name) if !name.is_empty() => name.to_string(),
            _ => configured.to_string(),
        };
        let mut values: BTreeMap<String, Value> = BTreeMap::new();
        insert_str(&mut values, "prompt", &request.prompt);
        insert_str(&mut values, "style", &request.style);
        insert_str(&mut values, "lyrics", &request.lyrics);
        insert_num(&mut values, "seed", request.seed);
        insert_num(&mut values, "max_duration", u64::from(request.max_duration));
        insert_num(&mut values, "steps", u64::from(self.music.steps));
        insert_str(&mut values, "sampler", &self.music.sampler);
        insert_str(&mut values, "scheduler", &self.music.scheduler);
        insert_str(&mut values, "ckpt", &self.music.checkpoint);
        insert_str(
            &mut values,
            "filename_prefix",
            &format!(
                "Music/eclipse-{}",
                crate::token::random_hex(4).unwrap_or_else(|_| "0000".into())
            ),
        );
        // The saver's own knob: `quality` is only read by the mp3/opus nodes, and a template
        // without those formats never sees it.
        insert_str(&mut values, "quality", &request.quality);

        let graph =
            {
                let template = Template::load(&self.template_dir, "music", &stem)?;
                let unknown: Vec<&str> = template
                    .slots
                    .keys()
                    .filter(|name| !values.contains_key(*name))
                    .map(String::as_str)
                    .collect();
                if !unknown.is_empty() {
                    return Err(format!(
                    "template `{stem}` declares {} the music lane cannot fill ({}); this build \
                     fills {}",
                    if unknown.len() == 1 { "a slot" } else { "slots" },
                    unknown.join(", "),
                    values.keys().cloned().collect::<Vec<_>>().join(", ")
                ));
                }
                let declared: BTreeMap<String, Value> = values
                    .into_iter()
                    .filter(|(name, _)| template.slots.contains_key(name))
                    .collect();
                let graph = template.fill(&declared, false)?;
                let graph = template.with_saver(graph, &request.format, &declared)?;
                attach_save_marker(graph, &template.save_node)
            };

        let guard = RENDER_LOCK.try_lock().map_err(|_| {
            "a generation job is already running in this process — wait for it to finish"
                .to_string()
        })?;
        let info = self.object_info().await?;
        validate_graph(&graph, &info)?;

        if let Some(hook) = &hook {
            hook.before_render("music").await?;
        }
        let started = SystemTime::now();
        let timeout = Duration::from_secs(self.music.timeout_secs.max(1));
        // Audio has no canvas; the fields exist on `Rendered` for the picture and video lanes.
        let bucket = Bucket {
            native: (0, 0),
            final_dims: (0, 0),
        };
        let mut handback = HookGuard::new(&hook, "music");
        let result = self.run_job(&graph, &bucket, started, timeout).await;
        handback.disarm();
        let warning = match &hook {
            Some(hook) => hook.after_render("music", result.is_ok()).await,
            None => None,
        };
        drop(guard);
        match result {
            Ok(mut rendered) => {
                if let Some(warning) = warning {
                    rendered.warnings.push(warning);
                }
                Ok(rendered)
            }
            Err(e) => Err(match warning {
                Some(warning) => {
                    format!("{e} — and the hand-back after it did not finish: {warning}")
                }
                None => e,
            }),
        }
    }

    /// `POST /upload/image`: put one conditioning frame where the graph can name it.
    pub async fn upload_image(&self, bytes: Vec<u8>, filename: &str) -> Result<String, String> {
        let part = reqwest::multipart::Part::bytes(bytes)
            .file_name(filename.to_string())
            .mime_str("application/octet-stream")
            .map_err(|e| format!("the upload part is not a file: {e}"))?;
        let form = reqwest::multipart::Form::new()
            .part("image", part)
            .text("overwrite", "true")
            .text("type", "input");
        let resp = self
            .request(reqwest::Method::POST, "/upload/image")
            .multipart(form)
            .send()
            .await
            .map_err(|e| {
                format!(
                    "uploading `{filename}` to `{}` failed: {}",
                    shown_url(&self.route.base_url),
                    redacted_error(&e)
                )
            })?;
        let status = resp.status();
        let text = Self::body_text(resp).await.unwrap_or_default();
        if !status.is_success() {
            return Err(format!(
                "`{}` refused the upload of `{filename}` (HTTP {status}): {}",
                shown_url(&self.route.base_url),
                crate::tools::truncate(text.trim().to_string(), 400)
            ));
        }
        let value: Value = serde_json::from_str(&text)
            .map_err(|e| format!("`/upload/image` answered something that is not JSON: {e}"))?;
        let name = value
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .ok_or_else(|| "`/upload/image` answered no `name`".to_string())?;
        let subfolder = value
            .get("subfolder")
            .and_then(Value::as_str)
            .unwrap_or_default();
        Ok(if subfolder.is_empty() {
            name.to_string()
        } else {
            format!("{subfolder}/{name}")
        })
    }

    async fn run_job(
        &self,
        graph: &Value,
        bucket: &Bucket,
        started: SystemTime,
        timeout: Duration,
    ) -> Result<Rendered, String> {
        // The marker says which node is the artifact; it has to be read *before* the graph is
        // stripped, or `collect` falls back to guessing and takes whichever `Save*` node sorts
        // first — a preview node with a lower id would win.
        let save = graph
            .get("@save")
            .and_then(Value::as_str)
            .map(str::to_string);
        let graph = strip_marker(graph);
        let prompt_id = self.submit(&graph).await?;
        // `#3202`: the job is queued from here on, and this future may be dropped — a caller's
        // cancel (`#3087`) drops the whole `generate_image` future. The `Err` arm below never ran,
        // so `/interrupt` + `/queue delete` were never sent and the GPU went on rendering a job
        // nobody wanted. The guard cancels it from `Drop`, where an `await` is not available.
        let mut queued = JobCancelGuard::new(self, &prompt_id);
        let entry = match self.wait_for(&prompt_id, timeout).await {
            Ok(entry) => {
                queued.disarm();
                entry
            }
            Err(e) => {
                // The GPU is not left rendering a job nobody wants.
                queued.disarm();
                self.cancel(&prompt_id).await;
                return Err(e);
            }
        };
        let (filename, bytes) = self.collect(&entry, started, save.as_deref()).await?;
        Ok(Rendered {
            bytes,
            prompt_id,
            filename,
            native: bucket.native,
            final_dims: bucket.final_dims,
            warnings: Vec::new(),
        })
    }

    /// `POST /prompt`. A refusal carries ComfyUI's own body — `node_errors` and all — verbatim.
    pub async fn submit(&self, graph: &Value) -> Result<String, String> {
        let payload = serde_json::json!({
            "prompt": graph,
            "client_id": format!("eclipse-image-{}", crate::token::random_hex(4).unwrap_or_else(|_| "0000".into())),
        });
        let resp = self
            .request(reqwest::Method::POST, "/prompt")
            .json(&payload)
            .send()
            .await
            .map_err(|e| {
                format!(
                    "queueing the render on `{}` failed: {}",
                    shown_url(&self.route.base_url),
                    redacted_error(&e)
                )
            })?;
        let status = resp.status();
        let text = Self::body_text(resp).await.unwrap_or_default();
        if !status.is_success() {
            return Err(format!(
                "ComfyUI refused the graph (HTTP {status}): {}",
                crate::tools::truncate(text.trim().to_string(), 2000)
            ));
        }
        let value: Value = serde_json::from_str(&text)
            .map_err(|e| format!("`POST /prompt` answered something that is not JSON: {e}"))?;
        if let Some(err) = value.get("node_errors").and_then(Value::as_object) {
            if !err.is_empty() {
                return Err(format!(
                    "ComfyUI refused the graph: {}",
                    crate::tools::truncate(text.trim().to_string(), 2000)
                ));
            }
        }
        value
            .get("prompt_id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| "`POST /prompt` answered no `prompt_id`".to_string())
    }

    /// Poll `/history/<id>` until the job lands. A poll that errors before the deadline is
    /// transient — ComfyUI stops answering while it is busy — so it sleeps and tries again.
    pub async fn wait(&self, prompt_id: &str) -> Result<Value, String> {
        self.wait_for(prompt_id, self.route.timeout).await
    }

    /// The same loop with an explicit deadline: a clip is allowed hours, a picture is not.
    pub async fn wait_for(&self, prompt_id: &str, timeout: Duration) -> Result<Value, String> {
        let deadline = Instant::now() + timeout;
        let mut misses = 0u32;
        loop {
            let path = format!("/history/{prompt_id}");
            match self.request(reqwest::Method::GET, &path).send().await {
                Ok(resp) if resp.status().is_success() => {
                    let text = Self::body_text(resp).await.unwrap_or_default();
                    if let Ok(value) = serde_json::from_str::<Value>(&text) {
                        if let Some(entry) = value.get(prompt_id) {
                            let status = entry
                                .get("status")
                                .and_then(|s| s.get("status_str"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            if status == "success" {
                                return Ok(entry.clone());
                            }
                            if status == "error" || !status.is_empty() {
                                return Err(format!(
                                    "the render failed: {}",
                                    crate::tools::truncate(
                                        entry
                                            .get("status")
                                            .cloned()
                                            .unwrap_or(Value::Null)
                                            .to_string(),
                                        1200
                                    )
                                ));
                            }
                        }
                    }
                    misses += 1;
                }
                _ => {
                    misses += 1;
                }
            }
            if misses >= LOST_AFTER_MISSES && self.is_lost(prompt_id).await {
                return Err(format!(
                    "render `{prompt_id}` is in neither `/history` nor `/queue` any more — the \
                     ComfyUI server probably restarted. Nothing was written"
                ));
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "render `{prompt_id}` did not finish within {}s; it has been interrupted so the \
                     GPU is not left rendering for nobody",
                    timeout.as_secs()
                ));
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    /// The TOCTOU guard: present in `/queue` (running or pending) means keep waiting.
    ///
    /// `#1924`: only a *successful* `/queue` answer can say the job is gone. A 5xx from ComfyUI or
    /// a reverse proxy in front of it — a restart in progress, a gateway timing out — answered
    /// without the `prompt_id` and was read as "the server forgot it", so a render that was still
    /// running was aborted and `/interrupt` + `/queue delete` cancelled it. A non-2xx answer is
    /// transient by definition here and says nothing about the job.
    async fn is_lost(&self, prompt_id: &str) -> bool {
        let Ok(resp) = self.request(reqwest::Method::GET, "/queue").send().await else {
            return false;
        };
        if !resp.status().is_success() {
            return false;
        }
        let Ok(text) = Self::body_text(resp).await else {
            return false;
        };
        !text.contains(prompt_id)
    }

    /// Best-effort: stop the job and drop it from the queue. Failures are not worth a sentence —
    /// the deadline is already the answer.
    pub async fn cancel(&self, prompt_id: &str) {
        let _ = self
            .request(reqwest::Method::POST, "/interrupt")
            .json(&serde_json::json!({"prompt_id": prompt_id}))
            .send()
            .await;
        let _ = self
            .request(reqwest::Method::POST, "/queue")
            .json(&serde_json::json!({"delete": [prompt_id]}))
            .send()
            .await;
    }

    /// [`Self::cancel`] in a shape `Drop` can call (`#3202`).
    ///
    /// A dropped future cannot `await`, and this one is dropped routinely: the per-call cancel of
    /// `#3087` drops the whole generation future while `wait_for` is polling `/history`. So the
    /// request is built here and handed to a detached task — best-effort, like the awaited one, and
    /// never more than the two requests that stop a job nobody is waiting for.
    fn cancel_detached(&self, prompt_id: &str) {
        let interrupt = self
            .request(reqwest::Method::POST, "/interrupt")
            .json(&serde_json::json!({"prompt_id": prompt_id}))
            .build();
        let delete = self
            .request(reqwest::Method::POST, "/queue")
            .json(&serde_json::json!({"delete": [prompt_id]}))
            .build();
        let (Ok(interrupt), Ok(delete)) = (interrupt, delete) else {
            return;
        };
        let client = self.client.clone();
        // `tokio::spawn` needs a runtime. A `Drop` that runs while the runtime is already shutting
        // down has nothing to hand the request to and nothing to keep alive; there is no job to
        // stop that matters more than the shutdown itself.
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        tokio::spawn(async move {
            let _ = client.execute(interrupt).await;
            let _ = client.execute(delete).await;
        });
    }

    /// Take the saved file out of a finished entry: the host output directory when the operator
    /// named one (a stat and a copy), else `GET /view`.
    async fn collect(
        &self,
        entry: &Value,
        started: SystemTime,
        save_node: Option<&str>,
    ) -> Result<(String, Vec<u8>), String> {
        let outputs = entry
            .get("outputs")
            .and_then(Value::as_object)
            .ok_or_else(|| "the finished render carries no `outputs`".to_string())?;
        // The template's own save node wins; the shape scan is the fallback for a template that
        // named none. Without the preference, the first `Save*` node in id order won — and a
        // `PreviewImage` or a `SaveLatent` with a lower id would have been collected instead.
        let preferred = save_node.and_then(|id| outputs.get(id));
        let nodes: Vec<&Value> = match preferred {
            Some(node) => vec![node],
            None => outputs.values().collect(),
        };
        let mut found: Option<(String, String, String)> = None;
        for node in nodes {
            // `#1851`: `SaveVideo` and `VHS_VideoCombine` name their artifacts under their own
            // keys (`images`/`gifs`/`video`), so the search is by shape — an array of objects
            // carrying a non-empty `filename` — rather than by the picture lane's key.
            let saved = node
                .as_object()
                .into_iter()
                .flatten()
                .find_map(|(_, value)| {
                    value.as_array().filter(|items| {
                        items.iter().any(|item| {
                            item.get("filename")
                                .and_then(Value::as_str)
                                .is_some_and(|name| !name.is_empty())
                        })
                    })
                });
            let Some(images) = saved else {
                continue;
            };
            for image in images {
                let filename = image
                    .get("filename")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if filename.is_empty() {
                    continue;
                }
                found = Some((
                    filename.to_string(),
                    image
                        .get("subfolder")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    image
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or("output")
                        .to_string(),
                ));
                break;
            }
            if found.is_some() {
                break;
            }
        }
        let (filename, subfolder, kind) =
            found.ok_or_else(|| "the finished render names no output file".to_string())?;

        if let Some(dir) = &self.output_dir {
            if let Some(bytes) =
                read_host_output(dir, &subfolder, &filename, started, self.max_bytes)
            {
                return Ok((filename, bytes));
            }
        }
        let bytes = self.view(&filename, &subfolder, &kind).await?;
        Ok((filename, bytes))
    }

    /// `GET /view`, bounded by `max_bytes` while streaming so a runaway job cannot fill the disk.
    pub async fn view(
        &self,
        filename: &str,
        subfolder: &str,
        kind: &str,
    ) -> Result<Vec<u8>, String> {
        let mut req = self.request(reqwest::Method::GET, "/view").query(&[
            ("filename", filename),
            ("subfolder", subfolder),
            ("type", kind),
        ]);
        req = req.timeout(self.route.timeout);
        let mut resp = req.send().await.map_err(|e| {
            format!(
                "fetching `{filename}` from ComfyUI failed: {}",
                redacted_error(&e)
            )
        })?;
        let status = resp.status();
        if !status.is_success() {
            let body = Self::body_text(resp).await.unwrap_or_default();
            return Err(format!(
                "`/view` answered HTTP {status} for `{filename}`: {}",
                crate::tools::truncate(body.trim().to_string(), 400)
            ));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(|e| {
            format!(
                "`{filename}` was cut off mid-download: {}",
                redacted_error(&e)
            )
        })? {
            bytes.extend_from_slice(&chunk);
            if bytes.len() > self.max_bytes {
                return Err(format!(
                    "`{filename}` is over the {}-byte `[generation] max_bytes` ceiling; the \
                     download was stopped",
                    self.max_bytes
                ));
            }
        }
        if bytes.is_empty() {
            return Err(format!("`{filename}` came back empty"));
        }
        Ok(bytes)
    }
}

/// The route as a failure sentence may print it (`#1913`).
///
/// A `[generation] comfyui` route's `base_url` can carry a userinfo (`http://user:pw@comfy:8188`)
/// or a secret-named query parameter, and these sentences are read in a terminal, a dashboard pane
/// or a bug report pasted from either. The redactor takes a string, so a sentence is redacted the
/// same way a config printout is: the shape stays, the credential does not. The audio lane learned
/// this first (`#1702`); ComfyUI's errors formatted the field straight into the sentence.
fn shown_url(url: &str) -> String {
    crate::config::redact_url(url).unwrap_or_else(|| url.to_string())
}

/// `reqwest`'s own message, with any credential in it taken out (`#1913`).
///
/// The endpoint is redacted by the caller, but a transport error carries the URL it failed on in
/// its own sentence — `error sending request for url (…)` — so redacting only the placeholder left
/// the secret one clause later, in the same line.
fn redacted_error(e: &reqwest::Error) -> String {
    let said = e.to_string();
    crate::config::redact_url(&said).unwrap_or(said)
}

fn insert_str(values: &mut BTreeMap<String, Value>, key: &str, value: &str) {
    values.insert(key.to_string(), Value::String(value.to_string()));
}

fn insert_num(values: &mut BTreeMap<String, Value>, key: &str, value: impl Into<u64>) {
    values.insert(key.to_string(), Value::from(value.into()));
}

/// The save node id rides beside the graph so `collect` does not have to guess; the marker is
/// stripped before the graph is sent.
fn attach_save_marker(mut graph: Value, save_node: &str) -> Value {
    if let Some(map) = graph.as_object_mut() {
        map.insert("@save".into(), Value::String(save_node.to_string()));
    }
    graph
}

fn strip_marker(graph: &Value) -> Value {
    match graph.as_object() {
        Some(map) => {
            let mut clean = Map::new();
            for (k, v) in map {
                if k != "@save" {
                    clean.insert(k.clone(), v.clone());
                }
            }
            Value::Object(clean)
        }
        None => graph.clone(),
    }
}

/// Refuse a graph the server cannot run: an unknown class, a missing required input, or a value
/// outside a COMBO list. All three name the node and the input, because the alternative is
/// ComfyUI's own refusal arriving after a model was evicted to make room.
pub fn validate_graph(graph: &Value, object_info: &Value) -> Result<(), String> {
    let nodes = graph
        .as_object()
        .ok_or_else(|| "the template graph is not an object".to_string())?;
    for (id, node) in nodes {
        if id.starts_with('@') {
            continue;
        }
        let Some(class) = node.get("class_type").and_then(Value::as_str) else {
            return Err(format!("node `{id}` has no `class_type`"));
        };
        let Some(class_info) = object_info.get(class) else {
            return Err(format!(
                "node `{id}` uses class `{class}`, which this ComfyUI server does not have"
            ));
        };
        let inputs = node.get("inputs").and_then(Value::as_object);
        let declared = class_info.get("input");
        // `#2222`: only `required` was walked, so an invalid value on an `optional` COMBO reached
        // `/prompt`; an empty COMBO list was skipped (`!choices.is_empty()`) and a value that is
        // not a JSON string was never compared. Each cost a GPU eviction in `before_render` for a
        // graph the server then refused.
        for (section, mandatory) in [("required", true), ("optional", false)] {
            let Some(specs) = declared
                .and_then(|info| info.get(section))
                .and_then(Value::as_object)
            else {
                continue;
            };
            for (name, spec) in specs {
                let Some(value) = inputs.and_then(|i| i.get(name)) else {
                    // `#1850`: a `COMFY_AUTOGROW_V3` input with `min: 0` is a list that may be
                    // empty — `TextEncodeQwenImage21.images` is one, and a text-to-image graph
                    // legitimately omits it. "Required" for the server means "declared", not
                    // "must carry a value", when the minimum is zero.
                    if !mandatory || optional_autogrow(spec) {
                        continue;
                    }
                    return Err(format!(
                        "node `{id}` (`{class}`) is missing required input `{name}`"
                    ));
                };
                // A COMBO is `[["a", "b"], {...}]`: the first element is the list of answers.
                let Some(choices) = spec.get(0).and_then(Value::as_array) else {
                    continue;
                };
                if !choices.iter().all(Value::is_string) {
                    continue;
                }
                if choices.is_empty() {
                    return Err(format!(
                        "node `{id}` (`{class}`) input `{name}` has no choices on this server \
                         (its COMBO list is empty)"
                    ));
                }
                // A value that links another node's output is `[id, index]`; the server resolves
                // that, so only a scalar is compared against the list.
                let shown = match value {
                    Value::String(text) => text.clone(),
                    Value::Number(number) => number.to_string(),
                    Value::Bool(flag) => flag.to_string(),
                    _ => continue,
                };
                if !choices.iter().any(|c| c.as_str() == Some(shown.as_str())) {
                    return Err(format!(
                        "node `{id}` (`{class}`) input `{name}` is `{shown}`, which this server \
                         does not offer (one of: {})",
                        choices
                            .iter()
                            .filter_map(Value::as_str)
                            .take(12)
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Whether a required input may legitimately be absent: an autogrow container whose own minimum is
/// zero. The `min` lives inside the spec's `template`, which is where ComfyUI puts it.
fn optional_autogrow(spec: &Value) -> bool {
    let autogrow = spec
        .get(0)
        .and_then(Value::as_str)
        .is_some_and(|kind| kind.starts_with("COMFY_AUTOGROW"));
    if !autogrow {
        return false;
    }
    let min = spec
        .get(1)
        .and_then(|options| options.get("template"))
        .and_then(|template| template.get("min"))
        .and_then(Value::as_u64);
    min == Some(0)
}

/// Read the output file from the host side of the container's bind mount, with the stale-file
/// guard the Hermes plugin needed: a file older than the job is somebody else's picture.
fn read_host_output(
    dir: &Path,
    subfolder: &str,
    filename: &str,
    started: SystemTime,
    max_bytes: usize,
) -> Option<Vec<u8>> {
    // Hostile input: a name or a folder from ComfyUI is not trusted to stay inside `dir`.
    let leaf = Path::new(filename);
    if leaf.components().count() != 1 {
        return None;
    }
    let mut path = dir.to_path_buf();
    for part in subfolder.split(['/', '\\']).filter(|p| !p.is_empty()) {
        if part == "." || part == ".." || part.contains(':') {
            return None;
        }
        path.push(part);
        // `#2285`: a *directory* symlink inside `dir` is not a subfolder. The leaf check below sees
        // the regular file on the far side of it, so `subfolder` could walk out of the output
        // directory and hand back somebody else's file under a name that read as an artifact.
        let meta = std::fs::symlink_metadata(&path).ok()?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return None;
        }
    }
    path.push(leaf);
    if !path.starts_with(dir) {
        return None;
    }
    // A symlink inside the output directory is not an artifact: `metadata` follows it, so a link to
    // a large host file outside `dir` passed the lexical `starts_with` check and was read.
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    if meta.len() == 0 || meta.len() as usize > max_bytes {
        return None;
    }
    let modified = meta.modified().ok()?;
    if let Ok(age) = started.duration_since(modified) {
        if age > STALE_SLACK {
            return None;
        }
    }
    std::fs::read(&path).ok()
}

/// Resolve a hook's program the way the kernel would: a path is checked directly, a bare name is
/// looked up on `PATH`, and the answer is `Some(path)` only when it is a file the user may execute.
pub fn resolve_program(program: &str) -> Option<PathBuf> {
    let executable = |path: &Path| -> bool {
        std::fs::metadata(path)
            .map(|meta| meta.is_file() && is_executable(&meta))
            .unwrap_or(false)
    };
    if program.contains('/') {
        let path = PathBuf::from(program);
        return executable(&path).then_some(path);
    }
    let paths = std::env::var_os("PATH")?;
    std::env::split_paths(&paths)
        .map(|dir| dir.join(program))
        .find(|candidate| executable(candidate))
}

#[cfg(unix)]
fn is_executable(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_meta: &std::fs::Metadata) -> bool {
    true
}

/// A seed for a render with none asked for: the Hermes rule — milliseconds modulo 2^31, so a
/// repeated seed is reproducible on purpose and never by accident.
pub fn seed_now() -> u64 {
    let millis = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    millis % (1 << 31)
}

/// Turn "a picture of a red barn at dusk!" into `a-picture-of-a-red-barn-at-dusk`, bounded, for a
/// filename two renders in one session cannot collide on.
pub fn prompt_slug(prompt: &str) -> String {
    let mut slug = String::new();
    let mut last_dash = false;
    for ch in prompt.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !slug.is_empty() {
            slug.push('-');
            last_dash = true;
        }
        if slug.len() >= 40 {
            break;
        }
    }
    let trimmed = slug.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "render".to_string()
    } else {
        trimmed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TWO_NODE: &str = r#"{
        "_meta": {
            "lane": "image",
            "model": "trivial",
            "slots": {"prompt": "string", "width": "integer", "label": "string"},
            "buckets": {"landscape": "64x32->128x64"}
        },
        "1": {"class_type": "PrimitiveString", "inputs": {"value": "{{prompt}}"}},
        "2": {"class_type": "SaveImage", "inputs": {"images": ["1", 0], "prefix": "{{label}}"}},
        "3": {"class_type": "EmptyLatentImage", "inputs": {"width": "{{width}}", "height": 32}}
    }"#;

    fn values() -> BTreeMap<String, Value> {
        let mut v = BTreeMap::new();
        v.insert("prompt".into(), Value::String("a barn".into()));
        v.insert("width".into(), Value::from(64));
        v.insert("label".into(), Value::String("test".into()));
        v
    }

    #[test]
    fn a_whole_placeholder_takes_its_own_type_and_an_embedded_one_takes_text() {
        let template = Template::parse("image", "trivial", TWO_NODE, "inline").unwrap();
        let graph = template.fill(&values(), true).unwrap();
        // Integer, not the string "64": `EmptyLatentImage` would reject a string.
        assert_eq!(graph["3"]["inputs"]["width"], serde_json::json!(64));
        assert_eq!(graph["1"]["inputs"]["value"], serde_json::json!("a barn"));
        assert_eq!(template.save_node, "2");
    }

    #[test]
    fn an_unsubstituted_slot_fails_before_any_http_and_names_the_key() {
        let template = Template::parse("image", "trivial", TWO_NODE, "inline").unwrap();
        let mut values = values();
        values.remove("prompt");
        let err = template.fill(&values, true).unwrap_err();
        assert!(err.contains("prompt"), "{err}");
        assert!(err.contains("inline"), "the file is named: {err}");
    }

    #[test]
    fn a_template_without_a_meta_block_or_a_save_node_is_refused() {
        let err = Template::parse(
            "image",
            "x",
            r#"{"1": {"class_type": "LoadImage"}}"#,
            "inline",
        )
        .unwrap_err();
        assert!(err.contains("_meta"), "{err}");
        let no_save =
            r#"{"_meta": {"slots": {"prompt": "string"}}, "1": {"class_type": "LoadImage"}}"#;
        let err = Template::parse("image", "x", no_save, "inline").unwrap_err();
        assert!(err.contains("save node"), "{err}");
    }

    #[test]
    fn a_bucket_parses_both_the_arrow_and_the_single_size_form() {
        let b = parse_bucket("1376x768->3840x2160").unwrap();
        assert_eq!(b.native, (1376, 768));
        assert_eq!(b.final_dims, (3840, 2160));
        let single = parse_bucket("1024x1024").unwrap();
        assert_eq!(single.native, single.final_dims);
        assert!(parse_bucket("0x10").is_err());
        assert!(parse_bucket("wide").is_err());
    }

    #[test]
    fn an_unknown_aspect_names_the_buckets_that_exist() {
        let template = Template::parse("image", "trivial", TWO_NODE, "inline").unwrap();
        let configured = BTreeMap::new();
        let bucket = template.bucket("landscape", &configured).unwrap();
        assert_eq!(bucket.native, (64, 32));
        let err = template.bucket("panorama", &configured).unwrap_err();
        assert!(err.contains("landscape"), "{err}");
    }

    #[test]
    fn the_upscale_tail_is_dropped_and_the_save_node_rewired_when_it_is_off() {
        let template = Template::parse(
            "image",
            "tail",
            r#"{
                "_meta": {
                    "slots": {"prompt": "string"},
                    "upscale_tail": {"nodes": ["9", "10"], "save_node": "11", "bypass_to": ["1", 0]}
                },
                "1": {"class_type": "VAEDecode", "inputs": {}},
                "9": {"class_type": "UpscaleModelLoader", "inputs": {}},
                "10": {"class_type": "ImageUpscaleWithModel", "inputs": {}},
                "11": {"class_type": "SaveImage", "inputs": {"images": ["10", 0]}}
            }"#,
            "inline",
        )
        .unwrap();
        let mut v = BTreeMap::new();
        v.insert("prompt".into(), Value::String("x".into()));
        let on = template.fill(&v, true).unwrap();
        assert!(on.get("9").is_some());
        let off = template.fill(&v, false).unwrap();
        assert!(off.get("9").is_none() && off.get("10").is_none());
        assert_eq!(off["11"]["inputs"]["images"], serde_json::json!(["1", 0]));
    }

    #[test]
    fn the_shipped_template_parses_and_fills_for_its_three_buckets() {
        let template = Template::parse(
            "image",
            crate::config::DEFAULT_IMAGE_MODEL,
            BUILTIN_IMAGE_TEMPLATES[0].1,
            "<built in>",
        )
        .expect("the shipped qwen-image-2.1 template is sound");
        assert_eq!(template.save_node, "99");
        assert!(template.tail.is_some());
        let configured = crate::config::ImageGenerationConfig::default().aspect_buckets;
        for aspect in ["landscape", "portrait", "square"] {
            let bucket = template.bucket(aspect, &configured).unwrap();
            assert!(bucket.native.0 > 0 && bucket.final_dims.0 >= bucket.native.0);
        }
        let mut v = BTreeMap::new();
        v.insert("prompt".into(), Value::String("a red barn".into()));
        v.insert("seed".into(), Value::from(7u64));
        v.insert("width".into(), Value::from(1376u64));
        v.insert("height".into(), Value::from(768u64));
        v.insert("final_width".into(), Value::from(3840u64));
        v.insert("final_height".into(), Value::from(2160u64));
        v.insert("steps".into(), Value::from(25u64));
        v.insert("cfg".into(), Value::from(1.0));
        for name in [
            "sampler",
            "scheduler",
            "unet",
            "clip",
            "vae",
            "upscale_model",
        ] {
            v.insert(name.into(), Value::String("x".into()));
        }
        let declared: BTreeMap<String, Value> = v
            .into_iter()
            .filter(|(name, _)| template.slots.contains_key(name))
            .collect();
        let graph = template.fill(&declared, true).expect("fills");
        assert_eq!(
            graph["4"]["inputs"]["prompt"],
            serde_json::json!("a red barn")
        );
        assert_eq!(graph["6"]["inputs"]["steps"], serde_json::json!(25));
        assert_eq!(graph["99"]["class_type"], serde_json::json!("SaveImage"));
    }

    #[test]
    fn a_graph_the_server_does_not_have_is_refused_with_the_node_and_input() {
        let graph = serde_json::json!({
            "1": {"class_type": "KSampler", "inputs": {"sampler_name": "nonesuch"}},
        });
        let info = serde_json::json!({
            "KSampler": {"input": {"required": {
                "sampler_name": [["euler", "dpmpp_2m"], {}],
            }}},
        });
        let err = validate_graph(&graph, &info).unwrap_err();
        assert!(
            err.contains("sampler_name") && err.contains("nonesuch"),
            "{err}"
        );
        assert!(err.contains("node `1`"), "{err}");

        let missing = serde_json::json!({"1": {"class_type": "KSampler", "inputs": {}}});
        let err = validate_graph(&missing, &info).unwrap_err();
        assert!(
            err.contains("missing required input `sampler_name`"),
            "{err}"
        );

        let unknown = serde_json::json!({"1": {"class_type": "NoSuchNode", "inputs": {}}});
        let err = validate_graph(&unknown, &info).unwrap_err();
        assert!(err.contains("NoSuchNode"), "{err}");
    }

    /// The live ComfyUI's `TextEncodeQwenImage21.images` is an autogrow input with `min: 0`, and a
    /// text-to-image graph omits it. Treating every `required` entry as mandatory refused the
    /// shipped template on the real server (`#1850`).
    #[test]
    fn an_autogrow_input_with_a_zero_minimum_may_be_absent() {
        let graph = serde_json::json!({
            "4": {"class_type": "TextEncodeQwenImage21", "inputs": {"prompt": "x"}},
        });
        let info = serde_json::json!({
            "TextEncodeQwenImage21": {"input": {"required": {
                "prompt": ["STRING", {}],
                "images": ["COMFY_AUTOGROW_V3", {"template": {"input": {"required": {}}, "min": 0}}],
            }}},
        });
        validate_graph(&graph, &info).expect("an empty autogrow list is legal");

        // One that demands at least one entry is still refused.
        let strict = serde_json::json!({
            "TextEncodeQwenImage21": {"input": {"required": {
                "prompt": ["STRING", {}],
                "images": ["COMFY_AUTOGROW_V3", {"template": {"input": {"required": {}}, "min": 1}}],
            }}},
        });
        let err = validate_graph(&graph, &strict).unwrap_err();
        assert!(err.contains("images"), "{err}");
    }

    /// `#2222`: only `required` inputs were walked, an empty COMBO list was skipped and a value
    /// that is not a JSON string was never compared — so a graph `POST /prompt` would refuse got
    /// past `before_render`, which evicts the resident GPU model to make room for it.
    #[test]
    fn an_empty_or_optional_combo_is_still_validated() {
        let info = serde_json::json!({
            "KSampler": {"input": {
                "required": {"sampler_name": [["euler"], {}]},
                "optional": {"scheduler": [["normal", "karras"], {}]},
            }},
            "CheckpointLoaderSimple": {"input": {"required": {
                "ckpt_name": [[], {}],
            }}},
        });
        // An `optional` value the server does not offer is refused, not waved through.
        let graph = serde_json::json!({
            "1": {"class_type": "KSampler", "inputs": {"sampler_name": "euler", "scheduler": "nonesuch"}},
        });
        let err = validate_graph(&graph, &info).unwrap_err();
        assert!(
            err.contains("scheduler") && err.contains("nonesuch"),
            "{err}"
        );
        // A COMBO the server lists as empty is refused whatever value the template carries.
        let empty = serde_json::json!({
            "2": {"class_type": "CheckpointLoaderSimple", "inputs": {"ckpt_name": "x.safetensors"}},
        });
        let err = validate_graph(&empty, &info).unwrap_err();
        assert!(err.contains("ckpt_name") && err.contains("empty"), "{err}");
        // A non-string scalar is compared as its text instead of skipping the check.
        let numeric = serde_json::json!({
            "1": {"class_type": "KSampler", "inputs": {"sampler_name": 7}},
        });
        let err = validate_graph(&numeric, &info).unwrap_err();
        assert!(err.contains("`7`"), "{err}");
        // A linked output (`[id, index]`) is the server's business, and a valid graph passes.
        let linked = serde_json::json!({
            "1": {"class_type": "KSampler", "inputs": {"sampler_name": ["3", 0]}},
        });
        validate_graph(&linked, &info).expect("a linked input is not a COMBO value");
    }

    #[test]
    fn a_hostile_subfolder_or_filename_never_leaves_the_output_directory() {
        let dir = std::env::temp_dir().join("eclipse-comfy-hostile");
        let _ = std::fs::create_dir_all(&dir);
        let now = SystemTime::now();
        assert!(read_host_output(&dir, "../../etc", "passwd", now, 1024).is_none());
        assert!(read_host_output(&dir, "", "../escape.png", now, 1024).is_none());
        // A real file inside the directory is read; an oversized one is refused by the ceiling.
        let ok = dir.join("shot.png");
        std::fs::write(&ok, b"png").unwrap();
        assert_eq!(
            read_host_output(&dir, "", "shot.png", now, 1024).as_deref(),
            Some(&b"png"[..])
        );
        assert!(read_host_output(&dir, "", "shot.png", now, 2).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `#2090`: a JSON or error body is read under a byte ceiling. Before this, `resp.text()` in
    /// `probe`, `object_info`, `upload_image`, `submit`, `wait_for`, `is_lost` and the `/view` error
    /// path allocated whatever a misconfigured endpoint — or a proxy in front of one — answered
    /// with, before a 400-character snippet was taken from it.
    #[tokio::test]
    async fn a_body_over_the_json_ceiling_is_refused_instead_of_buffered() {
        let over = "x".repeat(JSON_READ_CAP + 1024);
        let base = serve(vec![("/big".into(), 200, over)], 1).await;
        let resp = reqwest::get(format!("{base}/big")).await.unwrap();
        assert!(
            Renderer::body_text(resp).await.is_err(),
            "a body past the ceiling is refused rather than buffered whole"
        );

        let small = serve(vec![("/small".into(), 200, "{\"system\":{}}".into())], 1).await;
        let resp = reqwest::get(format!("{small}/small")).await.unwrap();
        assert_eq!(
            Renderer::body_text(resp).await.unwrap(),
            "{\"system\":{}}",
            "an ordinary body still arrives whole"
        );
    }

    /// One HTTP request/response over a real socket, routed by path: `(path, status, body)`.
    async fn serve(routes: Vec<(String, u16, String)>, requests: usize) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            for _ in 0..requests {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let head_end = loop {
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        break None;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(at) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        break Some(at);
                    }
                };
                let Some(head_end) = head_end else { return };
                let head = String::from_utf8_lossy(&raw[..head_end]).to_string();
                let path = head
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/")
                    .to_string();
                let (status, body) = routes
                    .iter()
                    .find(|(want, _, _)| path.starts_with(want.as_str()))
                    .map(|(_, status, body)| (*status, body.clone()))
                    .unwrap_or((404, String::new()));
                let _ = socket
                    .write_all(
                        format!(
                            "HTTP/1.1 {status} OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await;
            }
        });
        base
    }

    /// A trivial graph the mock server "has": two classes, no required inputs.
    const MOCK_TEMPLATE: &str = r#"{
        "_meta": {"slots": {"prompt": "string"}, "buckets": {"landscape": "64x32->128x64"}},
        "1": {"class_type": "PrimitiveString", "inputs": {"value": "{{prompt}}"}},
        "2": {"class_type": "SaveImage", "inputs": {"images": ["1", 0]}}
    }"#;

    fn mock_renderer(base: &str, dir: PathBuf) -> Renderer {
        Renderer::new(
            GenerationRoute {
                route_name: "comfy".into(),
                base_url: base.to_string(),
                api_key: None,
                timeout: Duration::from_secs(20),
            },
            crate::config::ImageGenerationConfig::default(),
            crate::config::VideoGenerationConfig::default(),
            crate::config::MusicGenerationConfig::default(),
            dir,
            None,
            4096,
        )
        .unwrap()
    }

    // ---- `#2221`: a `base_url` with a query keeps the endpoint on the path ---

    /// `#2221`: `?access_token=…` is a documented `base_url` shape, and the endpoint path used to
    /// be pasted onto the string — `/object_info` landed inside the query value and every request
    /// missed. The path joins onto `Url::path` now, leaving the query and fragment alone.
    #[test]
    fn a_base_url_with_a_query_keeps_the_endpoint_on_the_path() {
        let dir = std::env::temp_dir().join("eclipse-comfy-url");
        let renderer = mock_renderer("https://comfy.example/api?access_token=abc", dir.clone());
        assert_eq!(
            renderer.url("/object_info"),
            "https://comfy.example/api/object_info?access_token=abc"
        );
        // A bare host still reads exactly as it did.
        let plain = mock_renderer("http://127.0.0.1:8188/", dir);
        assert_eq!(plain.url("/prompt"), "http://127.0.0.1:8188/prompt");
    }

    // ---- `#1913` / `#1924`: redacted failure sentences, and a queue answer that is an outage ---

    /// `#1913`: a ComfyUI route's `base_url` can carry a userinfo or a secret-named query
    /// parameter, and every failure sentence formats it. A probe against a broken server printed
    /// the credential into the tool result, the CLI and the dashboard; the audio lane had been
    /// teaching this lesson since `#1702`.
    #[tokio::test]
    async fn a_failure_sentence_never_prints_the_routes_credentials() {
        let dir = std::env::temp_dir().join("eclipse-comfy-redact");
        let _ = std::fs::create_dir_all(&dir);
        let base = serve(vec![("/system_stats".into(), 500, "boom".into())], 1).await;
        let host = base.trim_start_matches("http://").to_string();
        let err = mock_renderer(&format!("http://user:hunter2@{host}"), dir.clone())
            .probe()
            .await
            .unwrap_err();
        assert!(!err.contains("hunter2"), "{err}");
        assert!(err.contains("<redacted>"), "{err}");
        // ...and a secret in the query goes the same way, keeping the parameter's name.
        let query = shown_url("http://127.0.0.1:8188/?access_token=hunter3hunter3");
        assert!(!query.contains("hunter3"), "{query}");
        assert!(query.contains("access_token"), "{query}");
        // A plain route reads as written: the shape is what makes the sentence useful.
        assert_eq!(shown_url("http://127.0.0.1:8188"), "http://127.0.0.1:8188");
    }

    /// `#1924`: only a *successful* `/queue` answer can say a job is gone. A 5xx from ComfyUI or a
    /// proxy in front of it answered without the `prompt_id` and was read as "the server forgot
    /// it", so `wait_for` aborted a render that was still running and `run_job` cancelled it.
    #[tokio::test]
    async fn a_queue_answer_that_is_not_a_success_does_not_lose_the_render() {
        let dir = std::env::temp_dir().join("eclipse-comfy-queue");
        let _ = std::fs::create_dir_all(&dir);
        let down = serve(
            vec![("/queue".into(), 503, "proxy is restarting".into())],
            1,
        )
        .await;
        assert!(
            !mock_renderer(&down, dir.clone()).is_lost("p1").await,
            "a 503 says nothing about the job"
        );
        // A 200 that omits the id is an answer, and it is the one that means gone.
        let answered = serve(
            vec![("/queue".into(), 200, r#"{"queue_running":[]}"#.into())],
            1,
        )
        .await;
        assert!(mock_renderer(&answered, dir.clone()).is_lost("p1").await);
        // A queued job is not lost, whatever else the body says.
        let queued = serve(
            vec![(
                "/queue".into(),
                200,
                r#"{"queue_running":[["p1",{}]],"queue_pending":[]}"#.into(),
            )],
            1,
        )
        .await;
        assert!(!mock_renderer(&queued, dir).is_lost("p1").await);
    }

    // ---- `#1868` / `#1869`: the reference modes ------------------------------------------------

    /// `#1868`: the edit template declares the reference and nothing it cannot size, and filling
    /// it wires the source into the encoder and the sampler's latent to the encoder's own grid.
    #[test]
    fn the_shipped_edit_template_declares_one_reference_and_no_canvas_of_its_own() {
        let template = Template::parse(
            "image",
            "qwen-image-2.1-edit",
            BUILTIN_IMAGE_TEMPLATES[1].1,
            "<built in>",
        )
        .expect("the shipped edit template is sound");
        assert!(
            template.slots.contains_key("image_1"),
            "{:?}",
            template.slots
        );
        assert!(template.buckets.is_empty(), "an edit has no buckets");
        assert!(template.tail.is_none(), "an edit has no upscale tail");
        assert_eq!(template.save_node, "99");

        let mut v = BTreeMap::new();
        v.insert("prompt".into(), Value::String("make the mug glass".into()));
        v.insert("seed".into(), Value::from(3u64));
        v.insert("steps".into(), Value::from(25u64));
        v.insert("cfg".into(), Value::from(4.0));
        v.insert("sampler".into(), Value::String("euler".into()));
        v.insert("scheduler".into(), Value::String("simple".into()));
        v.insert(
            "unet".into(),
            Value::String("qwen_image_2.1_int8_convrot.safetensors".into()),
        );
        v.insert(
            "clip".into(),
            Value::String("qwen_2.5_vl_7b.safetensors".into()),
        );
        v.insert(
            "vae".into(),
            Value::String("qwen_image_vae.safetensors".into()),
        );
        v.insert(
            "image_1".into(),
            Value::String("eclipse-image-a1b2c3.png".into()),
        );
        let graph = template
            .fill(&v, true)
            .expect("the declared slots are enough");
        assert_eq!(graph["10"]["inputs"]["image"], "eclipse-image-a1b2c3.png");
        assert_eq!(
            graph["4"]["inputs"]["images.image_1"],
            serde_json::json!(["10", 0])
        );
        assert_eq!(
            graph["6"]["inputs"]["latent_image"],
            serde_json::json!(["4", 2]),
            "the sampler starts from the encoder's latent, which is the source's grid"
        );
        assert_eq!(
            graph["6"]["inputs"]["denoise"], 1.0,
            "denoise 1.0 keeps the reference"
        );
        assert!(!graph.to_string().contains("{{"), "{graph}");
    }

    /// `#1869`: the ref2v template names the ref2va checkpoint, stages the reference through a
    /// LoadImage, and keeps the reference on the conditioning node rather than a frame slot.
    #[test]
    fn the_shipped_ref2v_template_conditions_on_a_reference_not_a_frame() {
        let (_, text) = BUILTIN_VIDEO_TEMPLATES
            .iter()
            .find(|(name, _)| *name == "minimax-h3-ref2v")
            .expect("the ref2v template ships");
        let template = Template::parse("video", "minimax-h3-ref2v", text, "<built in>")
            .expect("the shipped ref2v template is sound");
        for slot in ["reference", "unet_ref2v", "prompt", "frames"] {
            assert!(
                template.slots.contains_key(slot),
                "{slot} missing: {:?}",
                template.slots
            );
        }
        assert!(
            !template.slots.contains_key("first_frame")
                && !template.slots.contains_key("last_frame"),
            "a reference is not a frame: {:?}",
            template.slots
        );
        let mut v = BTreeMap::new();
        v.insert("prompt".into(), Value::String("<Picture 1> walks.".into()));
        v.insert("seed".into(), Value::from(5u64));
        v.insert("refine_seed".into(), Value::from(6u64));
        v.insert("width".into(), Value::from(544u64));
        v.insert("height".into(), Value::from(960u64));
        v.insert("final_width".into(), Value::from(1088u64));
        v.insert("final_height".into(), Value::from(1920u64));
        v.insert("frames".into(), Value::from(124u64));
        v.insert("fps".into(), Value::from(24u64));
        v.insert("clip".into(), Value::String("c.safetensors".into()));
        v.insert("vae_video".into(), Value::String("v.safetensors".into()));
        v.insert("vae_audio".into(), Value::String("a.safetensors".into()));
        v.insert(
            "reference".into(),
            Value::String("eclipse-ref_image-00ff11.png".into()),
        );
        v.insert(
            "unet_ref2v".into(),
            Value::String("Minimax-h3_Singularity_ref2va_Pruned_v1.3_int8.safetensors".into()),
        );
        let graph = template
            .fill(&v, false)
            .expect("the declared slots are enough");
        assert_eq!(
            graph["1"]["inputs"]["unet_name"],
            "Minimax-h3_Singularity_ref2va_Pruned_v1.3_int8.safetensors",
            "the diffusion model is the configured ref2va checkpoint"
        );
        assert_eq!(graph["10"]["class_type"], "MiniMaxH3ReferenceToVideo");
        assert_eq!(
            graph["10"]["inputs"]["ref_images.ref_image_0"],
            serde_json::json!(["6", 0])
        );
        assert_eq!(
            graph["6"]["inputs"]["image"],
            "eclipse-ref_image-00ff11.png"
        );
        assert!(graph.get("8").is_none(), "no last-frame node rides along");
        assert!(!graph.to_string().contains("{{"), "{graph}");
    }

    /// `#1868`: the two modes are two stems, and the video lane's four are four.
    #[test]
    fn the_mode_picks_the_template_stem() {
        let text = ImageRequest::new("a barn", "landscape", 1);
        assert_eq!(text.mode(), "text");
        assert_eq!(text.template_stem("qwen-image-2.1"), "qwen-image-2.1");
        let edit = text.clone().with_reference("a.png", (1000, 1500));
        assert_eq!(edit.mode(), "edit");
        assert_eq!(edit.template_stem("qwen-image-2.1"), "qwen-image-2.1-edit");
        assert_eq!(
            edit.template_stem("qwen-image-2.1-edit"),
            "qwen-image-2.1-edit"
        );

        let plain = VideoRequest::default();
        assert_eq!(plain.mode(), "plain");
        let first = VideoRequest {
            first_frame: Some("a.png".into()),
            ..Default::default()
        };
        assert_eq!(first.template_stem("minimax-h3"), "minimax-h3-i2v");
        let both = VideoRequest {
            first_frame: Some("a.png".into()),
            last_frame: Some("b.png".into()),
            ..Default::default()
        };
        assert_eq!(both.mode(), "firstlast");
        let reference = VideoRequest {
            reference: Some("r.png".into()),
            ..Default::default()
        };
        assert_eq!(reference.mode(), "ref2v");
        assert_eq!(reference.template_stem("minimax-h3"), "minimax-h3-ref2v");
    }

    /// `#1868`: an edit's canvas is the source's aspect at about a megapixel, snapped to 32 — the
    /// same rule the encoder applies to the reference, so the answer names the canvas it wrote.
    #[test]
    fn an_edit_canvas_follows_the_source_and_stays_on_the_32_grid() {
        for (source, expected_aspect) in [
            ((1000u32, 1500u32), 1000.0 / 1500.0),
            ((4000, 3000), 4.0 / 3.0),
        ] {
            let (w, h) = reference_grid(source);
            assert_eq!(w % 32, 0, "{w} is not on the 32 grid");
            assert_eq!(h % 32, 0, "{h} is not on the 32 grid");
            let aspect = f64::from(w) / f64::from(h);
            assert!(
                (aspect - expected_aspect).abs() < 0.02,
                "{w}x{h} does not keep the source's aspect {expected_aspect}"
            );
            let pixels = f64::from(w) * f64::from(h);
            assert!(
                (700_000.0..1_500_000.0).contains(&pixels),
                "{w}x{h} is not about the encoder's megapixel"
            );
        }
        assert_eq!(reference_grid((10, 10)), (1024, 1024));
    }

    /// `#1868`: the header sizes of the three formats a chat produces, and nothing for a file that
    /// is none of them — an edit must not guess a canvas.
    #[test]
    fn image_dims_reads_png_jpeg_and_webp_headers() {
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 13];
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&800u32.to_be_bytes());
        png.extend_from_slice(&600u32.to_be_bytes());
        png.extend_from_slice(&[8, 2, 0, 0, 0]);
        assert_eq!(image_dims(&png), Some((800, 600)));

        // SOI, an APP0 segment to skip, then SOF0.
        let mut jpeg = vec![0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10];
        jpeg.extend_from_slice(&[0u8; 14]);
        jpeg.extend_from_slice(&[0xff, 0xc0, 0x00, 0x11, 0x08]);
        jpeg.extend_from_slice(&1200u16.to_be_bytes());
        jpeg.extend_from_slice(&1600u16.to_be_bytes());
        jpeg.extend_from_slice(&[3, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1]);
        assert_eq!(image_dims(&jpeg), Some((1600, 1200)));

        // VP8X: the canvas size less one, three little-endian bytes each.
        let mut webp = b"RIFF".to_vec();
        webp.extend_from_slice(&32u32.to_le_bytes());
        webp.extend_from_slice(b"WEBPVP8X");
        webp.extend_from_slice(&10u32.to_le_bytes());
        webp.extend_from_slice(&[0; 4]);
        webp.extend_from_slice(&[
            (1919u32 & 0xff) as u8,
            (1919 >> 8) as u8,
            (1919 >> 16) as u8,
        ]);
        webp.extend_from_slice(&[
            (1079u32 & 0xff) as u8,
            (1079 >> 8) as u8,
            (1079 >> 16) as u8,
        ]);
        assert_eq!(image_dims(&webp), Some((1920, 1080)));

        assert_eq!(image_dims(b"SECRET"), None);
        assert_eq!(image_dims(&[]), None);
    }

    /// `#2846`: a JPEG marker may be preceded by any number of `0xFF` fill bytes, and `0x01` /
    /// `0xD0`–`0xD9` are segments with no length field. The walker read `at + 1` as the marker
    /// and `at + 2..4` as a length, so a fill byte shifted everything and a standalone marker's
    /// absence of a length was read as one.
    #[test]
    fn image_dims_reads_a_jpeg_whose_markers_carry_fill_bytes_or_no_length() {
        // `0xFF 0xFF 0xC0` — the frame header behind a fill byte — with no APP0 before it.
        let mut filled = vec![0xff, 0xd8, 0xff, 0xff, 0xc0, 0x00, 0x11, 0x08];
        filled.extend_from_slice(&1200u16.to_be_bytes());
        filled.extend_from_slice(&1600u16.to_be_bytes());
        filled.extend_from_slice(&[3, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1]);
        assert_eq!(image_dims(&filled), Some((1600, 1200)));

        // A restart marker (`0xD0`, no length) and TEM (`0x01`) sit before the frame header.
        let mut standalone = vec![0xff, 0xd8, 0xff, 0xd0, 0xff, 0x01, 0xff, 0xe0, 0x00, 0x10];
        standalone.extend_from_slice(&[0u8; 14]);
        standalone.extend_from_slice(&[0xff, 0xc0, 0x00, 0x11, 0x08]);
        standalone.extend_from_slice(&1200u16.to_be_bytes());
        standalone.extend_from_slice(&1600u16.to_be_bytes());
        standalone.extend_from_slice(&[3, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1]);
        assert_eq!(image_dims(&standalone), Some((1600, 1200)));
    }

    /// `#1868`: an edit with no source canvas is refused by name, and with one it never consults an
    /// aspect bucket — the shipped edit template declares none, so a bucket lookup would say so.
    #[tokio::test]
    async fn an_edit_needs_the_sources_canvas_and_never_a_bucket() {
        let dir = std::env::temp_dir().join(format!(
            "eclipse-edit-{}",
            crate::token::random_hex(4).unwrap_or_else(|_| "0000".into())
        ));
        std::fs::create_dir_all(dir.join("image")).unwrap();
        std::fs::write(
            dir.join("image/qwen-image-2.1-edit.json"),
            BUILTIN_IMAGE_TEMPLATES[1].1,
        )
        .unwrap();
        let renderer = mock_renderer("http://127.0.0.1:1", dir.clone());

        let unknown_canvas = ImageRequest {
            reference: Some("a.png".into()),
            ..ImageRequest::new("x", "landscape", 1)
        };
        let err = renderer
            .render_image(&unknown_canvas, None)
            .await
            .expect_err("no canvas, no graph");
        assert!(err.contains("source"), "{err}");
        assert!(err.contains("canvas"), "{err}");

        let sized = unknown_canvas.with_reference("a.png", (1000, 1500));
        let err = renderer
            .render_image(&sized, None)
            .await
            .expect_err("the port is closed");
        assert!(
            !err.contains("canvas bucket"),
            "an edit consulted an aspect bucket: {err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `RENDER_LOCK` is process-wide on purpose, so two render tests in one binary have to take
    /// turns — cargo runs them on separate threads of the same process.
    static TEST_SERIAL: Mutex<()> = Mutex::const_new(());
    /// A slot's value is text, never a template: a prompt or a lyric holding `{{seed}}` used to be
    /// expanded by the sequential replace (pulling another slot's value into the words) and then
    /// failed the after-the-fact scan as if the template were broken.
    #[test]
    fn a_slot_value_that_contains_a_placeholder_is_written_literally() {
        let dir = std::env::temp_dir().join(format!(
            "eclipse-literal-{}",
            crate::token::random_hex(4).unwrap_or_else(|_| "0000".into())
        ));
        std::fs::create_dir_all(dir.join("image")).unwrap();
        let template = Template::parse(
            "image",
            "probe",
            r#"{
                "_meta": {"slots": {"prompt": "string", "seed": "integer"}},
                "1": {"class_type": "PrimitiveString", "inputs": {"value": "{{prompt}}"}},
                "2": {"class_type": "KSampler", "inputs": {"seed": "{{seed}}"}},
                "3": {"class_type": "SaveImage", "inputs": {"images": ["2", 0]}}
            }"#,
            "<inline>",
        )
        .expect("parses");
        let mut values = BTreeMap::new();
        insert_str(&mut values, "prompt", "a gull saying {{seed}}");
        insert_num(&mut values, "seed", 7u64);
        let graph = template.fill(&values, false).expect("fills");
        assert_eq!(
            graph["1"]["inputs"]["value"],
            serde_json::json!("a gull saying {{seed}}")
        );
        assert_eq!(graph["2"]["inputs"]["seed"], serde_json::json!(7));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The template's own mistake still gets its own sentence, and it names the slot.
    #[test]
    fn a_placeholder_the_template_never_declared_is_named_before_filling() {
        let dir = std::env::temp_dir().join(format!(
            "eclipse-undeclared-{}",
            crate::token::random_hex(4).unwrap_or_else(|_| "0000".into())
        ));
        std::fs::create_dir_all(dir.join("image")).unwrap();
        let template = Template::parse(
            "image",
            "probe",
            r#"{
                "_meta": {"slots": {"prompt": "string"}},
                "1": {"class_type": "PrimitiveString", "inputs": {"value": "{{prompt}}"}},
                "2": {"class_type": "KSampler", "inputs": {"seed": "{{seed}}"}},
                "3": {"class_type": "SaveImage", "inputs": {"images": ["2", 0]}}
            }"#,
            "<inline>",
        )
        .expect("parses");
        let mut values = BTreeMap::new();
        insert_str(&mut values, "prompt", "a gull");
        let err = template.fill(&values, false).unwrap_err();
        assert!(err.contains("{{seed}}"), "{err}");
        assert!(err.contains("_meta.slots"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The artifact is the node the template called its save node, not the lowest `Save*` id: a
    /// preview node sorting first used to be collected instead of the picture.
    #[tokio::test]
    async fn the_artifact_is_the_node_the_template_named_not_the_lowest_save_id() {
        let _serial = TEST_SERIAL.lock().await;
        let dir = std::env::temp_dir().join(format!(
            "eclipse-collect-{}",
            crate::token::random_hex(4).unwrap_or_else(|_| "0000".into())
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("preview.png"), b"PREVIEW").unwrap();
        std::fs::write(dir.join("artifact.png"), b"ARTIFACT").unwrap();
        let renderer = Renderer::new(
            GenerationRoute {
                route_name: "comfy".into(),
                base_url: "http://127.0.0.1:9".into(),
                api_key: None,
                timeout: Duration::from_secs(2),
            },
            crate::config::ImageGenerationConfig::default(),
            crate::config::VideoGenerationConfig::default(),
            crate::config::MusicGenerationConfig::default(),
            dir.clone(),
            Some(dir.clone()),
            1 << 20,
        )
        .expect("the renderer builds");
        let entry = serde_json::json!({
            "outputs": {
                "10": {"images": [{"filename": "preview.png", "subfolder": "", "type": "output"}]},
                "99": {"images": [{"filename": "artifact.png", "subfolder": "", "type": "output"}]}
            }
        });
        let (name, bytes) = renderer
            .collect(&entry, std::time::SystemTime::UNIX_EPOCH, Some("99"))
            .await
            .expect("collected");
        assert_eq!(name, "artifact.png");
        assert_eq!(bytes, b"ARTIFACT");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A symlink in the output directory is not an artifact, even when it points at a file the
    /// reader can open: `metadata` follows it and the lexical prefix check does not see where it goes.
    #[test]
    fn a_symlink_in_the_output_directory_is_not_an_artifact() {
        let dir = std::env::temp_dir().join(format!(
            "eclipse-symlink-{}",
            crate::token::random_hex(4).unwrap_or_else(|_| "0000".into())
        ));
        let outside = std::env::temp_dir().join(format!(
            "eclipse-outside-{}",
            crate::token::random_hex(4).unwrap_or_else(|_| "0000".into())
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&outside, b"SECRET").unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("link.png")).unwrap();
        let read = read_host_output(
            &dir,
            "",
            "link.png",
            std::time::SystemTime::UNIX_EPOCH,
            1 << 20,
        );
        assert!(read.is_none(), "the symlink was followed");
        let _ = std::fs::remove_file(&outside);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `#2285`: the same refusal one level up. A symlinked *directory* inside the output directory
    /// passed the lexical prefix check, and the leaf was a regular file on the far side of it — so
    /// a `subfolder` in a server's answer could read a file outside `output_dir`.
    #[test]
    fn a_symlinked_subfolder_in_the_output_directory_is_not_an_artifact() {
        let tag = crate::token::random_hex(4).unwrap_or_else(|_| "0000".into());
        let dir = std::env::temp_dir().join(format!("eclipse-subdir-{tag}"));
        let outside = std::env::temp_dir().join(format!("eclipse-subdir-outside-{tag}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.png"), b"SECRET").unwrap();
        std::fs::create_dir_all(outside.join("nested")).unwrap();
        std::fs::write(outside.join("nested/secret.png"), b"SECRET").unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("link")).unwrap();
        // A real subfolder is still read; it is only the link that is not a subfolder.
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub/shot.png"), b"PNG").unwrap();

        let started = std::time::SystemTime::UNIX_EPOCH;
        assert!(
            read_host_output(&dir, "link", "secret.png", started, 1 << 20).is_none(),
            "the directory symlink was followed"
        );
        assert!(
            read_host_output(&dir, "link/nested", "secret.png", started, 1 << 20).is_none(),
            "one level deeper is still on the far side of the link"
        );
        assert_eq!(
            read_host_output(&dir, "sub", "shot.png", started, 1 << 20).as_deref(),
            Some(&b"PNG"[..])
        );
        let _ = std::fs::remove_dir_all(&outside);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn script(dir: &Path, name: &str, body: &str) -> Vec<String> {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        vec![path.display().to_string()]
    }

    fn gpu_hooks(
        pre: Vec<String>,
        post: Vec<String>,
        timeout_secs: u64,
    ) -> crate::config::GenerationGpuConfig {
        crate::config::GenerationGpuConfig {
            pre_render: pre,
            post_render: post,
            timeout_secs,
        }
    }

    /// `#1853`: the pair runs inside the client's seam — before the queue and after the job — and
    /// an empty pair is no work at all.
    #[tokio::test]
    async fn a_pre_hook_runs_before_the_queue_and_a_post_hook_after_it() {
        let _serial = TEST_SERIAL.lock().await;
        let dir = std::env::temp_dir().join(format!(
            "eclipse-comfy-hooks-{}",
            crate::token::random_hex(4).unwrap_or_else(|_| "0000".into())
        ));
        std::fs::create_dir_all(dir.join("image")).unwrap();
        std::fs::write(dir.join("image/trivial.json"), MOCK_TEMPLATE).unwrap();
        let log = dir.join("hook.log");
        let pre = script(&dir, "pre.sh", &format!("echo pre >> {}", log.display()));
        let post = script(&dir, "post.sh", &format!("echo post >> {}", log.display()));

        let object_info = serde_json::json!({
            "PrimitiveString": {"input": {"required": {}}},
            "SaveImage": {"input": {"required": {}}},
        })
        .to_string();
        let history = serde_json::json!({
            "p1": {"status": {"status_str": "success"}, "outputs": {"2": {"images": [{"filename": "out.png"}]}}}
        })
        .to_string();
        let base = serve(
            vec![
                ("/object_info".into(), 200, object_info),
                ("/prompt".into(), 200, r#"{"prompt_id":"p1"}"#.into()),
                ("/history".into(), 200, history),
                ("/view".into(), 200, "PNGDATA".into()),
            ],
            4,
        )
        .await;

        let hook = CommandHook::from_config(&gpu_hooks(pre, post, 20)).expect("configured");
        let rendered = mock_renderer(&base, dir.clone())
            .render_image(
                &ImageRequest::new("a barn", "landscape", 7).with_model(Some("trivial")),
                Some(Arc::new(hook)),
            )
            .await
            .expect("the render completes");
        assert!(rendered.warnings.is_empty(), "{:?}", rendered.warnings);
        let said = std::fs::read_to_string(&log).unwrap();
        assert_eq!(
            said.trim(),
            "pre\npost",
            "the pair brackets the render: {said}"
        );

        // Nothing configured, nothing run.
        assert!(CommandHook::from_config(&gpu_hooks(vec![], vec![], 20)).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A `pre_render` that fails stops the render before anything is dialled: the error names the
    /// hook, and a dead port proves no HTTP was attempted.
    #[tokio::test]
    async fn a_failing_pre_hook_blocks_the_render_and_names_itself() {
        let _serial = TEST_SERIAL.lock().await;
        let dir = std::env::temp_dir().join(format!(
            "eclipse-comfy-pre-{}",
            crate::token::random_hex(4).unwrap_or_else(|_| "0000".into())
        ));
        std::fs::create_dir_all(dir.join("image")).unwrap();
        std::fs::write(dir.join("image/trivial.json"), MOCK_TEMPLATE).unwrap();
        let pre = script(&dir, "fail.sh", "echo 'no vram' >&2; exit 3");
        let hook = CommandHook::from_config(&gpu_hooks(pre, vec![], 20)).expect("configured");
        // `/object_info` is answered first (validation precedes the hand-off), and the only route
        // the server offers is that one: a `/prompt` would 404 rather than block, so the sentence
        // under test can only be the hook's.
        let base = serve(
            vec![(
                "/object_info".into(),
                200,
                serde_json::json!({
                    "PrimitiveString": {"input": {"required": {}}},
                    "SaveImage": {"input": {"required": {}}},
                })
                .to_string(),
            )],
            2,
        )
        .await;
        let err = mock_renderer(&base, dir.clone())
            .render_image(
                &ImageRequest::new("a barn", "landscape", 7).with_model(Some("trivial")),
                Some(Arc::new(hook)),
            )
            .await
            .unwrap_err();
        assert!(err.contains("pre_render"), "{err}");
        assert!(
            err.contains("no vram"),
            "the hook's stderr is carried: {err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A failing `post_render` is a warning beside a finished render, never a lost render.
    #[tokio::test]
    async fn a_failing_post_hook_keeps_the_render_and_warns() {
        let _serial = TEST_SERIAL.lock().await;
        let dir = std::env::temp_dir().join(format!(
            "eclipse-comfy-post-{}",
            crate::token::random_hex(4).unwrap_or_else(|_| "0000".into())
        ));
        std::fs::create_dir_all(dir.join("image")).unwrap();
        std::fs::write(dir.join("image/trivial.json"), MOCK_TEMPLATE).unwrap();
        let post = script(&dir, "bad-handback.sh", "exit 1");
        let object_info = serde_json::json!({
            "PrimitiveString": {"input": {"required": {}}},
            "SaveImage": {"input": {"required": {}}},
        })
        .to_string();
        let history = serde_json::json!({
            "p1": {"status": {"status_str": "success"}, "outputs": {"2": {"images": [{"filename": "out.png"}]}}}
        })
        .to_string();
        let base = serve(
            vec![
                ("/object_info".into(), 200, object_info),
                ("/prompt".into(), 200, r#"{"prompt_id":"p1"}"#.into()),
                ("/history".into(), 200, history),
                ("/view".into(), 200, "PNGDATA".into()),
            ],
            4,
        )
        .await;
        let hook = CommandHook::from_config(&gpu_hooks(vec![], post, 20)).expect("configured");
        let rendered = mock_renderer(&base, dir.clone())
            .render_image(
                &ImageRequest::new("a barn", "landscape", 7).with_model(Some("trivial")),
                Some(Arc::new(hook)),
            )
            .await
            .expect("the render stands");
        assert_eq!(rendered.bytes, b"PNGDATA");
        assert_eq!(rendered.warnings.len(), 1, "{:?}", rendered.warnings);
        assert!(
            rendered.warnings[0].contains("post_render"),
            "{:?}",
            rendered.warnings
        );
        assert!(
            rendered.warnings[0].contains("nothing was handed back"),
            "{:?}",
            rendered.warnings
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The deadline kills the hook's process group: a hand-back that hangs must not hang Eclipse.
    #[tokio::test]
    async fn a_hook_that_hangs_is_killed_at_the_deadline() {
        let _serial = TEST_SERIAL.lock().await;
        let dir = std::env::temp_dir().join(format!(
            "eclipse-comfy-timeout-{}",
            crate::token::random_hex(4).unwrap_or_else(|_| "0000".into())
        ));
        std::fs::create_dir_all(dir.join("image")).unwrap();
        std::fs::write(dir.join("image/trivial.json"), MOCK_TEMPLATE).unwrap();
        let pre = script(&dir, "sleep.sh", "sleep 30");
        let hook = CommandHook::from_config(&gpu_hooks(pre, vec![], 1)).expect("configured");
        let base = serve(
            vec![(
                "/object_info".into(),
                200,
                serde_json::json!({
                    "PrimitiveString": {"input": {"required": {}}},
                    "SaveImage": {"input": {"required": {}}},
                })
                .to_string(),
            )],
            2,
        )
        .await;
        let started = Instant::now();
        let err = mock_renderer(&base, dir.clone())
            .render_image(
                &ImageRequest::new("a barn", "landscape", 7).with_model(Some("trivial")),
                Some(Arc::new(hook)),
            )
            .await
            .unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "bounded: {:?}",
            started.elapsed()
        );
        assert!(err.contains("did not finish within 1s"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_hook_program_is_resolved_the_way_the_kernel_would() {
        assert!(resolve_program("sh").is_some(), "PATH lookup");
        assert!(resolve_program("/nonexistent/hook").is_none());
        assert!(resolve_program("no-such-hook-program").is_none());
    }

    /// `#1851`, `#1869`: the shipped video templates parse and fill completely — a leftover `{{…}}`
    /// is a render that dies at `POST /prompt` after the cards were already freed.
    #[test]
    fn the_shipped_video_templates_parse_and_fill_for_the_lane() {
        for (model, _) in BUILTIN_VIDEO_TEMPLATES {
            let text = builtin_template("video", model).expect("shipped");
            let template = Template::parse("video", model, text, "<built in>").expect(model);
            assert_eq!(template.lane, "video");
            let mut values: BTreeMap<String, Value> = BTreeMap::new();
            insert_str(&mut values, "prompt", "a gull over a grey sea");
            insert_num(&mut values, "seed", 7u64);
            insert_num(&mut values, "refine_seed", 8u64);
            insert_num(&mut values, "width", 672u64);
            insert_num(&mut values, "height", 384u64);
            insert_num(&mut values, "final_width", 1344u64);
            insert_num(&mut values, "final_height", 768u64);
            insert_num(&mut values, "frames", 107u64);
            insert_num(&mut values, "fps", 24u64);
            insert_str(&mut values, "unet", "u.safetensors");
            insert_str(&mut values, "clip", "c.safetensors");
            insert_str(&mut values, "vae_video", "vv.safetensors");
            insert_str(&mut values, "vae_audio", "va.safetensors");
            insert_str(&mut values, "first_frame", "first.png");
            insert_str(&mut values, "last_frame", "last.png");
            // `#1869`: the reference variant's two slots, filled for every template because only
            // the declared ones reach the graph.
            insert_str(&mut values, "reference", "ref.png");
            insert_str(&mut values, "unet_ref2v", "r2v.safetensors");
            let declared: BTreeMap<String, Value> = values
                .into_iter()
                .filter(|(name, _)| template.slots.contains_key(name))
                .collect();
            let graph = template.fill(&declared, false).expect(model);
            let text = graph.to_string();
            assert!(!text.contains("{{"), "{model} left a slot unfilled: {text}");
            // The save node is what the collector reads, and the two decoders are what makes H3
            // joint: a graph missing one renders the whole job and delivers nothing.
            assert!(template.save_node == "19", "{model}");
            assert!(
                text.contains("VAEDecodeAudio"),
                "{model} has no audio decoder"
            );
        }
    }

    /// `#1852`: the shipped music template parses, fills, and switches saver with the format —
    /// the graph is the file, so this is what "the lane builds no graph" means in practice.
    #[test]
    fn the_shipped_music_template_fills_and_picks_a_saver_per_format() {
        let text = builtin_template("music", "yue2").expect("shipped");
        let template = Template::parse("music", "yue2", text, "<built in>").expect("yue2");
        assert_eq!(template.lane, "music");
        assert_eq!(template.save_node, "10");
        let mut offered: Vec<&str> = template.savers.keys().map(String::as_str).collect();
        offered.sort_unstable();
        assert_eq!(
            offered,
            ["flac", "mp3", "opus"],
            "{:?}",
            template.savers.keys()
        );

        let mut values: BTreeMap<String, Value> = BTreeMap::new();
        insert_str(&mut values, "prompt", "synthwave");
        insert_str(&mut values, "style", "English, synthwave, 100 BPM");
        insert_str(&mut values, "lyrics", "[Verse 1]\na line");
        insert_num(&mut values, "seed", 7u64);
        insert_num(&mut values, "max_duration", 210u64);
        insert_num(&mut values, "steps", 32u64);
        insert_str(&mut values, "sampler", "dpm_2");
        insert_str(&mut values, "scheduler", "sgm_uniform");
        insert_str(&mut values, "ckpt", "yue2_3b_bf16.safetensors");
        insert_str(&mut values, "filename_prefix", "Music/probe");
        insert_str(&mut values, "quality", "320k");
        let declared: BTreeMap<String, Value> = values
            .into_iter()
            .filter(|(name, _)| template.slots.contains_key(name))
            .collect();
        let base = template.fill(&declared, false).expect("fills");
        assert!(!base.to_string().contains("{{"), "{}", base);

        for (format, class) in [
            ("flac", "SaveAudio"),
            ("mp3", "SaveAudioMP3"),
            ("opus", "SaveAudioOpus"),
        ] {
            let graph = template
                .with_saver(base.clone(), format, &declared)
                .expect(format);
            assert_eq!(graph["10"]["class_type"], class, "{format}");
            let text = graph.to_string();
            assert!(
                !text.contains("{{"),
                "{format} left a slot unfilled: {text}"
            );
            // The decode node is what the saver reads, so a swap must not lose the link.
            assert_eq!(graph["10"]["inputs"]["audio"], serde_json::json!(["9", 0]));
        }
    }

    /// The frame count is H3's `17n + 5`, and the arithmetic is the model's, not the caller's.
    #[test]
    fn frames_snap_to_the_models_arithmetic() {
        let video = crate::config::VideoGenerationConfig::default();
        for (seconds, frames) in [(1, 22), (5, 107), (15, 345)] {
            assert_eq!(video.frames(seconds), frames, "{seconds}s at 24 fps");
            assert_eq!(frames % 17, 5, "17n + 5");
        }
        // A nonsense zero is a one-frame floor, never a zero-frame graph.
        assert!(video.frames(0) >= 17);
    }

    /// `#1851` acceptance 2's shape: a SaveVideo artifact (a `video`/`images` array) is collected by
    /// shape, not by the picture lane's key.
    #[tokio::test]
    async fn render_video_collects_a_save_video_artifact() {
        let _serial = TEST_SERIAL.lock().await;
        let object_info = video_object_info();
        let history = serde_json::json!({
            "p1": {"status": {"status_str": "success"}, "outputs": {"19": {"images": [{"filename": "clip_00001_.mp4"}]}}}
        })
        .to_string();
        let base = serve(
            vec![
                ("/object_info".into(), 200, object_info),
                ("/prompt".into(), 200, r#"{"prompt_id":"p1"}"#.into()),
                ("/history".into(), 200, history),
                ("/view".into(), 200, "MP4DATA".into()),
            ],
            4,
        )
        .await;
        let dir = std::env::temp_dir().join(format!(
            "eclipse-video-{}",
            crate::token::random_hex(4).unwrap_or_else(|_| "0000".into())
        ));
        let mut renderer = mock_renderer(&base, dir.clone());
        renderer.video.enabled = true;
        let request = VideoRequest {
            prompt: "a gull over a grey sea".into(),
            seconds: 1,
            seed: 3,
            ..Default::default()
        };
        let rendered = renderer
            .render_video(&request, None)
            .await
            .expect("the clip lands");
        assert_eq!(rendered.bytes, b"MP4DATA");
        assert_eq!(rendered.filename, "clip_00001_.mp4");
        assert_eq!(rendered.final_dims, (1344, 768));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The mode decides the template file: plain, `-i2v`, `-firstlast`, and a variant that does not
    /// exist fails by naming the file it wanted.
    #[tokio::test]
    async fn the_mode_picks_the_template_variant() {
        // `#2994`'s CI red: this test calls `render_video`, which takes the process-wide
        // `RENDER_LOCK`, and it did so without taking `TEST_SERIAL` like every other render test
        // here. Any test holding the lock at that moment made it fail with "a generation job is
        // already running in this process" — which is what redded CI on a diff that never touched
        // this file. The lock is process-wide on purpose; the test has to take its turn.
        let _serial = TEST_SERIAL.lock().await;
        let dir = std::env::temp_dir().join(format!(
            "eclipse-video-mode-{}",
            crate::token::random_hex(4).unwrap_or_else(|_| "0000".into())
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let renderer = mock_renderer("http://127.0.0.1:9", dir.clone());
        let plain = VideoRequest {
            prompt: "x".into(),
            seconds: 1,
            ..Default::default()
        };
        assert_eq!(plain.mode(), "plain");
        assert_eq!(plain.template_stem("minimax-h3"), "minimax-h3");
        let i2v = VideoRequest {
            first_frame: Some("a.png".into()),
            ..plain.clone()
        };
        assert_eq!(i2v.template_stem("minimax-h3"), "minimax-h3-i2v");
        let fl = VideoRequest {
            first_frame: Some("a.png".into()),
            last_frame: Some("b.png".into()),
            ..plain.clone()
        };
        assert_eq!(fl.mode(), "firstlast");
        assert_eq!(fl.template_stem("minimax-h3"), "minimax-h3-firstlast");
        // A last frame alone is not a mode, and the refusal happens before anything is dialled.
        let err = renderer
            .render_video(
                &VideoRequest {
                    last_frame: Some("b.png".into()),
                    ..plain
                },
                None,
            )
            .await
            .unwrap_err();
        assert!(err.contains("needs `image`"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An `/object_info` that knows every class the shipped template uses, and nothing about their
    /// inputs: enough for validation to pass without inventing a server.
    fn video_object_info() -> String {
        // The document as written: every class it names, with no opinion about their inputs.
        let graph: Value =
            serde_json::from_str(builtin_template("video", "minimax-h3").expect("shipped"))
                .expect("valid JSON");
        let mut classes = serde_json::Map::new();
        for node in graph
            .as_object()
            .map(|object| object.values().collect::<Vec<_>>())
            .unwrap_or_default()
        {
            if let Some(class) = node.get("class_type").and_then(Value::as_str) {
                classes.insert(
                    class.to_string(),
                    serde_json::json!({"input": {"required": {}}}),
                );
            }
        }
        Value::Object(classes).to_string()
    }

    /// `#1851`: the shipped templates are the reference for the model-file defaults, so a rename in
    /// one place and not the other is a render that fails after the eviction.
    #[test]
    fn the_video_config_defaults_name_files_the_templates_use() {
        let video = crate::config::VideoGenerationConfig::default();
        for model in ["minimax-h3", "minimax-h3-i2v", "minimax-h3-firstlast"] {
            let text = builtin_template("video", model).expect("shipped");
            assert!(text.contains("minimax_h3_latent_upscaler_3d_conv_v1_fp16.safetensors"));
            assert!(
                text.contains("minimax_h3_taomate_fl2va_3step_ema_comfyui.safetensors"),
                "{model}: the turbo LoRA is template-owned"
            );
        }
        assert_eq!(
            video.unet_fl2v,
            crate::config::DEFAULT_VIDEO_UNET_FL2V.to_string()
        );
    }

    /// One test for the whole cycle, because `RENDER_LOCK` is process-wide on purpose: two render
    /// tests in one binary would race for it, which is exactly what the lock exists to prevent.
    #[tokio::test]
    async fn a_render_queues_polls_and_collects_the_file_under_the_ceiling() {
        let _serial = TEST_SERIAL.lock().await;
        let dir = std::env::temp_dir().join(format!(
            "eclipse-comfy-render-{}",
            crate::token::random_hex(4).unwrap_or_else(|_| "0000".into())
        ));
        std::fs::create_dir_all(dir.join("image")).unwrap();
        std::fs::write(dir.join("image/trivial.json"), MOCK_TEMPLATE).unwrap();

        let object_info = serde_json::json!({
            "PrimitiveString": {"input": {"required": {}}},
            "SaveImage": {"input": {"required": {}}},
        })
        .to_string();
        let history = serde_json::json!({
            "p1": {
                "status": {"status_str": "success", "completed": true},
                "outputs": {"2": {"images": [{"filename": "out.png", "subfolder": "", "type": "output"}]}}
            }
        })
        .to_string();
        let base = serve(
            vec![
                ("/object_info".into(), 200, object_info.clone()),
                ("/prompt".into(), 200, r#"{"prompt_id":"p1"}"#.into()),
                ("/history".into(), 200, history.clone()),
                ("/view".into(), 200, "PNGDATA".into()),
            ],
            4,
        )
        .await;

        let renderer = mock_renderer(&base, dir.clone());
        let rendered = renderer
            .render_image(
                &ImageRequest::new("a barn", "landscape", 7).with_model(Some("trivial")),
                None,
            )
            .await
            .expect("the mock server answers the whole cycle");
        assert_eq!(rendered.prompt_id, "p1");
        assert_eq!(rendered.filename, "out.png");
        assert_eq!(rendered.bytes, b"PNGDATA");
        // `[generation.image] aspect_buckets` wins over the template's own bucket: the operator's
        // list is the one a render is validated against.
        assert_eq!(rendered.native, (1376, 768));

        // The ceiling bounds the `/view` path too, and the sentence names the file.
        let cap_base = serve(
            vec![
                ("/object_info".into(), 200, object_info),
                ("/prompt".into(), 200, r#"{"prompt_id":"p1"}"#.into()),
                ("/history".into(), 200, history),
                ("/view".into(), 200, "X".repeat(5000)),
            ],
            4,
        )
        .await;
        let mut capped = mock_renderer(&cap_base, dir.clone());
        capped.max_bytes = 1024;
        let err = capped
            .render_image(
                &ImageRequest::new("a barn", "landscape", 7).with_model(Some("trivial")),
                None,
            )
            .await
            .unwrap_err();
        assert!(err.contains("max_bytes"), "{err}");
        assert!(err.contains("out.png"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `#3202`: a generation future dropped mid-render never reached its own `cancel` or its
    /// `after_render` — the per-call cancel of `#3087` drops the whole future — so the job stayed
    /// queued on the GPU and the resident writer's card was never handed back.
    ///
    /// Both halves are asserted against a real socket: the `/interrupt` + `/queue delete` the
    /// guard sends, and the hook call it makes.
    #[tokio::test]
    async fn a_render_future_dropped_mid_job_still_cancels_and_hands_the_card_back() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let _serial = TEST_SERIAL.lock().await;

        struct Recording {
            after: AtomicUsize,
        }
        #[async_trait::async_trait]
        impl RenderHook for Recording {
            async fn before_render(&self, _lane: &str) -> Result<(), String> {
                Ok(())
            }
            async fn after_render(&self, _lane: &str, ok: bool) -> Option<String> {
                // A dropped future did not succeed at anything.
                assert!(
                    !ok,
                    "a render nobody waited for is not a render that worked"
                );
                self.after.fetch_add(1, Ordering::SeqCst);
                None
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "eclipse-comfy-drop-{}",
            crate::token::random_hex(4).unwrap_or_else(|_| "0000".into())
        ));
        std::fs::create_dir_all(dir.join("image")).unwrap();
        std::fs::write(dir.join("image/trivial.json"), MOCK_TEMPLATE).unwrap();

        // `/history` answers a job that is still running, so `wait_for` keeps polling and the
        // future never ends on its own — exactly the shape a cancel lands in.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let recorder = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let recorder = recorder.clone();
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut raw = Vec::new();
                    let mut buf = [0u8; 4096];
                    let head_end = loop {
                        let n = socket.read(&mut buf).await.unwrap_or(0);
                        if n == 0 {
                            break None;
                        }
                        raw.extend_from_slice(&buf[..n]);
                        if let Some(at) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            break Some(at);
                        }
                    };
                    let Some(head_end) = head_end else { return };
                    let head = String::from_utf8_lossy(&raw[..head_end]).to_string();
                    let path = head
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/")
                        .to_string();
                    recorder.lock().unwrap().push(path.clone());
                    let body = if path.starts_with("/object_info") {
                        r#"{"PrimitiveString":{"input":{"required":{}}},"SaveImage":{"input":{"required":{}}}}"#
                            .to_string()
                    } else if path.starts_with("/prompt") {
                        r#"{"prompt_id":"p1"}"#.to_string()
                    } else if path.starts_with("/history") {
                        // Still running: no `status_str`, so `wait_for` polls on.
                        r#"{"p1":{"status":{"completed":false},"outputs":{}}}"#.to_string()
                    } else {
                        "{}".to_string()
                    };
                    let _ = socket
                        .write_all(
                            format!(
                                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                                body.len()
                            )
                            .as_bytes(),
                        )
                        .await;
                });
            }
        });

        let renderer = mock_renderer(&base, dir.clone());
        let hook = Arc::new(Recording {
            after: AtomicUsize::new(0),
        });
        // The cancel a caller's Stop performs: poll the render a moment, then drop it. Boxed so
        // the future is really dropped — `tokio::pin!` gives a reference, and dropping that leaves
        // the future alive on the stack, which is the one thing this test must not do.
        let request = ImageRequest::new("a barn", "landscape", 7).with_model(Some("trivial"));
        {
            let mut running = Box::pin(renderer.render_image(&request, Some(hook.clone())));
            let _ = tokio::time::timeout(Duration::from_millis(1200), &mut running).await;
        }

        // The guard's two requests go out on a detached task; give it a moment to land.
        let already_cancelled = || {
            let paths = seen.lock().unwrap();
            paths.iter().any(|p| p.starts_with("/interrupt"))
                && paths.iter().any(|p| p.starts_with("/queue"))
        };
        for _ in 0..50 {
            if already_cancelled() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let paths = seen.lock().unwrap().clone();
        assert!(
            paths.iter().any(|p| p.starts_with("/interrupt")),
            "the dropped render must stop the job on the server: {paths:?}"
        );
        assert!(
            paths.iter().any(|p| p.starts_with("/queue")),
            "and take it out of the queue: {paths:?}"
        );
        assert_eq!(
            hook.after.load(Ordering::SeqCst),
            1,
            "the post-render hand-back ran exactly once for the dropped render"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_graph_the_server_refuses_is_reported_with_its_own_body() {
        let object_info =
            serde_json::json!({"PrimitiveString": {"input": {"required": {}}}}).to_string();
        let base = serve(
            vec![
                ("/object_info".into(), 200, object_info),
                (
                    "/prompt".into(),
                    200,
                    r#"{"error":"invalid prompt","node_errors":{"1":{"errors":["bad"]}}}"#.into(),
                ),
            ],
            2,
        )
        .await;
        let renderer = mock_renderer(&base, std::env::temp_dir());
        let graph = serde_json::json!({
            "1": {"class_type": "PrimitiveString", "inputs": {"value": "x"}},
        });
        let err = renderer.submit(&graph).await.unwrap_err();
        assert!(
            err.contains("node_errors"),
            "the body is surfaced verbatim: {err}"
        );
    }

    #[test]
    fn a_seed_is_bounded_and_a_slug_reads_as_a_name() {
        assert!(seed_now() < (1 << 31));
        assert_eq!(prompt_slug("A red barn, at dusk!"), "a-red-barn-at-dusk");
        assert_eq!(prompt_slug("   "), "render");
        assert!(prompt_slug(&"x".repeat(200)).len() <= 40);
    }

    #[test]
    fn models_in_lists_a_dropped_template_and_keeps_the_shipped_one_visible() {
        let dir = std::env::temp_dir().join("eclipse-comfy-models");
        let lane = dir.join("image");
        std::fs::create_dir_all(&lane).unwrap();
        std::fs::write(lane.join("trivial.json"), TWO_NODE).unwrap();
        let models = Template::models_in(&dir, "image");
        assert!(models.contains(&"trivial".to_string()), "{models:?}");
        assert!(
            models.contains(&crate::config::DEFAULT_IMAGE_MODEL.to_string()),
            "the built-in is in the enum: {models:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
