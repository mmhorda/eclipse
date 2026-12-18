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

/// `eclipse plugins test <tool> [args]` (`#2307`): run one plugin command outside a run, with the
/// exact stdin envelope a real call sends, and print what it answered.
///
/// Exits 0 when the command exited 0, 1 when it failed (or the tool could not be resolved), so a
/// script can gate on the plugin's own contract.
pub async fn test(
    cfg: &Config,
    style: &Style,
    tool: &str,
    arguments: &str,
    as_json: bool,
) -> Result<i32> {
    use eclipse_core::plugins;
    let arguments = if arguments.trim().is_empty() {
        use std::io::Read;
        let mut buf = String::new();
        let _ = std::io::stdin().read_to_string(&mut buf);
        buf
    } else {
        arguments.to_string()
    };
    let args: serde_json::Value = if arguments.trim().is_empty() {
        serde_json::json!({})
    } else {
        match serde_json::from_str(&arguments) {
            Ok(v) => v,
            Err(e) => {
                let why = format!(
                    "arguments are not JSON: {e}. Pass an object, e.g. '{{\"image\": \"...\"}}'"
                );
                if as_json {
                    println!(
                        "{}",
                        serde_json::json!({"tool": tool, "ok": false, "error": why})
                    );
                } else {
                    eprintln!("{} {why}", style.red("error:"));
                }
                return Ok(1);
            }
        }
    };
    let loaded = plugins::load(&cfg.plugins_dirs(&process_env), &cfg.plugins.enabled)
        // `#2401`: the trust list is what decides whether an `override = true` entry may take a
        // name, here as in `Plugins::tools` — without it this command could not resolve the
        // override a real call would run.
        .with_config_mcp_env(cfg, &process_env)
        .with_scripts_dir(cfg.scripts_dir(&process_env));
    let workspace = cfg.workspace_root(&process_env);
    let run = match loaded
        .run_tool(tool, &args, &workspace, cfg.tools.max_output_bytes)
        .await
    {
        Ok(run) => run,
        Err(e) => {
            if as_json {
                println!(
                    "{}",
                    serde_json::json!({"tool": tool, "ok": false, "error": e})
                );
            } else {
                eprintln!("{} {e}", style.red("error:"));
            }
            return Ok(1);
        }
    };
    let ok = run.code == Some(0);
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "ok": ok,
                "plugin": run.plugin,
                "tool": run.tool,
                "command": run.command,
                "cwd": run.cwd.display().to_string(),
                "payload": run.payload,
                "stdout": run.stdout,
                "stderr": run.stderr,
                "exit_code": run.code,
                "truncated": run.stdout_cut,
            }))?
        );
        return Ok(if ok { 0 } else { 1 });
    }
    let code = run
        .code
        .map(|c| c.to_string())
        .unwrap_or_else(|| "signal".into());
    let head = format!("{} › {}: exit {}", run.plugin, run.tool, code);
    if ok {
        println!("{}", style.green(&head));
    } else {
        println!("{}", style.red(&head));
    }
    let stdout = run.stdout.trim_end_matches('\n');
    if !stdout.is_empty() || run.stdout_cut {
        println!("--- stdout ---");
        println!("{stdout}");
        if run.stdout_cut {
            println!("[truncated]");
        }
    }
    let stderr = run.stderr.trim_end_matches('\n');
    if !stderr.is_empty() {
        println!("--- stderr ---");
        println!("{stderr}");
    }
    Ok(if ok { 0 } else { 1 })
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
