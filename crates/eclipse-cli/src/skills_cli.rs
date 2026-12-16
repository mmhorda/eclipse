//! `eclipse skills list | view | validate`: what skills exist, where each one came from, and
//! which are broken.
//!
//! These print what [`eclipse_core::skills::discover`] finds from the same roots the prompt
//! index and the skill tools use, so the listing cannot describe a skill the agent does not
//! see. `validate` exists for scripts: it exits non-zero when anything is broken, and names each.

use crate::ui::Style;
use anyhow::{bail, Result};
use eclipse_core::config::{process_env, Config};
use eclipse_core::plugins::{self, Plugins};
use eclipse_core::skills::{self, Found, Report, Root};
use serde_json::json;

/// Discover skills the way the agent does: every root, plugins included.
pub fn discover(cfg: &Config, loaded: &Plugins) -> (Vec<Root>, Report) {
    let workspace = cfg.workspace_root(&process_env);
    let roots = skills::roots_for(cfg, &process_env, loaded, &workspace);
    let report = skills::discover(&roots);
    (roots, report)
}

fn discover_for(cfg: &Config) -> (Vec<Root>, Report) {
    let loaded = plugins::load(&cfg.plugins_dirs(&process_env), &cfg.plugins.enabled);
    discover(cfg, &loaded)
}

fn describe(found: &Found) -> serde_json::Value {
    let shadows: Vec<_> = found
        .shadows
        .iter()
        .map(|s| json!({"source": s.source.label(), "path": s.path}))
        .collect();
    let mut entry = json!({
        "name": found.name,
        "source": found.source.label(),
        "path": found.path,
        "broken": found.state.is_err(),
        "error": found.broken_reason(),
        "shadows": shadows,
    });
    if let Some(skill) = found.skill() {
        entry["description"] = json!(skill.meta.description);
        entry["version"] = json!(skill.meta.version);
        entry["tags"] = json!(skill.meta.tags);
        entry["requires"] = json!(skill.meta.requires);
    }
    entry
}

/// `eclipse skills list`.
pub fn list(cfg: &Config, style: &Style, as_json: bool) -> Result<()> {
    let (roots, report) = discover_for(cfg);
    let ledger = ledger_of(cfg)?;
    // `#1199`: a skill that came from a ref says so, instead of the bare `shared` it landed in.
    // The directory is what decides — two installs of one name in different roots are two copies.
    let origin = |found: &Found| -> String {
        ledger
            .for_dir(found.path.parent().unwrap_or(&found.path))
            .map(|entry| entry.source.clone())
            .unwrap_or_else(|| found.source.label().to_string())
    };
    for problem in &report.problems {
        eprintln!("{} {problem}", style.yellow("warning:"));
    }
    if as_json {
        let all: Vec<_> = report
            .found
            .iter()
            .map(|found| {
                let mut entry = describe(found);
                if let Some(installed) = ledger.for_dir(found.path.parent().unwrap_or(&found.path))
                {
                    entry["installed_from"] = json!(installed.source);
                    entry["commit"] = json!(installed.commit);
                    entry["reference"] = json!(installed.reference);
                }
                entry
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&all)?);
        return Ok(());
    }
    println!(
        "{} {}",
        style.dim("profile:"),
        style.cyan(cfg.profile_name())
    );
    let broken = report.broken().count();
    println!(
        "{} {} found, {} broken",
        style.dim("skills:"),
        report.found.len(),
        broken
    );
    if report.found.is_empty() {
        println!();
        println!("no skills. Looked in:");
        for root in &roots {
            println!("  {:<18} {}", root.source.label(), root.dir.display());
        }
        return Ok(());
    }
    println!();
    let name_width = report
        .found
        .iter()
        .map(|f| f.name.chars().count())
        .chain(std::iter::once(4))
        .max()
        .unwrap_or(4);
    let source_width = report
        .found
        .iter()
        .map(|f| origin(f).chars().count())
        .chain(std::iter::once(6))
        .max()
        .unwrap_or(6);
    println!(
        "{}",
        style.dim(&format!(
            "{:<name_width$}  {:<source_width$}  PATH",
            "NAME", "SOURCE"
        ))
    );
    for found in &report.found {
        let name = format!("{:<name_width$}", found.name);
        let name = if found.state.is_err() {
            style.red(&name)
        } else {
            name
        };
        println!(
            "{name}  {:<source_width$}  {}",
            origin(found),
            found.path.display()
        );
        if let Some(reason) = found.broken_reason() {
            println!("  {} {reason}", style.red("BROKEN:"));
        }
        for shadowed in &found.shadows {
            println!(
                "  {} {} ({})",
                style.dim("shadows:"),
                shadowed.path.display(),
                shadowed.source.label()
            );
        }
    }
    Ok(())
}

/// `state/installed.json`, or an empty ledger when this machine never installed anything.
fn ledger_of(cfg: &Config) -> Result<eclipse_core::skills_install::Ledger> {
    let path = cfg.state_dir(&process_env)?.join("installed.json");
    Ok(eclipse_core::skills_install::Ledger::load(&path)?)
}

fn ledger_path(cfg: &Config) -> Result<std::path::PathBuf> {
    Ok(cfg.state_dir(&process_env)?.join("installed.json"))
}

/// Where an installed skill goes: the profile's directory when a profile is in effect, else the
/// shared one — the same answer `skill_manage create` gives, so an installed skill and a written
/// one land in one place.
fn install_root(cfg: &Config) -> Result<std::path::PathBuf> {
    let (roots, _) = discover_for(cfg);
    let root = skills::user_root(&roots)
        .ok_or_else(|| anyhow::anyhow!("this install has no skills directory to write to"))?;
    std::fs::create_dir_all(&root.dir).ok();
    Ok(root.dir.clone())
}

/// `eclipse skills install <path|git:url@ref>`: copy, verify, and record.
pub fn install(
    cfg: &Config,
    style: &Style,
    source: String,
    name: Option<&str>,
    set: bool,
    as_json: bool,
) -> Result<()> {
    use eclipse_core::skills_install::{self, Kind, Origin, Pick};
    let origin = skills_install::parse_origin(&source)?;
    let pick = match (set, name) {
        (true, Some(_)) => {
            anyhow::bail!("`--set` installs what `skills.json` names; leave `--name` off")
        }
        (true, None) => Pick::Set,
        (false, Some(name)) => Pick::Named(name.to_string()),
        (false, None) => match origin {
            // A repository that is not one skill needs to say which one it is.
            Origin::Git { .. } => Pick::Root,
            Origin::Path(_) => Pick::Root,
        },
    };
    let dest = install_root(cfg)?;
    let ledger = ledger_path(cfg)?;
    let done = skills_install::install(&origin, pick, Kind::Skill, &dest, &ledger)?;
    if as_json {
        let out: Vec<_> = done
            .iter()
            .map(|d| {
                json!({
                    "name": d.entry.name,
                    "source": d.entry.source,
                    "reference": d.entry.reference,
                    "commit": d.entry.commit,
                    "dir": d.entry.dir,
                    "files": d.files.iter().map(|(rel, size)| json!({"path": rel, "bytes": size})).collect::<Vec<_>>(),
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&json!(out))?);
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
        if let Some(commit) = &d.entry.commit {
            println!("  {}", style.dim(&format!("commit {commit}")));
        }
    }
    Ok(())
}

/// `eclipse skills update [name|--all]`: re-fetch at the recorded ref, refuse a dirty target.
pub fn update(
    cfg: &Config,
    style: &Style,
    name: Option<&str>,
    all: bool,
    as_json: bool,
) -> Result<()> {
    use eclipse_core::skills_install::{self, Changed, Kind};
    let dest = install_root(cfg)?;
    let ledger = ledger_path(cfg)?;
    let recorded = skills_install::Ledger::load(&ledger)?;
    let names: Vec<String> = match (all, name) {
        // `#1286`: both CLIs write one ledger, so `--all` is the skills in it, not every entry —
        // a plugin updated as a skill is a failure the person cannot act on.
        (true, _) => recorded
            .installed
            .iter()
            .filter(|i| i.kind == Kind::Skill)
            .map(|i| i.name.clone())
            .collect(),
        (false, Some(name)) => vec![name.to_string()],
        (false, None) => anyhow::bail!("name a skill, or pass `--all`"),
    };
    if names.is_empty() {
        // `#2210`: `--json` is a contract even when there is nothing to update. A sentence here is
        // a parse failure at the other end; the empty answer is `[]`, the same shape the non-empty
        // path prints.
        if as_json {
            println!("[]");
        } else {
            println!("{}", style.dim("nothing installed by this command"));
        }
        return Ok(());
    }
    let mut results: Vec<(String, std::result::Result<Changed, String>)> = Vec::new();
    let mut failures = 0usize;
    for name in &names {
        match skills_install::update(Kind::Skill, name, &dest, &ledger) {
            Ok(changed) => results.push((name.clone(), Ok(changed))),
            Err(e) => {
                failures += 1;
                eprintln!("{} {name}: {e}", style.red("failed:"));
                // `#1297`: a failed update is not an unchanged one. Pushing `Changed::Same` here
                // made stdout say "unchanged" and `--json` say `{"changed": false}` for a skill
                // that was not updated at all.
                results.push((name.clone(), Err(e.to_string())));
            }
        }
    }
    if as_json {
        let out: Vec<_> = results
            .iter()
            .map(|(name, outcome)| outcome_json(name, outcome))
            .collect();
        println!("{}", serde_json::to_string_pretty(&json!(out))?);
        if failures > 0 {
            anyhow::bail!("{failures} skill(s) could not be updated");
        }
        return Ok(());
    }
    for (name, outcome) in &results {
        match outcome {
            Ok(Changed::Same) => println!(
                "{} {} {}",
                style.dim("unchanged"),
                name,
                style.dim("same as its source")
            ),
            Ok(Changed::Replaced {
                added,
                changed,
                removed,
            }) => {
                println!("{} {}", style.green("updated"), style.cyan(name));
                for rel in added {
                    println!("  {} {rel}", style.green("added"));
                }
                for rel in changed {
                    println!("  {} {rel}", style.yellow("changed"));
                }
                for rel in removed {
                    println!("  {} {rel}", style.red("removed"));
                }
            }
            // The failure is already on stderr, with its own sentence; stdout must not call it
            // "unchanged" as well (`#1297`).
            Err(_) => {}
        }
    }
    if failures > 0 {
        anyhow::bail!("{failures} skill(s) could not be updated");
    }
    Ok(())
}

/// One row of `skills update`'s answer, as JSON (`#1297`).
///
/// A failure is its own row — `failed` and the sentence it failed with — and never a
/// `"changed": false`, which says the skill was compared and found the same. A skill that was not
/// updated at all is not a skill that did not need updating.
fn outcome_json(
    name: &str,
    outcome: &std::result::Result<eclipse_core::skills_install::Changed, String>,
) -> serde_json::Value {
    use eclipse_core::skills_install::Changed;
    match outcome {
        Ok(Changed::Same) => json!({"name": name, "changed": false}),
        Ok(Changed::Replaced {
            added,
            changed,
            removed,
        }) => json!({
            "name": name,
            "changed": true,
            "added": added,
            "modified": changed,
            "removed": removed,
        }),
        Err(error) => json!({"name": name, "failed": true, "error": error}),
    }
}

/// `eclipse skills view <name>`: the frontmatter, the body and the files the skill ships.
pub fn view(cfg: &Config, style: &Style, name: &str) -> Result<()> {
    let (_, report) = discover_for(cfg);
    let Some(found) = report.get(name) else {
        let mut names: Vec<&str> = report.active().map(|(f, _)| f.name.as_str()).collect();
        names.sort_unstable();
        bail!(
            "no skill named {name:?}. Available: {}",
            if names.is_empty() {
                "none".to_string()
            } else {
                names.join(", ")
            }
        );
    };
    if let Some(reason) = found.broken_reason() {
        bail!(
            "skill {:?} is broken: {reason} ({})",
            found.name,
            found.path.display()
        );
    }
    let Some(skill) = found.skill() else {
        bail!("skill {:?} did not load", found.name);
    };
    let meta = &skill.meta;
    println!(
        "{} {}",
        style.bold(&meta.name),
        style.dim(&format!("({})", found.source.label()))
    );
    println!("{} {}", style.dim("path:"), found.path.display());
    if !meta.description.is_empty() {
        println!("{} {}", style.dim("description:"), meta.description);
    }
    if let Some(version) = &meta.version {
        println!("{} {version}", style.dim("version:"));
    }
    if !meta.tags.is_empty() {
        println!("{} {}", style.dim("tags:"), meta.tags.join(", "));
    }
    if !meta.requires.is_empty() {
        println!("{} {}", style.dim("requires:"), meta.requires.join(", "));
    }
    for shadowed in &found.shadows {
        println!(
            "{} {} ({})",
            style.dim("shadows:"),
            shadowed.path.display(),
            shadowed.source.label()
        );
    }
    println!();
    println!("{}", skill.body);
    let linked = skills::linked_files(&found.dir);
    if !linked.is_empty() {
        println!();
        println!("{}", style.dim("linked files:"));
        for file in linked {
            println!("  {file}");
        }
    }
    Ok(())
}

/// `eclipse skills validate`: fails when any skill is broken, and says which.
pub fn validate(cfg: &Config, style: &Style) -> Result<()> {
    let (_, report) = discover_for(cfg);
    let mut failures = 0;
    for found in report.broken() {
        failures += 1;
        println!(
            "{} {} ({}) {}: {}",
            style.red("broken:"),
            found.name,
            found.source.label(),
            found.path.display(),
            found.broken_reason().unwrap_or("unknown reason")
        );
    }
    for problem in &report.problems {
        failures += 1;
        println!("{} {problem}", style.red("unreadable:"));
    }
    if failures > 0 {
        bail!("{failures} problem(s) found in skills");
    }
    println!(
        "{} {} skill(s)",
        style.green("ok:"),
        report.active().count()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use eclipse_core::skills_install::Changed;

    /// `#1297`: a failed update used to be pushed as `Changed::Same`, so `--json` answered
    /// `{"changed": false}` for a skill that was not updated at all. The two shapes are different
    /// rows, so a caller waiting for an update cannot read a failure as "nothing to do".
    #[test]
    fn a_failed_update_is_a_failure_and_not_an_unchanged_skill() {
        let failed = outcome_json("x", &Err("git fetch failed".to_string()));
        assert_eq!(failed["name"], json!("x"));
        assert_eq!(failed["failed"], json!(true));
        assert_eq!(failed["error"], json!("git fetch failed"));
        assert!(
            failed.get("changed").is_none(),
            "a failure must not say `changed`: {failed}"
        );

        let same = outcome_json("y", &Ok(Changed::Same));
        assert_eq!(same["changed"], json!(false));
        assert!(same.get("failed").is_none(), "{same}");

        let replaced = outcome_json(
            "z",
            &Ok(Changed::Replaced {
                added: vec!["a.md".to_string()],
                changed: vec!["b.md".to_string()],
                removed: Vec::new(),
            }),
        );
        assert_eq!(replaced["changed"], json!(true));
        assert_eq!(replaced["added"], json!(["a.md"]));
    }
}
