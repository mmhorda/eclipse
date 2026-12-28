//! The environment a child process gets.
//!
//! Eclipse itself holds the provider key — `ECLIPSE_API_KEY`, or whatever `api_key_env` names —
//! because it is the process that makes the request. A child is not the agent and has no use for
//! it. Inheriting the whole environment meant that one approved `shell` call, or one `printenv`
//! through `script` or `execute_code`, printed the key, and with network on the model could post
//! it somewhere (#842). `mcp`, `plugins` and the `!` prompt already cleared the environment and
//! handed back a named few, each carrying its own copy of the list; this is that list, once.
//!
//! It is an allowlist and not a denylist: a variable Eclipse grows later does not reach a child
//! until somebody adds it here on purpose.

use std::ffi::OsString;

/// What a child may inherit.
pub const KEPT: [&str; 12] = [
    // Programmes are found by it. Without `PATH` a child cannot run `ls`, so every other entry
    // here is moot.
    "PATH",
    // `~`, and every tool that writes a cache, a config or a history file wants it.
    "HOME", "USER", "LOGNAME",
    // The shell the person uses and the terminal they are in: a command that asks `TERM` should
    // get the real one rather than an empty string, which reads as "dumb" and turns colour off.
    "SHELL", "TERM",
    // Scratch space and locale. A missing `TMPDIR` sends temporary files to `/tmp` even when the
    // person moved it, and a missing `LANG` makes every message ASCII.
    "TMPDIR", "TMP", "LANG", "LC_ALL", "LC_CTYPE", "TZ",
];

/// A command whose environment can be cleared and set.
///
/// `std::process::Command` and `tokio::process::Command` both spawn children and share no trait,
/// and both are used for children here — the MCP server is `std`, everything else is `tokio`.
pub trait EnvSink {
    fn clear_env(&mut self);
    fn set_env(&mut self, key: &str, value: OsString);
}

impl EnvSink for std::process::Command {
    fn clear_env(&mut self) {
        self.env_clear();
    }
    fn set_env(&mut self, key: &str, value: OsString) {
        self.env(key, value);
    }
}

impl EnvSink for tokio::process::Command {
    fn clear_env(&mut self) {
        EnvSink::clear_env(self.as_std_mut());
    }
    fn set_env(&mut self, key: &str, value: OsString) {
        EnvSink::set_env(self.as_std_mut(), key, value);
    }
}

/// Whether a recipe that names `name` in its `env` list may have it.
///
/// `#2835`: a recipe is a file in the repository — `.eclipse/environment.json`, or a stored recipe
/// the run is held to — and `pass_env` used to copy any variable it named straight out of Eclipse's
/// own environment. That is the whole allowlist of `#842` undone by one line of project config: a
/// recipe naming `OPENAI_API_KEY` or `GITHUB_TOKEN` got the agent's own secret into the `verify`
/// child, and under `tools.shell = "ask"` the approval card never showed the name it was asking
/// for.
///
/// This is the deny that makes the allowlist hold: an Eclipse-owned name (`ECLIPSE_*`), or one
/// that is shaped like a credential (`*_KEY`, `*_TOKEN`, `*_SECRET`, `*_PASSWORD`, `*_PWD`), is not
/// handed over. A recipe that genuinely needs one of those says so out loud in `.env`, which the
/// command reads itself — the same answer `childenv` gives every other child.
pub fn recipe_may_inherit(name: &str) -> bool {
    const SHAPES: [&str; 6] = ["KEY", "TOKEN", "SECRET", "PASSWORD", "PASSWD", "PWD"];
    // `#842`'s own test says it this way: Eclipse's provider key, and everything shaped like one.
    if name.to_ascii_uppercase().starts_with("ECLIPSE_") {
        return false;
    }
    let upper = name.to_ascii_uppercase();
    !SHAPES.iter().any(|shape| upper.contains(shape))
}

/// Clear the environment and give the child back [`KEPT`] and nothing else.
///
/// Everything else a child needs — the scripts directory, the bridge socket, the workspace — is
/// named by the caller, because only the caller knows whether this child gets one. What must not
/// be left to the caller is the list of what is inherited: a second copy of it is a second place
/// to forget a key.
pub fn scrub<C: EnvSink + ?Sized>(cmd: &mut C) {
    scrub_with(cmd, crate::loginpath::path_floor);
}

/// The body of [`scrub`], with the `PATH` floor passed in so a test can hand it the `None` a merge
/// with no answer returns (#1148). Production always passes [`crate::loginpath::path_floor`].
fn scrub_with<C: EnvSink + ?Sized>(cmd: &mut C, floor: impl FnOnce() -> Option<OsString>) {
    cmd.clear_env();
    let floor = floor();
    for key in KEPT {
        // `#1109`: `PATH` is the one entry whose *value* is decided here rather than copied.
        // Inherited from this process it is whatever started Eclipse — under a systemd unit that
        // is the systemd default, so `~/.local/bin`, `~/.cargo/bin` and `~/.npm-global/bin` were
        // invisible to every child while being on the person's own `PATH`. The widened value comes
        // from [`crate::loginpath::path_floor`], which is also what `path_with` builds on, so the
        // three surfaces that run code (`shell`, `script`, `execute_code`) cannot disagree.
        //
        // `#1148`: a floor with no answer is not "no `PATH`". `clear_env` has already run, so the
        // old `if let Some(..)` left the child with no `PATH` variable at all and every command
        // came back "not found"; the inherited value is what this child had before the widening,
        // and it is still an answer.
        //
        // The allowlist is unchanged: this widens what `PATH` *contains*, not which variables a
        // child inherits, so `printenv` through a script still shows nothing of Eclipse's own.
        if key == "PATH" {
            if let Some(path) = floor.clone().or_else(|| std::env::var_os(key)) {
                cmd.set_env(key, path);
            }
            continue;
        }
        if let Ok(value) = std::env::var(key) {
            cmd.set_env(key, OsString::from(value));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `#842`: the list is the whole policy, so it is spelled out here as a check on the list
    /// rather than as a check on a caller. Anything Eclipse holds for itself — a key, a token, a
    /// mirror's password — must not appear.
    #[test]
    fn nothing_a_provider_key_could_live_in_is_inherited() {
        for key in KEPT {
            assert!(
                !key.contains("KEY") && !key.contains("TOKEN") && !key.contains("SECRET"),
                "`{key}` is inherited by every child"
            );
            assert!(
                !key.starts_with("ECLIPSE_"),
                "`{key}` is Eclipse's own and is named by the caller that needs it"
            );
        }
        assert!(KEPT.contains(&"PATH"), "a child that cannot find `ls`");
    }

    /// `#1148`: `clear_env()` runs first, so a floor that answers nothing used to leave the child
    /// with the `PATH` variable *absent* — every command "not found" rather than found on the
    /// service's own `PATH`. The inherited value is the fallback, and this reads it back off a real
    /// child.
    #[tokio::test]
    async fn a_child_whose_floor_answers_nothing_still_gets_the_inherited_path() {
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c").arg("printf %s \"$PATH\"");
        scrub_with(&mut cmd, || None);
        let out = cmd.output().await.unwrap();
        let inherited = std::env::var("PATH").unwrap_or_default();
        assert!(
            !inherited.is_empty(),
            "the test host has no PATH to fall back on"
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).to_string(),
            inherited,
            "the child got no PATH (or one of its own making) instead of the inherited one"
        );
    }

    /// `#1109`: the child's `PATH` is the widened floor, and it is the same value `shell`,
    /// `script` and `execute_code` build on — one function, so the three cannot drift.
    #[tokio::test]
    async fn a_child_searches_the_widened_path_not_the_service_one() {
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c").arg("printf %s \"$PATH\"");
        scrub(&mut cmd);
        let out = cmd.output().await.unwrap();
        let printed = String::from_utf8_lossy(&out.stdout).to_string();
        let floor = crate::loginpath::path_floor()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        assert_eq!(
            printed, floor,
            "the child gets the floor, not this process's PATH"
        );
    }

    /// The policy end to end, against a real child: what this process holds is not what the child
    /// starts with, and `env` is the command that would have said otherwise (#842).
    #[tokio::test]
    async fn a_child_started_after_a_scrub_cannot_print_what_the_parent_holds() {
        std::env::set_var("CHILDENV_TEST_SECRET", "leak-me");
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c").arg("env");
        scrub(&mut cmd);
        let out = cmd.output().await.unwrap();
        let printed = String::from_utf8_lossy(&out.stdout);
        assert!(
            !printed.contains("CHILDENV_TEST_SECRET") && !printed.contains("leak-me"),
            "the parent's environment reached the child: {printed}"
        );
        std::env::remove_var("CHILDENV_TEST_SECRET");
        // Not vacuous: the child did run and did have an environment of its own.
        assert!(printed.contains("PATH="), "{printed}");
    }
}
