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
use std::time::Duration;

pub const SERVICE_NAME: &str = "eclipse-gateway.service";

/// Where the unit file is, for a home: `~/.config/systemd/user/eclipse-gateway.service`.
///
/// The one place the name and the shape are written down, so `install`, `start` and `/gateway`
/// cannot look in three different places.
pub(crate) fn unit_path(home: &Path) -> PathBuf {
    home.join(".config")
        .join("systemd")
        .join("user")
        .join(SERVICE_NAME)
}

/// Where a user unit lives: `~/.config/systemd/user`. `pub(crate)` because `/gateway` reads the
/// file the install wrote, and asking this module for the path is what keeps the two in step.
pub(crate) fn units_dir() -> Result<PathBuf> {
    let home = std::env::var("HOME").unwrap_or_else(|_| "".into());
    if home.is_empty() {
        bail!("HOME is not set");
    }
    Ok(unit_path(Path::new(&home))
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from(&home)))
}

/// The unit text. `Restart=always` is the point: a crash must not strand the dashboard.
/// `SuccessExitStatus` is not used — a deliberate stop is `systemctl stop`, which is not a
/// restart trigger.
///
/// The profile and the config path ride in `Environment=`, not in `ExecStart`: the gateway reads
/// both from the environment already (`ECLIPSE_PROFILE`, `ECLIPSE_CONFIG`), and a systemd value
/// quoted as one string survives a path with a space, which an unquoted argv does not.
fn unit_text(gateway_bin: &Path, docs: &Path, env: &[(String, String)]) -> String {
    let environment: String = env
        .iter()
        .map(|(key, value)| format!("Environment=\"{key}={}\"\n", systemd_escaped(value)))
        .collect();
    format!(
        "[Unit]\n\
         Description=Eclipse gateway — dashboard and API on one pid\n\
         Documentation=file:{}\n\
         \n\
         [Service]\n\
         Type=simple\n\
         {environment}ExecStart={}\n\
         Restart=always\n\
         RestartSec=5\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        docs.display(),
        systemd_word(gateway_bin)
    )
}

/// The `ECLIPSE_*` settings the gateway has to be given to serve the profile that was named.
///
/// `--profile` and `--config` are the same two settings spelled as flags, and a user unit inherits
/// nothing from the shell that installed it — so an install that drops them serves whatever the
/// default happens to be, under the name of a profile the person thinks they installed. A relative
/// config path is made absolute here, because the unit's working directory is not this one.
fn service_env(profile: Option<&str>, config: Option<&Path>) -> Vec<(String, String)> {
    let mut env = Vec::new();
    if let Some(profile) = profile {
        env.push(("ECLIPSE_PROFILE".to_string(), profile.to_string()));
    }
    if let Some(config) = config {
        let absolute = if config.is_absolute() {
            config.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(config))
                .unwrap_or_else(|_| config.to_path_buf())
        };
        env.push(("ECLIPSE_CONFIG".to_string(), absolute.display().to_string()));
    }
    env
}

/// The `eclipse-gateway` binary the unit invokes: the sibling of the `eclipse` this process is.
/// Same install, same directory, same version — never a guess.
pub fn web_bin() -> Result<PathBuf> {
    let exe = std::env::current_exe()
        .map_err(|e| anyhow::anyhow!("cannot find this program to point the unit at: {e}"))?;
    let sibling = exe.with_file_name("eclipse-gateway");
    if sibling.is_file() {
        return Ok(sibling);
    }
    bail!(
        "no eclipse-gateway next to {}; re-run install.sh so the install has the gateway binary",
        exe.display()
    )
}

/// `eclipse gateway run`: the foreground spelling of what the unit does, in this terminal.
///
/// The same `ECLIPSE_*` the unit carries are set here, so "run it now" and "install it" serve the
/// same profile — that is the promise the two spellings make to each other.
pub fn run(profile: Option<&str>, config: Option<&Path>) -> Result<()> {
    let bin = web_bin()?;
    let mut command = std::process::Command::new(&bin);
    for (key, value) in service_env(profile, config) {
        command.env(key, value);
    }
    use std::os::unix::process::CommandExt;
    // `exec` replaces this process when it works; it returns only when it could not.
    let err = command.exec();
    bail!("could not start {}: {err}", bin.display())
}

/// `eclipse gateway install`: write the unit and enable it.
pub fn install(style: &Style, profile: Option<&str>, config: Option<&Path>) -> Result<()> {
    let gateway = web_bin()?;
    let dir = units_dir()?;
    std::fs::create_dir_all(&dir)?;
    let home = std::env::var("HOME").unwrap_or_else(|_| "".into());
    let docs = PathBuf::from(&home)
        .join(".eclipse")
        .join("docs")
        .join("USER.md");
    let service_path = dir.join(SERVICE_NAME);
    let env = service_env(profile, config);
    // Beside itself and renamed over, like the cron units (`cron_cli::write_units`): systemd's
    // `daemon-reload` reads this path, and a write that truncates it in place gives it a window
    // with a half-written unit — the `#877` failure mode (`#2069`).
    eclipse_core::atomic::write_file_atomically(&service_path, &unit_text(&gateway, &docs, &env))?;
    println!("{} {}", style.green("wrote"), service_path.display());
    // Named, because this is what the unit will serve — an install that quietly served the default
    // profile was the whole defect.
    for (key, value) in &env {
        println!("{} {key}={value}", style.dim("  pinned"));
    }

    // `enable --now` on a unit that is already active is a no-op: systemd has nothing to start, so
    // the process that keeps serving is the one launched from the *previous* unit and the previous
    // binary, while this command reports the freshly written unit as up (`#603`).
    let was_active = is_active();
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
        if was_active {
            // The unit changed, so the process has to. Only when it was already running: an
            // inactive unit was just started by `enable --now`, and restarting that is a bounce
            // nobody asked for.
            let restarted = std::process::Command::new("systemctl")
                .args(["--user", "restart", SERVICE_NAME])
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if !restarted {
                bail!(
                    "the unit was rewritten and enabled, but the running gateway could not be \
                     restarted, so it is still serving the old one; by hand:\n  \
                     systemctl --user restart {SERVICE_NAME}\n  \
                     journalctl --user -u {SERVICE_NAME} --no-pager -n 30"
                );
            }
            println!("{} {}", style.green("restarted"), SERVICE_NAME);
            println!(
                "{}",
                style.dim("  the unit changed, so the running process was replaced by this build")
            );
        } else {
            println!("{} {}", style.green("enabled"), SERVICE_NAME);
        }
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
                gateway.display()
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
        // The unit file is on disk but nothing runs it: a half-install. Printing that and exiting 0
        // told a provisioning script everything was fine.
        bail!(
            "the unit is written to {} but systemctl did not enable it — run the two commands above",
            service_path.display()
        );
    }
    Ok(())
}

/// Where the unit file is, when it is installed. Callers that have to decide *before* printing a
/// plan (an upgrade that would restart it, a status that explains which command is missing) ask
/// this rather than re-deriving the path from the environment.
pub fn installed_unit() -> Option<PathBuf> {
    let dir = units_dir().ok()?;
    let path = dir.join(SERVICE_NAME);
    path.exists().then_some(path)
}

/// Which of the unit's pinned variables this process should take, as `(key, value)` pairs.
///
/// Split out of [`apply_unit_environment`] so the rule can be asserted without a test mutating the
/// environment of the whole test binary: the unit's value is adopted only when this process was
/// not already told a different one.
fn unit_environment_pins(
    unit_text: &str,
    current: impl Fn(&str) -> Option<String>,
) -> Vec<(String, String)> {
    let (profile, config) = crate::gateway_view::unit_env(unit_text);
    let pinned = [
        ("ECLIPSE_PROFILE", profile),
        ("ECLIPSE_CONFIG", config.map(|p| p.display().to_string())),
    ];
    let mut out = Vec::new();
    for (key, value) in pinned {
        let Some(value) = value else { continue };
        if current(key).is_some() {
            continue;
        }
        out.push((key.to_string(), value));
    }
    out
}

/// `#2654`: apply the environment the installed unit pins to this process.
///
/// `eclipse gateway install --profile work` writes `Environment="ECLIPSE_PROFILE=work"` into the
/// unit; a `restart` run from a shell that did not repeat the flag then loaded the *default*
/// config and reported the default store's session count and shape. A user unit inherits nothing
/// from the shell that wrote it, so the unit file is the only record of what is served. A caller
/// who did set the variable themselves keeps it — the unit is the fallback, not an override.
fn apply_unit_environment(service_path: &Path) {
    let Ok(text) = std::fs::read_to_string(service_path) else {
        return;
    };
    for (key, value) in unit_environment_pins(&text, eclipse_core::config::process_env) {
        std::env::set_var(key, value);
    }
}

/// `eclipse gateway restart`: restart the unit, and touch nothing about whether it is enabled.
///
/// Not stop-then-start. `stop` is `disable --now`, so composing restart out of those two verbs
/// would disable the gateway on the way past and leave the next boot without one.
pub fn restart(style: &Style) -> Result<()> {
    let service_path = units_dir()?.join(SERVICE_NAME);
    if !service_path.exists() {
        bail!(
            "no unit at {} — `eclipse gateway install` writes one and enables it",
            service_path.display()
        );
    }
    // `systemctl restart` on a stopped unit starts it. That is not what "restart" means when
    // someone stopped the gateway on purpose, so the verb says which of the two it did.
    let was_active = is_active();
    // `#2409`: the restart line reports the real config shape on disk (not this binary's
    // constant) and the number of sessions that survive. The stale-lock sweep happens on the
    // gateway's own startup after this restart.
    //
    // `#2654`: the unit may have been installed with `--profile` or `--config`, which became
    // `Environment=ECLIPSE_PROFILE=…` / `ECLIPSE_CONFIG=…` lines. A restart that loads the default
    // config counts the wrong store and reports the wrong shape; read the unit's own environment
    // first (and pass it to this process, so `Config::load` sees the same profile the gateway does).
    apply_unit_environment(&service_path);
    let cfg = eclipse_core::config::Config::load(None).ok();
    let (sessions_dir, sessions) = match &cfg {
        Some(cfg) => match cfg.sessions_dir(&eclipse_core::config::process_env) {
            Ok(dir) => {
                let count = session_count(&dir);
                (Some(dir), count)
            }
            Err(_) => (None, Ok(Vec::new())),
        },
        None => (None, Ok(Vec::new())),
    };
    let shape = eclipse_core::maintenance::config_shape(&eclipse_core::config::process_env)
        .unwrap_or(eclipse_core::config::CONFIG_VERSION);
    let turns = sessions_dir
        .as_deref()
        .map(|d| eclipse_core::session::held_locks(d).len())
        .unwrap_or(0);
    // `#1613`: a `/restart` asked from a chat gets one line back when the gateway is up, and this
    // is where it is left — before the restart, because the process that comes up reads it on its
    // way in. A person typing this by hand leaves no verb in the environment and gets nothing.
    let facts = eclipse_core::maintenance::Facts {
        from: env!("CARGO_PKG_VERSION").to_string(),
        from_shape: shape,
        to_shape: shape,
        turns,
        started: eclipse_core::maintenance::now(),
    };
    let _ = eclipse_core::maintenance::note_before_restart_with(
        &eclipse_core::config::process_env,
        env!("CARGO_PKG_VERSION"),
        eclipse_core::maintenance::now(),
        &facts,
    );
    let took_it = std::process::Command::new("systemctl")
        .args(["--user", "restart", SERVICE_NAME])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !took_it {
        bail!(
            "systemctl could not restart {SERVICE_NAME}; it may still be running the old binary — \
             `journalctl --user -u {SERVICE_NAME} --no-pager -n 30` says why"
        );
    }
    match wait_active(Duration::from_secs(10)) {
        Some(ms) => {
            let verb = if was_active { "restarted" } else { "started" };
            println!(
                "{} {} (active after {ms} ms)",
                style.green(verb),
                SERVICE_NAME
            );
            // `#2409`: the same facts the chat's back line carries, in one line on stdout.
            let turn_word = if turns == 1 { "turn" } else { "turns" };
            // `#2831`: a store that cannot be read is said out loud, not reported as zero — the
            // answer "0 sessions intact" beside sessions that exist on disk is the one that sends
            // a person looking for lost work instead of at the store (`#789`).
            let intact = match &sessions {
                Ok(rows) => {
                    let n = rows.len();
                    let word = if n == 1 { "" } else { "s" };
                    format!("{n} session{word} intact")
                }
                Err(e) => format!("sessions unreadable: {e}"),
            };
            let health = match gateway_pid() {
                Some(pid) => format!("gateway active (pid {pid})"),
                None => "gateway active".to_string(),
            };
            println!(
                "  {turns} live {turn_word} dropped, {intact}, \
                 config unchanged ({shape}), {health}"
            );
            Ok(())
        }
        None => bail!(
            "{SERVICE_NAME} was restarted but is not active after 10s — \
             `journalctl --user -u {SERVICE_NAME} --no-pager -n 30` says why"
        ),
    }
}

/// The sessions the restarted gateway will find in `dir` (`#2831`).
///
/// `SessionStore::new` creates and migrates the database on open, so a read path that is only
/// reporting must not call it when nothing is there (`#2068`) — and an `unwrap_or(0)` turned a
/// locked or corrupt store into "0 sessions intact" beside sessions that exist on disk, which is
/// the one answer that sends a person looking for lost work instead of at the store (`#789`).
/// So: count only when the store exists, and hand the error back rather than a zero.
fn session_count(dir: &Path) -> Result<Vec<String>, String> {
    if !eclipse_core::session::db_path(dir).exists() {
        return Ok(Vec::new());
    }
    eclipse_core::session::SessionStore::new(dir.to_path_buf())
        .list()
        .map(|rows| rows.into_iter().map(|r| r.id).collect())
        .map_err(|e| e.to_string())
}

/// The gateway unit's main pid, read from systemd (`#2409`).
fn gateway_pid() -> Option<u32> {
    let out = std::process::Command::new("systemctl")
        .args(["--user", "show", "-p", "MainPID", "--value", SERVICE_NAME])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let pid: u32 = String::from_utf8_lossy(&out.stdout).trim().parse().ok()?;
    (pid > 0).then_some(pid)
}

/// `systemctl --user is-active` answering `active`, for callers that already have a [`Runner`].
pub(crate) fn is_active_text(stdout: &str) -> bool {
    stdout.trim() == "active"
}

/// `eclipse gateway stop`: stop the service and disable it. A deliberate stop stays stopped.
pub fn stop(style: &Style) -> Result<()> {
    let took_it = std::process::Command::new("systemctl")
        .args(["--user", "disable", "--now", SERVICE_NAME])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !took_it {
        // The exit status was ignored here, so a failed stop printed a green "stopped and disabled"
        // over a gateway that was still running and still reachable.
        bail!(
            "systemctl could not stop {SERVICE_NAME}; it may still be running — \
             `eclipse gateway status` and `journalctl --user -u {SERVICE_NAME}` say what happened"
        );
    }
    println!("{} {}", style.green("stopped and disabled"), SERVICE_NAME);
    // `disable --now` is a one-way door: `systemctl start` brings it back for this boot only, and
    // the unit is still disabled. The line that says how to undo what just happened costs nothing
    // and is the whole reason the `start` verb exists.
    println!(
        "{}",
        style.dim("  to bring it back, and keep it coming back: eclipse gateway start")
    );
    Ok(())
}

/// `eclipse gateway start`: enable the service and start it — the exact inverse of `stop`.
///
/// `stop` is `disable --now`, so a bare `systemctl --user start` afterwards comes back for the
/// current boot and is gone after the next reboot. This is the verb that restores both halves,
/// which is what makes the pair symmetrical instead of a one-way door.
///
/// The unit file is *not* rewritten here. Re-installing is a different decision — it takes the
/// `--profile`/`--config` the user has to choose — so a missing unit is a refusal that names
/// `install`, not an implicit install.
pub fn start(style: &Style) -> Result<()> {
    let service_path = units_dir()?.join(SERVICE_NAME);
    if !service_path.exists() {
        bail!(
            "no unit at {} — `eclipse gateway install` writes one and enables it",
            service_path.display()
        );
    }
    // Already running is not a failure. A start that exits non-zero because the thing was up is
    // a bug a script would trip over.
    if is_active() {
        // Up is not the same as enabled. An active unit that was never enabled looks fine until the
        // machine restarts and then nothing is there, so "nothing to do" was only ever true with
        // both halves. No `--now` on the enable: the process is already running, and bouncing it
        // here would drop in-flight requests for no gain (`#603`).
        if is_enabled() == Some(true) {
            println!(
                "{} {}",
                style.green("already up; nothing to do"),
                SERVICE_NAME
            );
            return Ok(());
        }
        let enabled = std::process::Command::new("systemctl")
            .args(["--user", "enable", SERVICE_NAME])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !enabled {
            bail!(
                "{SERVICE_NAME} is running but not enabled, so it would not survive a reboot, and \
                 systemctl would not enable it; by hand:\n  \
                 systemctl --user enable {SERVICE_NAME}"
            );
        }
        println!(
            "{} {}",
            style.green("already up; enabled it so it survives a reboot"),
            SERVICE_NAME
        );
        return Ok(());
    }
    let took_it = std::process::Command::new("systemctl")
        .args(["--user", "enable", "--now", SERVICE_NAME])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !took_it {
        bail!(
            "systemctl could not enable {SERVICE_NAME}; by hand:\n  \
             systemctl --user enable --now {SERVICE_NAME}\n  \
             journalctl --user -u {SERVICE_NAME} --no-pager -n 30"
        );
    }
    // Enabled is not started: systemd returning success means it accepted the job, not that the
    // process came up. Watch the unit settle rather than reporting a green over a crash loop.
    match wait_active(Duration::from_secs(10)) {
        Some(ms) => {
            println!(
                "{} {} (active after {ms} ms)",
                style.green("started and enabled"),
                SERVICE_NAME
            );
            println!(
                "{}",
                style.dim("  status: eclipse gateway status   ·   down: eclipse gateway stop")
            );
            Ok(())
        }
        None => bail!(
            "{SERVICE_NAME} was enabled but is not active after 10s — \
             `journalctl --user -u {SERVICE_NAME} --no-pager -n 30` says why"
        ),
    }
}

/// `systemctl --user is-active` answering `active`.
fn is_active() -> bool {
    std::process::Command::new("systemctl")
        .args(["--user", "is-active", SERVICE_NAME])
        .output()
        .map(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "active")
        .unwrap_or(false)
}

/// `systemctl --user is-enabled` answering `enabled`, `disabled`, `masked` or `static`.
///
/// Anything else — an empty stdout because the user bus did not answer, an error sentence systemctl
/// put here instead of on stderr — is `None`, which `status` prints as `enablement unknown`. Calling
/// that `disabled` named a state nobody had observed (`#2282`).
fn is_enabled() -> Option<bool> {
    let out = std::process::Command::new("systemctl")
        .args(["--user", "is-enabled", SERVICE_NAME])
        .output()
        .ok()?;
    enablement(&String::from_utf8_lossy(&out.stdout))
}

/// The word `is-enabled` printed, as the two answers it can give about this unit.
fn enablement(stdout: &str) -> Option<bool> {
    match stdout.trim() {
        "enabled" => Some(true),
        "disabled" | "masked" | "static" => Some(false),
        _ => None,
    }
}

/// Poll `is-active` until it reports up or `budget` runs out, returning how long it took.
fn wait_active(budget: Duration) -> Option<u128> {
    let started = std::time::Instant::now();
    loop {
        if is_active() {
            return Some(started.elapsed().as_millis());
        }
        if started.elapsed() >= budget {
            return None;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// `eclipse gateway uninstall`: stop, disable, remove the unit.
pub fn uninstall(style: &Style) -> Result<()> {
    // Stopping first is the intent, but refusing to remove the unit because systemctl is
    // unavailable leaves the files behind and fixes nothing. Remove them, then report the stop.
    let stopped = stop(style);
    let path = units_dir()?.join(SERVICE_NAME);
    if path.exists() {
        std::fs::remove_file(&path)?;
        println!("{} {}", style.green("removed"), path.display());
    }
    let _ = std::process::Command::new("systemctl")
        .args(["--user", "daemon-reload"])
        .status();
    // The unit is gone, so it cannot come back on its own — but a process may still be running, and
    // a green exit would hide it.
    stopped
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
                // The unit's own answer first, in systemctl's word: that is the line a script or
                // a reader greps for. Then what it means, because `is-active` alone cannot tell
                // the two ways a gateway can be down apart — and they need different commands.
                println!("{} {}", style.dim("eclipse-gateway:"), stdout);
                let installed = units_dir()
                    .map(|d| d.join(SERVICE_NAME).exists())
                    .unwrap_or(false);
                if !installed {
                    println!(
                        "{}",
                        style.dim("  not installed — `eclipse gateway install` writes the unit")
                    );
                } else {
                    let enabled = match is_enabled() {
                        Some(true) => "enabled",
                        Some(false) => "disabled",
                        None => "enablement unknown",
                    };
                    println!(
                        "{}",
                        style.dim(&format!(
                            "  installed, unit is {enabled} — `eclipse gateway start` brings it back"
                        ))
                    );
                }
                // A status subcommand exists so a script can branch on it: `is-active` answering
                // `inactive`/`failed` (exit 3/4) is a real answer, not a success. `doctor` and
                // `cron run` already propagate their failure — this one printed and exited 0.
                std::process::exit(1);
            }
        }
        Err(e) => bail!("systemctl did not answer: {e}"),
    }
    Ok(())
}

/// A path as one systemd word.
///
/// systemd splits `ExecStart` on whitespace, so an install under `~/My Apps/eclipse` produced a unit
/// that failed 203/EXEC — and `Restart=always` turned that into a crash loop instead of one clear
/// failure. Quoting is systemd's own: the whole word in double quotes, with `"` and `\` escaped.
pub(crate) fn systemd_word(path: &std::path::Path) -> String {
    format!("\"{}\"", systemd_escaped(&path.display().to_string()))
}

/// The inside of a systemd double-quoted word: `"` and `\` escaped, because that is how systemd
/// reads them back. Shared with the unit's `Environment=` values (#789): a config path with a
/// quote in it produced `Environment="ECLIPSE_CONFIG=/odd/pa"th.toml"`, one broken quoted string
/// that systemd either refuses or truncates.
fn systemd_escaped(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        if c == '"' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_unit_points_at_the_gateway_binary_and_restarts() {
        let path = Path::new("/usr/local/bin/eclipse-gateway");
        let docs = Path::new("/home/x/.eclipse/docs/USER.md");
        let text = unit_text(path, docs, &[]);
        assert!(
            text.contains("ExecStart=\"/usr/local/bin/eclipse-gateway\""),
            "{text}"
        );
        assert!(text.contains("Restart=always"));
        assert!(text.contains("WantedBy=default.target"));
        // A plain install pins nothing: the gateway then reads the configured default.
        assert!(!text.contains("Environment="), "{text}");
    }

    /// The profile named on the command line is the profile the unit serves. A user unit inherits
    /// nothing from the shell that wrote it, so dropping the flag installed the default under
    /// another name.
    #[test]
    fn the_unit_carries_the_profile_and_the_config_it_was_installed_for() {
        let path = Path::new("/usr/local/bin/eclipse-gateway");
        let docs = Path::new("/home/x/.eclipse/docs/USER.md");
        let env = service_env(Some("work"), Some(Path::new("/srv/eclipse/work.toml")));
        let text = unit_text(path, docs, &env);
        assert!(
            text.contains("Environment=\"ECLIPSE_PROFILE=work\"\n"),
            "{text}"
        );
        assert!(
            text.contains("Environment=\"ECLIPSE_CONFIG=/srv/eclipse/work.toml\"\n"),
            "{text}"
        );
        // In the environment, not the argv: `ExecStart` stays the bare binary, as the test above
        // pins, and a value with a space needs no quoting of its own.
        assert!(
            text.contains("ExecStart=\"/usr/local/bin/eclipse-gateway\"\n"),
            "{text}"
        );
    }

    /// systemd splits `ExecStart` on whitespace, so an install under a path with a space produced a
    /// unit that failed 203/EXEC — and `Restart=always` turned that into a crash loop. The path is
    /// one quoted word now, and a quote or backslash inside it is escaped the way systemd expects.
    #[test]
    fn a_path_with_spaces_or_quotes_survives_as_one_word() {
        let spaced = Path::new("/home/ann/My Apps/eclipse/bin/eclipse-gateway");
        let docs = Path::new("/home/ann/My Apps/eclipse/docs/USER.md");
        let text = unit_text(spaced, docs, &[]);
        assert!(
            text.contains("ExecStart=\"/home/ann/My Apps/eclipse/bin/eclipse-gateway\""),
            "the path is one quoted word: {text}"
        );

        let odd = Path::new("/tmp/we\"ird\\dir/eclipse-gateway");
        assert_eq!(
            systemd_word(odd),
            "\"/tmp/we\\\"ird\\\\dir/eclipse-gateway\""
        );
        // A plain path gains nothing but the quotes.
        assert_eq!(
            systemd_word(Path::new("/usr/local/bin/x")),
            "\"/usr/local/bin/x\""
        );
    }

    /// A profile on its own is a complete claim; the config keeps whatever the loader picks.
    #[test]
    fn a_profile_alone_pins_only_the_profile() {
        let env = service_env(Some("work"), None);
        assert_eq!(
            env,
            vec![("ECLIPSE_PROFILE".to_string(), "work".to_string())]
        );
    }

    /// The unit's working directory is not this one, so a relative `--config` has to be resolved
    /// before it is written down — otherwise the unit reads a different file, or none.
    #[test]
    fn a_relative_config_path_is_made_absolute() {
        let env = service_env(None, Some(Path::new("conf/eclipse.toml")));
        assert_eq!(env.len(), 1);
        assert_eq!(env[0].0, "ECLIPSE_CONFIG");
        let written = Path::new(&env[0].1);
        assert!(written.is_absolute(), "{}", env[0].1);
        assert!(written.ends_with("conf/eclipse.toml"), "{}", env[0].1);
    }

    /// #789: `Environment=` is one quoted systemd value, exactly like `ExecStart`, so a config path
    /// holding a `"` or a `\` has to be escaped inside it. Unescaped, the unit carries a string
    /// systemd reads as two — and the service starts on the wrong config path or none.
    #[test]
    fn an_env_value_with_a_quote_or_a_backslash_is_escaped() {
        let path = Path::new("/usr/local/bin/eclipse-gateway");
        let docs = Path::new("/home/x/.eclipse/docs/USER.md");
        let env = vec![(
            "ECLIPSE_CONFIG".to_string(),
            "/tmp/pa\"th\\dir/work.toml".to_string(),
        )];
        let text = unit_text(path, docs, &env);
        assert!(
            text.contains("Environment=\"ECLIPSE_CONFIG=/tmp/pa\\\"th\\\\dir/work.toml\"\n"),
            "the value is one quoted word: {text}"
        );
        assert_eq!(systemd_escaped("a\"b\\c"), "a\\\"b\\\\c");
        // And a plain value gains nothing but its place in the quotes.
        assert_eq!(
            systemd_escaped("/srv/eclipse/work.toml"),
            "/srv/eclipse/work.toml"
        );
    }

    /// `#2654`: `eclipse gateway restart` loads the environment the installed unit pins.
    ///
    /// `install --profile work` writes `Environment="ECLIPSE_PROFILE=work"` into the unit, and a
    /// `restart` run from a shell that did not repeat the flag loaded the *default* config and
    /// reported the default store's session count and shape.
    #[test]
    fn the_units_environment_is_applied_unless_this_process_already_states_one() {
        let text = unit_text(
            Path::new("/usr/local/bin/eclipse-gateway"),
            Path::new("/home/x/.eclipse/docs/USER.md"),
            &service_env(Some("work"), Some(Path::new("/srv/eclipse/work.toml"))),
        );

        // Nothing set here: the unit's own pin is what the loader will read.
        let pins = unit_environment_pins(&text, |_| None);
        assert_eq!(
            pins,
            vec![
                ("ECLIPSE_PROFILE".to_string(), "work".to_string()),
                (
                    "ECLIPSE_CONFIG".to_string(),
                    "/srv/eclipse/work.toml".to_string()
                ),
            ],
            "the unit is the only record of what the gateway serves"
        );

        // A caller who set the variable themselves keeps it: the unit is the fallback, not an
        // override — `ECLIPSE_PROFILE=lab eclipse gateway restart` still counts lab's store.
        let stated = |key: &str| match key {
            "ECLIPSE_PROFILE" => Some("lab".to_string()),
            _ => None,
        };
        assert_eq!(
            unit_environment_pins(&text, stated),
            vec![(
                "ECLIPSE_CONFIG".to_string(),
                "/srv/eclipse/work.toml".to_string()
            )],
            "only the variable this process did not state comes from the unit"
        );

        // A plain install pins nothing at all, so nothing is applied.
        let plain = unit_text(
            Path::new("/usr/local/bin/eclipse-gateway"),
            Path::new("/home/x/.eclipse/docs/USER.md"),
            &[],
        );
        assert!(unit_environment_pins(&plain, |_| None).is_empty());
    }

    /// `#2282`: `is-enabled` on a machine where systemctl exists but the user bus does not prints
    /// nothing and exits non-zero. Read as `disabled`, that sent a person to `enable` a unit whose
    /// enablement was never observed; the word has to be systemd's own before it is an answer.
    #[test]
    fn an_is_enabled_answer_that_is_not_a_word_is_unknown_not_disabled() {
        assert_eq!(enablement("enabled\n"), Some(true));
        assert_eq!(enablement("disabled\n"), Some(false));
        assert_eq!(enablement("masked\n"), Some(false));
        assert_eq!(enablement("static\n"), Some(false));
        // Empty stdout, and the error sentence some systemctl builds print here rather than on
        // stderr: neither is a state this verb can report.
        assert_eq!(enablement(""), None);
        assert_eq!(enablement("  \n"), None);
        assert_eq!(
            enablement("Failed to connect to bus: No such file or directory"),
            None
        );
    }

    /// `#2831`: `gateway restart` reported `0 sessions intact` for a store that could not be read,
    /// and opened the store at all when none existed — the `#789` shape (an error printed as a
    /// zero) on the `#2068` one (a read path that writes). A store that is there and unreadable is
    /// named as unreadable; a directory with no store yet is read as no sessions, not created.
    #[test]
    fn a_restart_reports_an_unreadable_store_instead_of_zero_sessions() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("sessions");
        std::fs::create_dir_all(&dir).unwrap();

        // No database: no sessions, and none conjured — the count is a read.
        let counted = session_count(&dir).expect("a directory with no store is not an error");
        assert!(counted.is_empty());
        assert!(
            !eclipse_core::session::db_path(&dir).exists(),
            "counting the sessions created the store"
        );

        // A file where the database goes, with bytes that are not a database: named as unreadable,
        // never as zero.
        std::fs::write(eclipse_core::session::db_path(&dir), b"not a database").unwrap();
        let err = session_count(&dir).expect_err("a corrupt store is an error, not a count");
        assert!(!err.is_empty(), "the error says why");
        assert!(
            !err.contains("0 sessions"),
            "the failure must not read as zero sessions: {err}"
        );
    }
}
