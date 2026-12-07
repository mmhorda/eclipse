//! `eclipse checkpoints status | list | rollback | diff | prune`: the snapshots taken before the
//! agent edits a file (`#897`).
//!
//! The store these verbs read is the one the runtime writes, so a listing cannot describe
//! something the agent never took. They exist because a safety net whose only way back is a
//! command that is not there is not a safety net: `rollback` is the one a person reaches for at
//! 23:00 after the model has rewritten `config.toml`.

use crate::ui::Style;
use anyhow::{Context, Result};
use eclipse_core::checkpoints::Checkpoints;
use eclipse_core::config::{process_env, Config};
use eclipse_core::session::format_utc;
use serde_json::json;
use std::path::PathBuf;

/// The store this config points at. Built even when `enabled = false`: a person who turned the
/// net off may still want back what it caught, and reading a store is not taking a snapshot.
fn open(cfg: &Config) -> Result<Checkpoints> {
    let base = cfg
        .state_dir(&process_env)
        .context("no state directory: `$ECLIPSE_HOME` and `$HOME` are both unset")?
        .join("checkpoints");
    Ok(Checkpoints::new(
        &cfg.checkpoints,
        base,
        cfg.workspace_root(&process_env),
    ))
}

/// The project to act on: `--dir`, else the shell's own directory, which is the one a person
/// means when they type `eclipse checkpoints list` after a bad edit.
fn project(cfg: &Config, dir: Option<PathBuf>) -> PathBuf {
    let asked = dir
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| cfg.workspace_root(&process_env));
    // A snapshot is keyed by the marker root above the file that was touched, so a verb run from a
    // subdirectory has to resolve the same way — otherwise it reports an empty history for a
    // project that has one (#1004).
    eclipse_core::checkpoints::workdir_for(&asked).unwrap_or(asked)
}

fn human(mut n: u64) -> String {
    for unit in ["B", "KB", "MB", "GB"] {
        if n < 1024 || unit == "GB" {
            return if unit == "B" {
                format!("{n} B")
            } else {
                format!("{n:.1} {unit}")
            };
        }
        n /= 1024;
    }
    format!("{n} B")
}

/// `eclipse checkpoints` / `eclipse checkpoints status`.
pub fn status(cfg: &Config, style: &Style, as_json: bool) -> Result<()> {
    let cp = open(cfg)?;
    let projects = cp.projects();
    let bytes = cp.size_bytes();
    if as_json {
        let document = json!({
            "store": cp.store(),
            "bytes": bytes,
            "enabled": cfg.checkpoints.enabled,
            "projects": projects
                .iter()
                .map(|(dir, count)| json!({"dir": dir, "snapshots": count}))
                .collect::<Vec<_>>(),
        });
        println!("{}", serde_json::to_string_pretty(&document)?);
        return Ok(());
    }
    println!("{} {}", style.dim("store:"), cp.store().display());
    println!(
        "{} {} across {} project(s)",
        style.dim("size: "),
        human(bytes),
        projects.len()
    );
    if !cfg.checkpoints.enabled {
        println!(
            "{}",
            style.yellow(
                "checkpoints are off (`[checkpoints] enabled = false`): nothing new is being kept"
            )
        );
    }
    if projects.is_empty() {
        println!(
            "{}",
            style.dim("no snapshots yet — one is taken before the first edit")
        );
        return Ok(());
    }
    for (dir, count) in projects {
        println!("  {:<4} {}", style.cyan(&count.to_string()), dir.display());
    }
    println!(
        "{}",
        style.dim(
            "`eclipse checkpoints list` numbers the snapshots for one project; `--dir` picks it."
        )
    );
    Ok(())
}

/// `eclipse checkpoints list`.
pub fn list(cfg: &Config, style: &Style, dir: Option<PathBuf>, as_json: bool) -> Result<()> {
    let cp = open(cfg)?;
    let dir = project(cfg, dir);
    let entries = cp.list(&dir);
    if as_json {
        let rows: Vec<_> = entries
            .iter()
            .enumerate()
            .map(|(i, entry)| {
                json!({
                    "n": i + 1,
                    "hash": entry.hash,
                    "short": entry.short,
                    "taken_at": entry.taken_at,
                    "reason": entry.reason,
                    "skipped": entry.skipped,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({"dir": dir, "snapshots": rows}))?
        );
        return Ok(());
    }
    if entries.is_empty() {
        println!(
            "{}",
            style.dim(&format!(
                "no snapshots for {} — the net keeps them per project, and this one has none yet",
                dir.display()
            ))
        );
        return Ok(());
    }
    println!("{}", style.dim(&dir.display().to_string()));
    for (i, entry) in entries.iter().enumerate() {
        println!(
            "{:>3}  {}  {}  {}",
            i + 1,
            style.dim(&format_utc(entry.taken_at.max(0) as u64 * 1000)),
            style.cyan(&entry.short),
            entry.reason
        );
        if !entry.skipped.is_empty() {
            // A snapshot that left files out has to say so, or a rollback to it silently stops at
            // the files it has and the person concludes the tree is back.
            println!(
                "     {}",
                style.yellow(&format!(
                    "left out, over the size cap: {}",
                    entry.skipped.join(", ")
                ))
            );
        }
    }
    println!(
        "{}",
        style.dim("1 is the newest. `eclipse checkpoints diff N` shows what changed; `rollback N` puts it back.")
    );
    Ok(())
}

/// `eclipse checkpoints rollback`.
pub fn rollback(
    cfg: &Config,
    style: &Style,
    rev: &str,
    dir: Option<PathBuf>,
    all: bool,
    file: Option<String>,
    dry_run: bool,
) -> Result<()> {
    let cp = open(cfg)?;
    let dir = project(cfg, dir);
    let report = if dry_run {
        cp.restore_plan(&dir, rev, file.as_deref(), all)
    } else {
        cp.restore(&dir, rev, file.as_deref(), all)
    }
    .map_err(|why| anyhow::anyhow!(why))?;
    if report.restored.is_empty() && report.removed.is_empty() && report.skipped.is_empty() {
        println!(
            "{}",
            style.dim("nothing differed at that snapshot: the working tree already matches it")
        );
        return Ok(());
    }
    if report.unknown_provenance {
        // The one case where a hand edit looks exactly like the agent's own write: say so, and say
        // where the way back is.
        println!(
            "{}",
            style.yellow(
                "no record of what the agent wrote in this project (a session that only used \
                 shell, or a ledger a crash lost), so a hand edit here is indistinguishable from \
                 the agent's."
            )
        );
    }
    if !report.restored.is_empty() {
        println!(
            "{}",
            style.green(&restore_line(dry_run, report.restored.len(), rev, &dir))
        );
        for path in &report.restored {
            println!("  {path}");
        }
    }
    if !report.removed.is_empty() {
        // A deletion is not a restore: say which verb ran, and never fold the two lists together.
        println!(
            "{}",
            style.red(&delete_line(dry_run, report.removed.len(), rev, &dir))
        );
        for path in &report.removed {
            println!("  {path}");
        }
    }
    if !report.skipped.is_empty() {
        println!(
            "{} {} file(s) changed since the agent wrote them, so they were left alone:",
            style.yellow("skipped"),
            report.skipped.len()
        );
        for path in &report.skipped {
            println!("  {path}");
        }
        println!(
            "{}",
            style.dim(
                "`--all` restores those too, and deletes files the snapshot never held. \
                 Nothing here was a deletion: a safe rollback only puts files back."
            )
        );
    }
    if dry_run {
        println!(
            "{}",
            style.dim(
                "dry run: nothing was changed. Run the same command without --dry-run to apply it."
            )
        );
    } else {
        println!(
            "{}",
            style.dim(
                "the tree as it was before this rollback is saved as the newest snapshot (`rollback 1 --all` undoes it)."
            )
        );
    }
    Ok(())
}

/// `eclipse checkpoints diff`.
pub fn diff(
    cfg: &Config,
    style: &Style,
    rev: &str,
    dir: Option<PathBuf>,
    file: Option<String>,
) -> Result<()> {
    let cp = open(cfg)?;
    let dir = project(cfg, dir);
    let text = cp
        .diff(&dir, rev, file.as_deref())
        .map_err(|why| anyhow::anyhow!(why))?;
    if text.trim().is_empty() {
        println!(
            "{}",
            style.dim("no difference between that snapshot and the working tree")
        );
        return Ok(());
    }
    print!("{text}");
    Ok(())
}

/// `eclipse checkpoints prune`.
pub fn prune(cfg: &Config, style: &Style) -> Result<()> {
    let cp = open(cfg)?;
    let before = cp.size_bytes();
    let (dropped, problems) = cp.prune();
    let after = cp.size_bytes();
    for why in &problems {
        println!("{} {why}", style.yellow("could not prune:"));
    }
    if dropped == 0 {
        if problems.is_empty() {
            println!(
                "{}",
                style.dim("nothing to prune: the store is inside its caps")
            );
            return Ok(());
        }
        println!(
            "{}",
            style.dim("nothing was dropped: see the failures above")
        );
    } else {
        println!(
            "{} {dropped} snapshot(s); {} -> {}",
            style.green("dropped"),
            human(before),
            human(after)
        );
    }
    // A prune that removed nothing because every removal failed is not a store inside its caps:
    // from the exit status alone a script could not tell the two apart (`#1046`).
    if let Some(why) = prune_failure(dropped, &problems) {
        anyhow::bail!("{why}");
    }
    Ok(())
}

/// What a rollback says it did, in the tense of the run that did it (`#1047`). A dry run claims
/// no change happened, so it prints `would restore` — never `restored` over an untouched tree.
fn restore_line(dry_run: bool, files: usize, rev: &str, dir: &std::path::Path) -> String {
    if dry_run {
        format!(
            "would restore {files} file(s) from snapshot {rev} in {}",
            dir.display()
        )
    } else {
        format!(
            "restored {files} file(s) from snapshot {rev} in {}",
            dir.display()
        )
    }
}

/// The deletion half of the same rule, kept as its own sentence: a deletion is not a restore, and
/// gluing `would` onto the past tense produced "would delete 3 file(s) ... were deleted from".
fn delete_line(dry_run: bool, files: usize, rev: &str, dir: &std::path::Path) -> String {
    if dry_run {
        format!(
            "would delete {files} file(s) not in snapshot {rev} from {}:",
            dir.display()
        )
    } else {
        format!(
            "deleted {files} file(s) not in snapshot {rev} from {}:",
            dir.display()
        )
    }
}

/// The sentence `prune` exits with when it could not do its job, if it could not (`#1046`): a
/// store inside its caps drops nothing and succeeds, and a prune that dropped nothing because
/// every removal failed is a failure.
fn prune_failure(dropped: usize, problems: &[String]) -> Option<String> {
    if problems.is_empty() {
        return None;
    }
    Some(if dropped == 0 {
        format!("nothing was dropped: {} prune(s) failed", problems.len())
    } else {
        format!(
            "{dropped} snapshot(s) were dropped, but {} prune(s) failed",
            problems.len()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `#1047`: a dry run says `would` for both lists, and never a past tense over a tree it did
    /// not touch.
    #[test]
    fn a_dry_run_claims_nothing_happened() {
        let dir = std::path::Path::new("/tmp/ws");
        let restore = restore_line(true, 12, "abc1234", dir);
        let delete = delete_line(true, 3, "abc1234", dir);
        for line in [&restore, &delete] {
            assert!(line.starts_with("would "), "{line}");
            assert!(
                !line.contains("restored") && !line.contains("deleted"),
                "a past tense in a dry run: {line}"
            );
        }
        assert!(restore_line(false, 12, "abc1234", dir).starts_with("restored"));
        assert!(delete_line(false, 3, "abc1234", dir).starts_with("deleted"));
    }

    /// `#1046`: a store inside its caps is a success; a prune whose removals all failed is not.
    #[test]
    fn a_prune_that_could_not_prune_is_a_failure() {
        assert_eq!(prune_failure(0, &[]), None, "inside the caps is a success");
        let refused = prune_failure(0, &["snapshots/a: Permission denied".to_string()])
            .expect("nothing dropped, failures reported");
        assert!(refused.contains("nothing was dropped"), "{refused}");
        let partial = prune_failure(3, &["snapshots/b: Permission denied".to_string()])
            .expect("a failed removal is a failure even when others dropped");
        assert!(partial.contains("3 snapshot(s) were dropped"), "{partial}");
    }
}
