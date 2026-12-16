//! `eclipse plugins install | update`: a plugin is a directory with a manifest, so its install is
//! a skill's install (`#1199`) with a different manifest to verify.
//!
//! The trust gate is deliberately untouched: a plugin on disk is a plugin that can be loaded, and
//! `plugins.trust` is the list of ones that may run a tool without asking. Installing writes the
//! first and not the second.

use crate::ui::Style;
use anyhow::{bail, Result};
use eclipse_core::config::{process_env, Config};
use eclipse_core::skills_install::{self, Changed, Kind, Pick};

fn dest(cfg: &Config) -> Result<std::path::PathBuf> {
    let dirs = cfg.plugins_dirs(&process_env);
    let first = dirs
        .first()
        .ok_or_else(|| anyhow::anyhow!("this install has no plugin directory"))?;
    std::fs::create_dir_all(first).ok();
    Ok(first.clone())
}

fn ledger(cfg: &Config) -> Result<std::path::PathBuf> {
    Ok(cfg.state_dir(&process_env)?.join("installed.json"))
}

pub fn install(
    cfg: &Config,
    style: &Style,
    source: String,
    name: Option<&str>,
    as_json: bool,
) -> Result<()> {
    let origin = skills_install::parse_origin(&source)?;
    let pick = match name {
        Some(name) => Pick::Named(name.to_string()),
        None => Pick::Root,
    };
    let done = skills_install::install(&origin, pick, Kind::Plugin, &dest(cfg)?, &ledger(cfg)?)?;
    if as_json {
        let out: Vec<_> = done
            .iter()
            .map(|d| {
                serde_json::json!({
                    "name": d.entry.name,
                    "source": d.entry.source,
                    "commit": d.entry.commit,
                    "dir": d.entry.dir,
                    "files": d.files.iter().map(|(rel, size)| serde_json::json!({"path": rel, "bytes": size})).collect::<Vec<_>>(),
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }
    for d in done {
        println!(
            "{} {} {}",
            style.green("installed"),
            style.cyan(&d.entry.name),
            style.dim(&d.entry.source)
        );
        for (rel, size) in &d.files {
            println!("  {:<40} {:>8} B", rel, size);
        }
        // Said out loud, because "installed" is not "allowed to run": the tools ask until the
        // person names the plugin in `plugins.trust`.
        println!(
            "  {}",
            style.dim("its tools ask for approval until `plugins.trust` names it")
        );
    }
    Ok(())
}

pub fn update(
    cfg: &Config,
    style: &Style,
    name: Option<&str>,
    all: bool,
    as_json: bool,
) -> Result<()> {
    let dir = dest(cfg)?;
    let path = ledger(cfg)?;
    let recorded = skills_install::Ledger::load(&path)?;
    let kinds: Vec<String> = recorded
        .installed
        .iter()
        .filter(|i| i.kind == Kind::Plugin)
        .map(|i| i.name.clone())
        .collect();
    let names: Vec<String> = match (all, name) {
        (true, _) => kinds,
        (false, Some(name)) => vec![name.to_string()],
        (false, None) => bail!("name a plugin, or pass `--all`"),
    };
    if names.is_empty() {
        // `#2211`: `--json` is a contract even when there is nothing to update — `[]` is the same
        // shape the non-empty path prints, and a sentence is a parse failure at the other end.
        if as_json {
            println!("[]");
        } else {
            println!("{}", style.dim("no plugins installed by this command"));
        }
        return Ok(());
    }
    let mut failures = 0usize;
    let mut rows = Vec::new();
    for name in &names {
        match skills_install::update(Kind::Plugin, name, &dir, &path) {
            Ok(Changed::Same) => {
                if !as_json {
                    println!(
                        "{} {name} {}",
                        style.dim("unchanged"),
                        style.dim("same as its source")
                    )
                }
                rows.push(serde_json::json!({"name": name, "changed": false}));
            }
            Ok(Changed::Replaced {
                added,
                changed,
                removed,
            }) => {
                if !as_json {
                    println!("{} {}", style.green("updated"), style.cyan(name));
                    for rel in &added {
                        println!("  {} {rel}", style.green("added"));
                    }
                    for rel in &changed {
                        println!("  {} {rel}", style.yellow("changed"));
                    }
                    for rel in &removed {
                        println!("  {} {rel}", style.red("removed"));
                    }
                }
                rows.push(serde_json::json!({
                    "name": name, "changed": true,
                    "added": added, "modified": changed, "removed": removed
                }));
            }
            Err(e) => {
                failures += 1;
                eprintln!("{} {name}: {e}", style.red("failed:"));
                // `#1297`: a plugin that was not updated is a failure row, not an absent one — a
                // `--json` caller must be able to tell "checked, same" from "did not run".
                rows.push(serde_json::json!({
                    "name": name, "failed": true, "error": e.to_string()
                }));
            }
        }
    }
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!(rows))?
        );
    }
    if failures > 0 {
        bail!("{failures} plugin(s) could not be updated");
    }
    Ok(())
}
