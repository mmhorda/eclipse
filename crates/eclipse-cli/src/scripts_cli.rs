//! `eclipse scripts list | run | cat`: the scripts the agent has written, for the person who has
//! to trust them.
//!
//! These go through the same functions the `script` tool uses ([`tools_script::list_scripts`],
//! [`tools_script::resolve`], [`tools_script::command`]), so the listing cannot describe a script
//! the tool would not run and `run` applies the tool's refusals and gives the script the tool's
//! environment. The differences are the point of having a CLI: `run` hands the script this
//! terminal's stdio, so it works in a pipeline, and exits with the script's own exit code.
//!
//! `#3013`: `run` used to have no timeout, on the argument that the timeout exists to limit an
//! agent and a person can press Ctrl-C. That is true at a terminal and wrong for a cron job or an
//! editor macro, which is a caller this exists for — so the ceiling is `[tools] shell_timeout_secs`
//! now (the same one `script` uses), a shorter `--timeout N` is allowed, and the script's process
//! group is what gets stopped. A person can still Ctrl-C.

use crate::ui::Style;
use anyhow::{bail, Context, Result};
use eclipse_core::config::{process_env, Config};
use eclipse_core::tools_script::{self, ScriptInfo};
use serde_json::json;
use std::io::{Read, Write};
use std::time::{Duration, Instant};

/// The exit code for a script that was refused, as a shell uses it for "found, but cannot be
/// executed": distinct from anything a script is likely to return on purpose.
const REFUSED: i32 = 126;

/// The exit code for a script stopped by the timeout, which is what `timeout(1)` returns for the
/// same event (`#3013`).
const TIMED_OUT: i32 = 124;

/// How long a stopped script has to exit on SIGTERM before the group is killed outright.
const GRACE: Duration = Duration::from_secs(2);

/// The most `cat` will read. A script is a short text file; this is a bound on a file the agent
/// wrote, not a limit anyone should meet.
const MAX_CAT_BYTES: u64 = 1024 * 1024;

fn describe(info: &ScriptInfo) -> serde_json::Value {
    json!({
        "name": info.name,
        "description": info.description,
        "path": info.path,
        "executable": info.executable,
        "escapes": info.escapes,
    })
}

/// `eclipse scripts list`: the directory, then each script's name, description and path.
pub fn list(cfg: &Config, style: &Style, as_json: bool) -> Result<()> {
    let dir = scripts_dir(cfg)?;
    let listing = tools_script::list_scripts(&dir).map_err(anyhow::Error::msg)?;
    if listing.omitted > 0 {
        eprintln!(
            "{} {} more scripts are not shown",
            style.yellow("warning:"),
            listing.omitted
        );
    }
    if as_json {
        let all: Vec<_> = listing.scripts.iter().map(describe).collect();
        println!("{}", serde_json::to_string_pretty(&all)?);
        return Ok(());
    }
    println!("{} {}", style.dim("scripts directory:"), dir.display());
    if listing.scripts.is_empty() {
        println!();
        if listing.exists {
            println!("no scripts: the directory is empty");
        } else {
            println!("no scripts: the directory does not exist yet");
        }
        return Ok(());
    }
    println!(
        "{} {}",
        style.dim("scripts:"),
        listing.scripts.len() + listing.omitted
    );
    println!();
    let width = listing
        .scripts
        .iter()
        .map(|s| s.name.chars().count())
        .chain(std::iter::once(4))
        .max()
        .unwrap_or(4);
    println!(
        "{}",
        style.dim(&format!("{:<width$}  {:<40}  PATH", "NAME", "DESCRIPTION"))
    );
    for info in &listing.scripts {
        let description = info.description.as_deref().unwrap_or("");
        let name = format!("{:<width$}", info.name);
        let name = if info.executable && !info.escapes {
            name
        } else {
            style.red(&name)
        };
        println!(
            "{name}  {:<40}  {}",
            truncate(description, 40),
            info.path.display()
        );
        if info.escapes {
            println!(
                "  {} a symlink that leaves the directory; it will not be run",
                style.red("REFUSED:")
            );
        } else if !info.executable {
            println!(
                "  {} not executable; `chmod +x` it before it can be run",
                style.red("NOTE:")
            );
        }
    }
    Ok(())
}

/// `eclipse scripts run <name> [args...]`: the exit code to exit with.
///
/// A refusal is reported on stderr and is [`REFUSED`], not `1`, so a pipeline can tell "the
/// script said no" from "eclipse would not run it".
///
/// `#3013`: this used to have no timeout at all, on the argument that a person can press Ctrl-C.
/// That is true at a terminal and false for the caller this exists to serve — a cron job, an
/// editor macro, a pipeline — where a script that hangs hangs the caller. The ceiling is
/// `[tools] shell_timeout_secs` (the same one `script` uses, so the two never disagree), or a
/// shorter `--timeout N`, and it stops the script's **process group**, not just the one pid.
pub fn run(cfg: &Config, name: &str, args: &[String], timeout_secs: Option<u64>) -> Result<i32> {
    let dir = scripts_dir(cfg)?;
    let script = match tools_script::resolve(&dir, name) {
        Ok(path) => path,
        Err(why) => {
            eprintln!("script {name:?} refused: {why}");
            return Ok(REFUSED);
        }
    };
    let ceiling = Duration::from_secs(cfg.tools.shell_timeout_secs);
    let timeout = match timeout_secs {
        None => ceiling,
        Some(secs) => Duration::from_secs(secs).min(ceiling),
    };
    let code = run_with_timeout(&dir, &script, args, name, timeout)?;
    Ok(code)
}

/// A pty-free wrapper: start the script in a process group of its own and stop that group when the
/// clock runs out, so a grandchild cannot outlive it.
///
/// The group is stopped with SIGTERM, then SIGKILL after the grace, then the child is reaped. On
/// timeout the answer is `124`, which is what `timeout(1)` returns for the same event — a distinct
/// code so a caller can tell "it hung" from "it exited non-zero on its own".
#[cfg(unix)]
fn run_with_timeout(
    dir: &std::path::Path,
    script: &std::path::Path,
    args: &[String],
    name: &str,
    timeout: Duration,
) -> Result<i32> {
    use std::os::unix::process::CommandExt;
    let mut cmd = tools_script::command(dir, script, args);
    // The script's own group: a shell script that starts a server, or a build that spawns a
    // compiler, is a tree, and killing only the pid leaves the rest holding this terminal's stdout.
    cmd.process_group(0);
    let mut child = cmd
        .spawn()
        .map_err(|e| anyhow::anyhow!(tools_script::start_error(&e)))
        .with_context(|| format!("script {name:?}"))?;
    let pgid = child.id();
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait()? {
            Some(status) => return Ok(exit_code(status)),
            None => {
                if Instant::now() >= deadline {
                    eprintln!(
                        "script {name:?} timed out after {}s; its process group was stopped \
                         (raise `[tools] shell_timeout_secs` or pass `--timeout N`)",
                        timeout.as_secs()
                    );
                    stop_group(pgid);
                    // Reap it, so the wait above is not the thing that decides the exit code.
                    let _ = child.wait();
                    return Ok(TIMED_OUT);
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

#[cfg(not(unix))]
fn run_with_timeout(
    dir: &std::path::Path,
    script: &std::path::Path,
    args: &[String],
    name: &str,
    timeout: Duration,
) -> Result<i32> {
    // `#3189`: enforce the timeout ceiling on non-Unix platforms too instead of ignoring it.
    let mut child = tools_script::command(dir, script, args)
        .spawn()
        .map_err(|e| anyhow::anyhow!(tools_script::start_error(&e)))
        .with_context(|| format!("script {name:?}"))?;
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child
            .try_wait()
            .with_context(|| format!("waiting on script {name:?}"))?
        {
            Some(status) => return Ok(exit_code(status)),
            None => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Ok(TIMED_OUT);
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

/// SIGTERM to the group, a short grace, then SIGKILL — the same two-step the tool's own timeout
/// uses, so a script that traps SIGTERM gets its chance to exit cleanly.
#[cfg(unix)]
fn stop_group(pgid: u32) {
    let Ok(pgid) = libc::pid_t::try_from(pgid) else {
        return;
    };
    // SAFETY: a negative pid signals the process group; the group exists because we started it and
    // have not reaped its leader yet.
    unsafe {
        libc::kill(-pgid, libc::SIGTERM);
    }
    let grace = Instant::now() + GRACE;
    while Instant::now() < grace {
        // `kill(-pgid, 0)` answers whether anything is left in the group.
        let alive = unsafe { libc::kill(-pgid, 0) } == 0;
        if !alive {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    unsafe {
        libc::kill(-pgid, libc::SIGKILL);
    }
}

/// The code to exit with for `status`: the script's own, or `128 + n` when a signal ended it,
/// which is what a shell reports.
fn exit_code(status: std::process::ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return 128 + signal;
        }
    }
    1
}

/// `eclipse scripts cat <name>`: the file as it is, shebang included. It need not be executable
/// to be read, and is read up to [`MAX_CAT_BYTES`].
pub fn cat(cfg: &Config, name: &str) -> Result<()> {
    let dir = scripts_dir(cfg)?;
    let path = match tools_script::locate_file(&dir, name) {
        Ok(path) => path,
        Err(why) => bail!("script {name:?} refused: {why}"),
    };
    let mut bytes = Vec::new();
    std::fs::File::open(&path)
        .with_context(|| path.display().to_string())?
        .take(MAX_CAT_BYTES + 1)
        .read_to_end(&mut bytes)
        .with_context(|| path.display().to_string())?;
    let cut = bytes.len() as u64 > MAX_CAT_BYTES;
    bytes.truncate(MAX_CAT_BYTES as usize);
    std::io::stdout().write_all(&bytes)?;
    if cut {
        eprintln!("[truncated: only the first {MAX_CAT_BYTES} bytes are shown]");
    }
    Ok(())
}

fn scripts_dir(cfg: &Config) -> Result<std::path::PathBuf> {
    match cfg.scripts_dir(&process_env) {
        Some(dir) => Ok(dir),
        None => bail!("cannot work out the scripts directory: no config directory (set HOME or XDG_CONFIG_HOME)"),
    }
}

fn truncate(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_string();
    }
    let kept: String = text.chars().take(width.saturating_sub(3)).collect();
    format!("{kept}...")
}
