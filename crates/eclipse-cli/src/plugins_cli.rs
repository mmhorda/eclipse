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

fn indexes_path(cfg: &Config) -> Result<std::path::PathBuf> {
    Ok(eclipse_core::plugin_index::Sources::path(
        &cfg.state_dir(&process_env)?,
    ))
}

/// `#2713`: one index document, fetched through core so the reach policy is the shared one.
async fn fetch_index(url: &str) -> Result<eclipse_core::plugin_index::Index> {
    eclipse_core::plugin_index::fetch(url, std::time::Duration::from_secs(20))
        .await
        .map_err(|e| anyhow::anyhow!(e))
}

/// `eclipse plugins index add <URL>`: read it, prove it parses, remember it and its document.
pub async fn index_add(cfg: &Config, style: &Style, url: String, as_json: bool) -> Result<()> {
    let index = fetch_index(&url).await?;
    let path = indexes_path(cfg)?;
    let mut sources =
        eclipse_core::plugin_index::Sources::load(&path).map_err(|e| anyhow::anyhow!(e))?;
    let added = sources.add(&url);
    let now = eclipse_core::maintenance::now() as i64 * 1000;
    if let Some(source) = sources.get_mut(&url) {
        source.read_ms = now;
        source.index = Some(index.clone());
    }
    sources.save(&path).map_err(|e| anyhow::anyhow!(e))?;
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "url": url,
                "added": added,
                "name": index.name,
                "plugins": index.plugins.len(),
            }))?
        );
        // The same sentence the human output shows, on stderr so the JSON on stdout stays exact.
        eprintln!("{}", style.dim(eclipse_core::plugin_index::Index::warn()));
        return Ok(());
    }
    println!(
        "{} {} {} plugin(s)",
        style.green(if added { "index added" } else { "index read" }),
        style.cyan(&url),
        index.plugins.len()
    );
    // The one sentence every surface that shows an index has to show: the format is checked, the
    // claims are not.
    println!("  {}", style.dim(eclipse_core::plugin_index::Index::warn()));
    Ok(())
}

/// `eclipse plugins index list`: the URLs this install reads, and what each listed.
pub fn index_list(cfg: &Config, style: &Style, as_json: bool) -> Result<()> {
    let path = indexes_path(cfg)?;
    let sources =
        eclipse_core::plugin_index::Sources::load(&path).map_err(|e| anyhow::anyhow!(e))?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&sources.indexes)?);
        eprintln!("{}", style.dim(eclipse_core::plugin_index::Index::warn()));
        return Ok(());
    }
    if sources.indexes.is_empty() {
        println!(
            "{}",
            style.dim("no index — `eclipse plugins index add <url>` reads one")
        );
        return Ok(());
    }
    for source in &sources.indexes {
        let count = source.index.as_ref().map_or(0, |i| i.plugins.len());
        let read = if source.read_ms > 0 {
            format!("{count} plugin(s)")
        } else {
            "never read".to_string()
        };
        println!("{}  {}", style.cyan(&source.url), style.dim(&read));
    }
    println!();
    println!("{}", style.dim(eclipse_core::plugin_index::Index::warn()));
    Ok(())
}

/// `eclipse plugins index remove <URL>`: forget one index. Installed plugins are untouched.
pub fn index_remove(cfg: &Config, style: &Style, url: &str) -> Result<()> {
    let path = indexes_path(cfg)?;
    let mut sources =
        eclipse_core::plugin_index::Sources::load(&path).map_err(|e| anyhow::anyhow!(e))?;
    if !sources.remove(url) {
        bail!("no index is registered at {url}");
    }
    sources.save(&path).map_err(|e| anyhow::anyhow!(e))?;
    println!("{} {}", style.green("removed index"), style.cyan(url));
    println!(
        "  {}",
        style.dim("a plugin already installed from it stays where it is")
    );
    Ok(())
}

/// One hit across every index this install reads.
struct Hit<'a> {
    url: &'a str,
    entry: &'a eclipse_core::plugin_index::Entry,
    version: Option<&'a eclipse_core::plugin_index::Version>,
}

/// Every entry matching `query`, from the documents each index last answered with.
fn collect<'a>(sources: &'a eclipse_core::plugin_index::Sources, query: &str) -> Vec<Hit<'a>> {
    let mut hits = Vec::new();
    for source in &sources.indexes {
        let Some(index) = &source.index else { continue };
        for entry in index.search(query) {
            hits.push(Hit {
                url: &source.url,
                entry,
                version: entry.recommended(),
            });
        }
    }
    hits
}

/// `eclipse plugins search <query>`: what exists, without already knowing its repository.
pub fn search(cfg: &Config, style: &Style, query: &str, as_json: bool) -> Result<()> {
    let path = indexes_path(cfg)?;
    let sources =
        eclipse_core::plugin_index::Sources::load(&path).map_err(|e| anyhow::anyhow!(e))?;
    let hits = collect(&sources, query);
    if as_json {
        let rows: Vec<serde_json::Value> = hits
            .iter()
            .map(|h| {
                serde_json::json!({
                    "name": h.entry.name,
                    "title": h.entry.title,
                    "description": h.entry.description,
                    "author": h.entry.author,
                    "version": h.version.map(|v| v.version.clone()),
                    "source": h.version.map(|v| v.source.clone()),
                    "eclipse": h.version.and_then(|v| v.eclipse.clone()),
                    "index": h.url,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&rows)?);
        eprintln!("{}", style.dim(eclipse_core::plugin_index::Index::warn()));
        return Ok(());
    }
    if hits.is_empty() {
        if sources.indexes.is_empty() {
            println!(
                "{}",
                style.dim("no index — `eclipse plugins index add <url>` reads one")
            );
        } else {
            println!("{} {}", style.dim("no plugin matches"), style.cyan(query));
        }
        return Ok(());
    }
    let width = hits
        .iter()
        .map(|h| h.entry.name.len())
        .chain(std::iter::once(4))
        .max()
        .unwrap_or(4);
    println!(
        "{}",
        style.dim(&format!(
            "{}  {}  {}",
            crate::ui::pad("NAME", width),
            crate::ui::pad("VERSION", 8),
            "DESCRIPTION"
        ))
    );
    for hit in &hits {
        println!(
            "{}  {}  {}",
            crate::ui::pad(&hit.entry.name, width),
            crate::ui::pad(hit.version.map(|v| v.version.as_str()).unwrap_or("-"), 8),
            hit.entry.description
        );
    }
    println!();
    println!(
        "{} {}",
        style.dim("install one with"),
        style.cyan("eclipse plugins install <name>[@<version>]")
    );
    println!("{}", style.dim(eclipse_core::plugin_index::Index::warn()));
    Ok(())
}

/// What an install-by-name resolved to: the source string `install` already takes, and the claims
/// the index made about it (`#2713`).
#[derive(Clone)]
struct Resolved {
    source: String,
    version: String,
    api: Option<u32>,
    eclipse: Option<String>,
}

/// Resolve `name` or `name@version` against the indexes this install reads.
///
/// `Ok(None)` means "no index knows this name", which is how the caller tells a name from a path
/// or a `git:` string without guessing: a source that is not a URL or a path is looked up.
fn resolve_from_indexes(cfg: &Config, spec: &str) -> Result<Option<Resolved>> {
    let path = indexes_path(cfg)?;
    let sources =
        eclipse_core::plugin_index::Sources::load(&path).map_err(|e| anyhow::anyhow!(e))?;
    let (name, pin) = match spec.split_once('@') {
        Some((n, v)) => (n, Some(v)),
        None => (spec, None),
    };
    for source in &sources.indexes {
        let Some(index) = &source.index else { continue };
        let Some(entry) = index.find(name) else {
            continue;
        };
        let version = match pin {
            Some(pin) => entry.pinned(pin).ok_or_else(|| {
                let known: Vec<&str> = entry.versions.iter().map(|v| v.version.as_str()).collect();
                anyhow::anyhow!(
                    "`{name}` has no version {pin} in {}; it publishes {}",
                    source.url,
                    known.join(", ")
                )
            })?,
            None => entry.recommended().ok_or_else(|| {
                anyhow::anyhow!("`{name}` in {} names no version to install", source.url)
            })?,
        };
        return Ok(Some(Resolved {
            source: version.source.clone(),
            version: version.version.clone(),
            api: version.api,
            eclipse: version.eclipse.clone(),
        }));
    }
    Ok(None)
}

/// Does a source string name a path or a git ref rather than an index entry?
fn looks_like_a_source(spec: &str) -> bool {
    spec.starts_with("git:")
        || spec.starts_with("http://")
        || spec.starts_with("https://")
        || spec.starts_with('/')
        || spec.starts_with("./")
        || spec.starts_with("../")
        || spec.starts_with('~')
        || std::path::Path::new(spec).exists()
}

/// `#2713`: a compatibility claim is a refusal, not a warning.
///
/// `api` is checked at load already, so the index can only make the failure earlier and clearer.
/// A range this build cannot read is a note, not a refusal — refusing on syntax it does not know
/// would be worse than saying so.
fn check_compat(spec: &str, res: &Resolved) -> Result<()> {
    let build = eclipse_core::plugin_index::build_version();
    if let Some(claim) = res.eclipse.as_deref() {
        match eclipse_core::plugin_index::satisfies(claim, build) {
            Some(true) => {}
            Some(false) => bail!(
                "`{spec}` {} declares `eclipse = \"{claim}\"` and this build is {build}: it refuses \
                 rather than installing something that will not load",
                res.version
            ),
            None => eprintln!(
                "warning: `{spec}` {} claims `eclipse = \"{claim}\"`, which this build cannot read \
                 — installing anyway",
                res.version
            ),
        }
    }
    // The manifest's own `api` is checked at load — `plugins::load` refuses a plugin that declares
    // a level this build does not read — so the index cannot refuse here without duplicating that
    // rule. What it does is name the level in what it reports, so a mismatch is read before the
    // load rather than after it.
    Ok(())
}

pub fn install(
    cfg: &Config,
    style: &Style,
    source: String,
    name: Option<&str>,
    as_json: bool,
) -> Result<()> {
    // `#2713`: a bare name (and optional `@version`) is resolved against the indexes this install
    // reads; anything that looks like a path or a git ref goes straight through as before.
    let mut pinned: Option<Resolved> = None;
    let source = if looks_like_a_source(&source) {
        source
    } else {
        match resolve_from_indexes(cfg, &source)? {
            Some(res) => {
                check_compat(&source, &res)?;
                // Resolved from an index: the index's claims were not checked, so say so on stderr
                // (stdout stays the install's own output, JSON included).
                eprintln!("{}", style.dim(eclipse_core::plugin_index::Index::warn()));
                pinned = Some(res.clone());
                res.source
            }
            None => source,
        }
    };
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
            "{} {} {}{}",
            style.green("installed"),
            style.cyan(&d.entry.name),
            style.dim(&d.entry.source),
            pinned
                .as_ref()
                .map(|p| match p.api {
                    Some(api) => format!(" ({}, plugin api {api})", p.version),
                    None => format!(" ({})", p.version),
                })
                .unwrap_or_default()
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
