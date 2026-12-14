//! `eclipse generation templates` — which graph each lane would run, and where it comes from.
//!
//! The graphs are ordinary JSON files under `[generation] template_dir`; the copies compiled into
//! the binary are a fallback so a fresh install renders before anyone has written a file. That is
//! easy to say and impossible to see from the outside, which is what this verb is for: it resolves
//! each lane the way `Template::load` will and says `file` or `built in`, and `--export` writes the
//! shipped ones out so they can be edited. Nothing here decides what runs — it reports what the
//! loader would find.

use eclipse_core::comfy::builtin_templates;
use eclipse_core::config::Config;
use std::path::{Path, PathBuf};

/// One lane's line of the report.
struct Resolved {
    lane: &'static str,
    name: String,
    path: PathBuf,
    on_disk: bool,
}

fn lanes() -> [&'static str; 3] {
    ["image", "video", "music"]
}

/// Every template name a lane offers, files first and shipped ones after, deduplicated by name.
fn names_in(dir: &Path, lane: &str) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir.join(lane))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                return None;
            }
            Some(path.file_stem()?.to_str()?.to_string())
        })
        .collect();
    for (_, name, _) in builtin_templates()
        .into_iter()
        .filter(|(l, _, _)| *l == lane)
    {
        if !names.iter().any(|n| n == name) {
            names.push(name.to_string());
        }
    }
    names.sort();
    names.dedup();
    names
}

fn resolve(dir: &Path) -> Vec<Resolved> {
    let mut out = Vec::new();
    for lane in lanes() {
        for name in names_in(dir, lane) {
            let path = dir.join(lane).join(format!("{name}.json"));
            let on_disk = path.is_file();
            out.push(Resolved {
                lane,
                name,
                path,
                on_disk,
            });
        }
    }
    out
}

/// The configured stem per lane: `([generation.image] model, ...)`.
fn configured(cfg: &Config) -> [(&'static str, String); 3] {
    [
        ("image", cfg.generation.image.model.clone()),
        ("video", cfg.generation.video.model.clone()),
        ("music", cfg.generation.music.model.clone()),
    ]
}

/// The report: the directory, then every graph per lane with where it comes from, then what each
/// lane is configured to run and whether that name exists at all.
pub fn listing(cfg: &Config, env: &dyn Fn(&str) -> Option<String>, dir: Option<&Path>) -> String {
    let dir = dir
        .map(Path::to_path_buf)
        .unwrap_or_else(|| cfg.generation_template_dir(env));
    let resolved = resolve(&dir);
    let configured = configured(cfg);
    let mut out = String::new();

    out.push_str(&format!(
        "template_dir  {}  —  {}\n",
        dir.display(),
        if dir.is_dir() {
            "exists"
        } else {
            "absent: every lane is using the graph compiled into this binary"
        }
    ));
    for lane in lanes() {
        out.push_str(&format!("\n{lane}\n"));
        let mut any = false;
        for r in resolved.iter().filter(|r| r.lane == lane) {
            any = true;
            let source = if r.on_disk { "file" } else { "built in" };
            out.push_str(&format!(
                "  {:<26} {:<9} {}\n",
                r.name,
                source,
                r.path.display()
            ));
        }
        if !any {
            out.push_str("  (no graph: neither a file nor a shipped template)\n");
        }
    }

    out.push_str("\nwhat each lane runs\n");
    for (lane, model) in configured {
        let known = resolved.iter().any(|r| r.lane == lane && r.name == model);
        let source = match resolved.iter().find(|r| r.lane == lane && r.name == model) {
            Some(r) if r.on_disk => "file",
            Some(_) => "built in",
            None => "missing — this lane refuses to render",
        };
        out.push_str(&format!(
            "  [generation.{lane}] model = {model:<24} {source}\n"
        ));
        if !known {
            out.push_str(&format!(
                "    no template `{}` — drop one at {} or name a graph that exists\n",
                model,
                dir.join(lane).join(format!("{model}.json")).display()
            ));
        }
    }
    out.push_str(
        "\na file with the same name as a shipped graph wins; --export writes the shipped ones out",
    );
    out
}

/// Write every graph compiled into this binary under `dir`, creating the lane directories. An
/// existing file is left alone unless `force` — the file may be the one you are editing, and a
/// verb that quietly overwrites it is a trap.
pub fn export(dir: &Path, force: bool) -> Result<Vec<String>, String> {
    let mut said = Vec::new();
    for (lane, name, text) in builtin_templates() {
        let path = dir.join(lane).join(format!("{name}.json"));
        if path.exists() && !force {
            said.push(format!("kept     {} (already there)", path.display()));
            continue;
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
        }
        std::fs::write(&path, text).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        said.push(format!("wrote    {}", path.display()));
    }
    Ok(said)
}
