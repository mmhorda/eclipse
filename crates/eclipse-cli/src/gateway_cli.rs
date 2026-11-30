//! `eclipse gateway`: the one long-lived process that keeps the whole thing running.
//!
//! The gateway is the dashboard — `eclipse-web` — with the API, the health readout and the
//! scheduled upgrade check inside it, all under one pid. The unit it installs is a **user**
//! unit in `~/.config/systemd/user`, the same shape `cron install-timer` uses: no root, no
//! system unit, no package. The unit itself runs `eclipse-web`; the CLI's `gateway run` is
//! the foreground spelling of the same thing.
//!
//! Deliberate stop is `eclipse gateway stop` (disable the unit, stop the service): a stop is
//! a fact about the user, not a failure, and a restart-on-failure unit must not fight it.

use crate::ui::Style;
use anyhow::{bail, Result};
use std::path::{Path, PathBuf};

pub const SERVICE_NAME: &str = "eclipse-gateway.service";

fn units_dir() -> Result<PathBuf> {
    let home = std::env::var("HOME").unwrap_or_else(|_| "".into());
    if home.is_empty() {
        bail!("HOME is not set");
    }
    Ok(PathBuf::from(home)
        .join(".config")
        .join("systemd")
        .join("user"))
}

/// The unit text. `Restart=always` is the point: a crash must not strand the dashboard.
/// `SuccessExitStatus` is not used — a deliberate stop is `systemctl stop`, which is not a
/// restart trigger.
fn unit_text(web_bin: &Path, docs: &Path) -> String {
    format!(
        "[Unit]\n\
         Description=Eclipse gateway — dashboard and API on one pid\n\
         Documentation=file:{}\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={}\n\
         Restart=always\n\
         RestartSec=5\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        docs.display(),
        web_bin.display()
    )
}

/// The `eclipse-web` binary the unit invokes: the sibling of the `eclipse` this process is.
/// Same install, same directory, same version — never a guess.
pub fn web_bin() -> Result<PathBuf> {
    let exe = std::env::current_exe()
        .map_err(|e| anyhow::anyhow!("cannot find this program to point the unit at: {e}"))?;
    let sibling = exe.with_file_name("eclipse-web");
    if sibling.is_file() {
        return Ok(sibling);
    }
    bail!(
        "no eclipse-web next to {}; the gateway needs the sibling binary that serves the dashboard",
        exe.display()
    )
}

/// `eclipse gateway run`'s target: the sibling `eclipse-web` binary.
///
/// `eclipse gateway run` execs it; never fall back to a guess.
/// `eclipse gateway install`: write the unit and enable it.
pub fn install(style: &Style) -> Result<()> {
    let _ = std::env::current_exe();
    let web = web_bin()?;
    let dir = units_dir()?;
    std::fs::create_dir_all(&dir)?;
    let home = std::env::var("HOME").unwrap_or_else(|_| "".into());
    let docs = PathBuf::from(&home)
        .join(".eclipse")
        .join("docs")
        .join("USER.md");
    let service_path = dir.join(SERVICE_NAME);
    std::fs::write(&service_path, unit_text(&web, &docs))?;
    println!("{} {}", style.green("wrote"), service_path.display());

    let ran = std::process::Command::new("systemctl")
        .args(["--user", "daemon-reload"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
        && std::process::Command::new("systemctl")
            .args(["--user", "enable", "--now", SERVICE_NAME])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
    if ran {
        println!("{} {}", style.green("enabled"), SERVICE_NAME);
        println!(
            "{}",
            style.dim(
                "  `systemctl --user status eclipse-gateway` shows one pid serving the dashboard and the API; \
                 `journalctl --user -u eclipse-gateway.service` shows the log"
            )
        );
        println!(
            "{}",
            style.dim(&format!(
                "  the unit runs `{}` — re-install after an upgrade with `eclipse gateway install`",
                web.display()
            ))
        );
        println!(
            "{}",
            style.dim(
                "  to run while you are logged out: loginctl enable-linger $USER (needs root)"
            )
        );
    } else {
        println!(
            "{}",
            style.yellow("systemctl did not take it; enable it by hand with:")
        );
        println!("  systemctl --user daemon-reload");
        println!("  systemctl --user enable --now {SERVICE_NAME}");
    }
    Ok(())
}

/// `eclipse gateway stop`: stop the service and disable it. A deliberate stop stays stopped.
pub fn stop(style: &Style) -> Result<()> {
    let _ = std::process::Command::new("systemctl")
        .args(["--user", "disable", "--now", SERVICE_NAME])
        .status();
    println!("{} {}", style.green("stopped and disabled"), SERVICE_NAME);
    Ok(())
}

/// `eclipse gateway uninstall`: stop, disable, remove the unit.
pub fn uninstall(style: &Style) -> Result<()> {
    stop(style)?;
    let path = units_dir()?.join(SERVICE_NAME);
    if path.exists() {
        std::fs::remove_file(&path)?;
        println!("{} {}", style.green("removed"), path.display());
    }
    let _ = std::process::Command::new("systemctl")
        .args(["--user", "daemon-reload"])
        .status();
    Ok(())
}

/// `eclipse gateway install --help`-style status line: is the service up?
pub fn status(style: &Style) -> Result<()> {
    let out = std::process::Command::new("systemctl")
        .args(["--user", "is-active", SERVICE_NAME])
        .output();
    match out {
        Ok(o) => {
            let stdout = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if o.status.success() && stdout == "active" {
                println!("{}", style.green("eclipse-gateway is up"));
                let _ = std::process::Command::new("systemctl")
                    .args([
                        "--user",
                        "status",
                        SERVICE_NAME,
                        "--no-pager",
                        "--lines",
                        "20",
                    ])
                    .status();
            } else {
                println!("{} {}", style.dim("eclipse-gateway:"), stdout);
            }
        }
        Err(e) => bail!("systemctl did not answer: {e}"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_unit_points_at_the_web_binary_and_restarts() {
        let path = Path::new("/usr/local/bin/eclipse-web");
        let docs = Path::new("/home/x/.eclipse/docs/USER.md");
        let text = unit_text(path, docs);
        assert!(text.contains("ExecStart=/usr/local/bin/eclipse-web"));
        assert!(text.contains("Restart=always"));
        assert!(text.contains("WantedBy=default.target"));
    }
}
