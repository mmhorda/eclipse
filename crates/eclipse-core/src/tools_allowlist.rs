//! Programs an allow rule may never name (`#2609`).
//!
//! `[tools] shell_allowlist` is documented as the way to constrain `shell` to a set of programs, so
//! the list is a promise about *which programs run*. Nothing used to stop the list itself from
//! naming an interpreter, and that turns a restriction into unrestricted code execution:
//! `shell_allowlist = ["python3"]` is "run arbitrary Python", because `python3 -c '…'` contains no
//! character in `SHELL_META` and the program *is* on the list.
//!
//! The property enforced here is narrow on purpose: **an allow rule with unconstrained flags must
//! not name a program whose flags are a command**. This module does not inspect arguments, and it
//! will not — `risk.rs` reasons out at length why this tree is not going to write a second bash,
//! and the danger classifier is deliberately a *word* classifier over the command text.
//!
//! The set is **code-owned and not configurable**. It is not a preference, and a setting to turn it
//! off would be the first thing turned off.
//!
//! Two places read this: [`Config::validate`](crate::config::Config::validate) refuses the file at
//! load, and [`crate::doctor`] reports the same verdict as a finding for an install that already
//! has such a list (a finding, not a panic, so an old config still opens).

/// Why a program may not be an allow rule — the reason printed in the refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// `sh`, `python`, `awk`, …: the program runs code the caller writes.
    Interpreter,
    /// `env`, `xargs`, `timeout`, `find`, `sudo`, …: it runs its arguments, or a flag's value, as
    /// a command.
    Launcher,
    /// `npm`, `pip`, `cargo`, …: it runs package scripts and hooks it did not author.
    PackageManager,
    /// `git`, `cmake`, …: it runs hooks or script files from the tree.
    RunsHooks,
    /// `docker`, `sort`, `wget`, …: a flag of it runs code chosen by the caller.
    FlagRunsCode,
    /// `rm`, `dd`, `systemctl`, …: it destroys without asking.
    Destructive,
}

impl Refusal {
    /// The sentence that goes with the entry, readable without a manual.
    pub fn why(self) -> &'static str {
        match self {
            Refusal::Interpreter => "an allow rule for an interpreter runs arbitrary code",
            Refusal::Launcher => "it runs its arguments, or a flag's value, as a command",
            Refusal::PackageManager => "it runs package scripts and hooks it did not author",
            Refusal::RunsHooks => "it runs hooks or script files from the tree",
            Refusal::FlagRunsCode => "a flag of it runs code chosen by the caller",
            Refusal::Destructive => "it destroys without asking",
        }
    }
}

/// The programs, grouped so the reason reads in the refusal. Each group is one row of
/// [`Refusal`]'s vocabulary; a program in two groups is refused for the first it matches.
const REFUSED: &[(&str, Refusal)] = &[
    // Interpreters and shells.
    ("sh", Refusal::Interpreter),
    ("bash", Refusal::Interpreter),
    ("zsh", Refusal::Interpreter),
    ("dash", Refusal::Interpreter),
    ("ksh", Refusal::Interpreter),
    ("fish", Refusal::Interpreter),
    ("csh", Refusal::Interpreter),
    ("tcsh", Refusal::Interpreter),
    ("ash", Refusal::Interpreter),
    ("mksh", Refusal::Interpreter),
    ("rbash", Refusal::Interpreter),
    ("pwsh", Refusal::Interpreter),
    ("powershell", Refusal::Interpreter),
    ("python", Refusal::Interpreter),
    ("pypy", Refusal::Interpreter),
    ("ipython", Refusal::Interpreter),
    ("perl", Refusal::Interpreter),
    ("ruby", Refusal::Interpreter),
    ("irb", Refusal::Interpreter),
    ("node", Refusal::Interpreter),
    ("deno", Refusal::Interpreter),
    ("bun", Refusal::Interpreter),
    ("php", Refusal::Interpreter),
    ("lua", Refusal::Interpreter),
    ("luajit", Refusal::Interpreter),
    ("rscript", Refusal::Interpreter),
    ("tclsh", Refusal::Interpreter),
    ("wish", Refusal::Interpreter),
    ("expect", Refusal::Interpreter),
    ("awk", Refusal::Interpreter),
    ("gawk", Refusal::Interpreter),
    ("mawk", Refusal::Interpreter),
    ("nawk", Refusal::Interpreter),
    ("sed", Refusal::Interpreter),
    ("jshell", Refusal::Interpreter),
    ("osascript", Refusal::Interpreter),
    // Launchers: run their arguments, or a flag's value, as a command.
    ("env", Refusal::Launcher),
    ("command", Refusal::Launcher),
    ("builtin", Refusal::Launcher),
    ("exec", Refusal::Launcher),
    ("eval", Refusal::Launcher),
    ("source", Refusal::Launcher),
    (".", Refusal::Launcher),
    ("nohup", Refusal::Launcher),
    ("timeout", Refusal::Launcher),
    ("nice", Refusal::Launcher),
    ("ionice", Refusal::Launcher),
    ("stdbuf", Refusal::Launcher),
    ("setsid", Refusal::Launcher),
    ("chroot", Refusal::Launcher),
    ("unshare", Refusal::Launcher),
    ("nsenter", Refusal::Launcher),
    ("systemd-run", Refusal::Launcher),
    ("su", Refusal::Launcher),
    ("sudo", Refusal::Launcher),
    ("doas", Refusal::Launcher),
    ("pkexec", Refusal::Launcher),
    ("runuser", Refusal::Launcher),
    ("setpriv", Refusal::Launcher),
    ("sg", Refusal::Launcher),
    ("watch", Refusal::Launcher),
    ("busybox", Refusal::Launcher),
    ("toybox", Refusal::Launcher),
    ("xargs", Refusal::Launcher),
    ("parallel", Refusal::Launcher),
    ("make", Refusal::Launcher),
    ("gmake", Refusal::Launcher),
    ("mapfile", Refusal::Launcher),
    ("trap", Refusal::Launcher),
    ("script", Refusal::Launcher),
    ("find", Refusal::Launcher),
    ("ssh", Refusal::Launcher),
    ("ssh-agent", Refusal::Launcher),
    ("sshpass", Refusal::Launcher),
    ("scp", Refusal::Launcher),
    ("sftp", Refusal::Launcher),
    ("rsync", Refusal::Launcher),
    ("socat", Refusal::Launcher),
    ("ncat", Refusal::Launcher),
    ("nc", Refusal::Launcher),
    ("netcat", Refusal::Launcher),
    ("flock", Refusal::Launcher),
    ("strace", Refusal::Launcher),
    ("ltrace", Refusal::Launcher),
    ("gdb", Refusal::Launcher),
    ("taskset", Refusal::Launcher),
    ("chrt", Refusal::Launcher),
    ("unbuffer", Refusal::Launcher),
    ("rlwrap", Refusal::Launcher),
    ("firejail", Refusal::Launcher),
    ("bwrap", Refusal::Launcher),
    ("proot", Refusal::Launcher),
    ("proxychains", Refusal::Launcher),
    ("torsocks", Refusal::Launcher),
    ("tar", Refusal::Launcher),
    ("zip", Refusal::Launcher),
    ("vim", Refusal::Launcher),
    ("vi", Refusal::Launcher),
    ("nvim", Refusal::Launcher),
    ("emacs", Refusal::Launcher),
    ("less", Refusal::Launcher),
    ("more", Refusal::Launcher),
    ("man", Refusal::Launcher),
    ("tmux", Refusal::Launcher),
    // Package managers and build tools: run package scripts and hooks.
    ("npm", Refusal::PackageManager),
    ("npx", Refusal::PackageManager),
    ("pnpm", Refusal::PackageManager),
    ("yarn", Refusal::PackageManager),
    ("bunx", Refusal::PackageManager),
    ("corepack", Refusal::PackageManager),
    ("pip", Refusal::PackageManager),
    ("pipx", Refusal::PackageManager),
    ("uv", Refusal::PackageManager),
    ("uvx", Refusal::PackageManager),
    ("poetry", Refusal::PackageManager),
    ("conda", Refusal::PackageManager),
    ("composer", Refusal::PackageManager),
    ("gem", Refusal::PackageManager),
    ("bundle", Refusal::PackageManager),
    ("bundler", Refusal::PackageManager),
    ("rake", Refusal::PackageManager),
    ("cargo", Refusal::PackageManager),
    ("go", Refusal::PackageManager),
    ("mvn", Refusal::PackageManager),
    ("gradle", Refusal::PackageManager),
    ("dotnet", Refusal::PackageManager),
    ("apt", Refusal::PackageManager),
    ("apt-get", Refusal::PackageManager),
    ("dpkg", Refusal::PackageManager),
    ("dnf", Refusal::PackageManager),
    ("yum", Refusal::PackageManager),
    ("rpm", Refusal::PackageManager),
    ("pacman", Refusal::PackageManager),
    ("apk", Refusal::PackageManager),
    ("brew", Refusal::PackageManager),
    ("snap", Refusal::PackageManager),
    ("flatpak", Refusal::PackageManager),
    // Version control and generators that run hooks or script files.
    ("git", Refusal::RunsHooks),
    ("cmake", Refusal::RunsHooks),
    ("ctest", Refusal::RunsHooks),
    ("cpack", Refusal::RunsHooks),
    // A flag of these runs code chosen by the caller.
    ("sqlite", Refusal::FlagRunsCode),
    ("sort", Refusal::FlagRunsCode),
    ("split", Refusal::FlagRunsCode),
    ("install", Refusal::FlagRunsCode),
    ("wget", Refusal::FlagRunsCode),
    ("ffuf", Refusal::FlagRunsCode),
    ("nmap", Refusal::FlagRunsCode),
    ("docker", Refusal::FlagRunsCode),
    ("docker-compose", Refusal::FlagRunsCode),
    ("podman", Refusal::FlagRunsCode),
    ("nerdctl", Refusal::FlagRunsCode),
    ("kubectl", Refusal::FlagRunsCode),
    ("helm", Refusal::FlagRunsCode),
    ("ansible", Refusal::FlagRunsCode),
    ("ansible-playbook", Refusal::FlagRunsCode),
    ("terraform", Refusal::FlagRunsCode),
    ("pulumi", Refusal::FlagRunsCode),
    ("vagrant", Refusal::FlagRunsCode),
    // Destructive.
    ("rm", Refusal::Destructive),
    ("dd", Refusal::Destructive),
    ("mkfs", Refusal::Destructive),
    ("mkswap", Refusal::Destructive),
    ("wipefs", Refusal::Destructive),
    ("fdisk", Refusal::Destructive),
    ("sfdisk", Refusal::Destructive),
    ("parted", Refusal::Destructive),
    ("shred", Refusal::Destructive),
    ("truncate", Refusal::Destructive),
    ("chmod", Refusal::Destructive),
    ("chown", Refusal::Destructive),
    ("kill", Refusal::Destructive),
    ("pkill", Refusal::Destructive),
    ("killall", Refusal::Destructive),
    ("systemctl", Refusal::Destructive),
    ("service", Refusal::Destructive),
    ("iptables", Refusal::Destructive),
    ("ip6tables", Refusal::Destructive),
    ("nft", Refusal::Destructive),
    ("ufw", Refusal::Destructive),
    ("mount", Refusal::Destructive),
    ("umount", Refusal::Destructive),
    ("swapoff", Refusal::Destructive),
    ("shutdown", Refusal::Destructive),
    ("reboot", Refusal::Destructive),
    ("poweroff", Refusal::Destructive),
    ("halt", Refusal::Destructive),
    ("init", Refusal::Destructive),
    ("telinit", Refusal::Destructive),
    ("crontab", Refusal::Destructive),
    ("insmod", Refusal::Destructive),
    ("rmmod", Refusal::Destructive),
    ("modprobe", Refusal::Destructive),
];

/// One entry of an allowlist that names a program an allow rule may not name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BadEntry {
    /// The entry **as written** in the config, so the refusal names what a person typed.
    pub entry: String,
    /// The normalised program it was recognised as (`python3.11` → `python`).
    pub program: String,
    pub refusal: Refusal,
}

impl BadEntry {
    /// The sentence a config that names this entry gets, at load and in `doctor` alike. The
    /// caller prefixes the key it is reporting (`tools.` in a load error), so one wording cannot
    /// drift into two.
    pub fn message(&self) -> String {
        format!(
            "shell_allowlist names `{}` (program `{}`): {} — remove it and use a narrower program",
            self.entry,
            self.program,
            self.refusal.why()
        )
    }
}

/// The normalised program name: the basename, lowercased, with a version suffix stripped, so
/// `python3.11` → `python`, `mkfs.ext4` → `mkfs`, `/usr/bin/env` → `env`.
///
/// This is how the rest of the tree identifies a program already — `risk.rs` does basename plus
/// lowercase for the danger classifier — and the point here is that an allowlist entry and the
/// program it will exec must normalise to the same word, or the refusal is a spelling contest.
pub fn normalise(name: &str) -> String {
    // `#2638`: a padded entry (`" python3"`, `"\tbash"`) escaped the load-time refusal, because
    // the refusal table is matched on this word and no row carries a space.
    let name = name.trim();
    // `#2799`: `'\\'` too. The `.exe` suffix below is stripped on the assumption this is a
    // Windows program — but a path split only on `'/'` kept `c:\python311\python` whole, so the
    // refusal table (which carries bare program names) could never match it.
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let lower = base.to_ascii_lowercase();
    // `python3.11` → `python3`, `mkfs.ext4` → `mkfs`, `python3` → `python`.
    let stem = match lower.split_once('.') {
        // A trailing `.exe` is a suffix, not a version: `python.exe` is `python`.
        Some((head, "exe")) => head.to_string(),
        Some((head, _)) if !head.is_empty() => head.to_string(),
        _ => lower.clone(),
    };
    // A trailing version number: `python3` → `python`, `php8` → `php`, but `gcc13` stays `gcc`.
    let trimmed = stem.trim_end_matches(|c: char| c.is_ascii_digit());
    if trimmed.is_empty() {
        stem
    } else {
        trimmed.to_string()
    }
}

/// The refusal for one allowlist entry, or `None` when the entry is allowed.
pub fn check_entry(entry: &str) -> Option<BadEntry> {
    let program = normalise(entry);
    if program.is_empty() {
        return None;
    }
    REFUSED
        .iter()
        .find(|(name, _)| *name == program)
        .map(|(name, refusal)| BadEntry {
            entry: entry.trim().to_string(),
            program: (*name).to_string(),
            refusal: *refusal,
        })
}

/// Every entry of an allowlist an allow rule may not name, in the order the config lists them.
pub fn check_list(allowlist: &[String]) -> Vec<BadEntry> {
    allowlist.iter().filter_map(|e| check_entry(e)).collect()
}

/// The entry a durable `Always` answer may record for one call, or the sentence saying why this
/// call cannot be remembered (`#2996`).
///
/// One rule for the approval card and for the config key, because the two have to agree about what
/// a durable grant *is*. The shape is the narrow one the issue asks for, never the wide one
/// `shell = "allow"` is:
///
/// - `shell` is remembered as `shell:<program>`, and only for a program **free of shell
///   metacharacters** — a command with `;` or `|` runs through `sh -c`, so a grant for its first
///   word would be a grant for the whole shell — **and** one [`check_entry`] accepts: an
///   interpreter, a launcher or a destroyer is refused with its own [`Refusal`]'s sentence, the
///   same reason the load-time rule gives `shell_allowlist`.
/// - `script` and `execute_code` refuse `Always` outright: what they run is a program the model
///   chose, so remembering it is the `shell_allowlist` hole under a new name.
/// - Every other tool is remembered by its own name.
///
/// `command` is the shell command text when the caller has it (`None` for every other tool).
///
/// Nothing here writes anything. Where a grant is stored and what reads it is the config key
/// `[tools] always_allow`, and a new key moves `CONFIG_VERSION` — so that key, its bump, its
/// `starter-vN.keys` fixture and a versioned CHANGELOG section all land in the **release commit**
/// together. This is the part the key will call, built and proved first.
pub fn always_entry(tool: &str, command: Option<&str>) -> Result<String, String> {
    match tool {
        "script" | "execute_code" => Err(format!(
            "`{tool}` cannot be allowed always: what it runs is a program the model chose, so a \
             grant that outlives the run would be a door with no lock on it — allow it once, or for \
             the session"
        )),
        "shell" => {
            let command = command.unwrap_or("");
            if crate::tools::has_shell_syntax(command) {
                return Err(
                    "this command cannot be allowed always: shell syntax is not remembered, only \
                     a single program"
                        .to_string(),
                );
            }
            let Some(program) = command.split_whitespace().next().filter(|p| !p.is_empty()) else {
                return Err("an empty command cannot be allowed always".to_string());
            };
            if let Some(bad) = check_entry(program) {
                return Err(format!(
                    "`{}` cannot be allowed always: {}",
                    bad.program,
                    bad.refusal.why()
                ));
            }
            Ok(format!("shell:{program}"))
        }
        other => Ok(other.to_string()),
    }
}

/// Whether a list of durable grants answers this call without asking (`#2996`).
///
/// The reader the release commit's `[tools] always_allow` feeds. Fail-closed twice over: a grant is
/// one program or one tool name and never a wildcard, and a `script`/`execute_code` grant — which
/// [`always_entry`] never writes, but a hand-edited file could — grants nothing at all.
pub fn always_grants(entries: &[String], tool: &str, command: Option<&str>) -> bool {
    if matches!(tool, "script" | "execute_code") {
        return false;
    }
    let command = command.unwrap_or("");
    entries
        .iter()
        .any(|entry| match entry.strip_prefix("shell:") {
            Some(program) => {
                // `#3146`: enforce `check_entry` here too so a hand-edited `[tools] always_allow`
                // naming an interpreter, launcher or destructive program cannot bypass the gate.
                tool == "shell"
                    && check_entry(program).is_none()
                    && !crate::tools::has_shell_syntax(command)
                    && command.split_whitespace().next() == Some(program)
            }
            // A bare `shell` entry is not a grant for the shell: it is the hole this exists to close.
            None => entry == tool && tool != "shell",
        })
}

/// The same verdict read straight out of a config file's text, without loading it.
///
/// This exists for the install that already carries such a list: [`check_list`] refuses the file
/// at load, so `doctor` and `config check` would report "does not load" and stop — a Problem with
/// a generic fix, which is the wrong sentence for this one. Reading the list out of the raw TOML
/// lets both name the entry and what to do about it while the file still refuses to open.
///
/// Tolerant by construction: a file that is not valid TOML at all answers empty here, because that
/// is a different finding and it is the loader's to make.
pub fn check_config_text(text: &str) -> Vec<BadEntry> {
    let parsed: toml::Value = match toml::from_str(text) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let entries = parsed
        .get("tools")
        .and_then(|t| t.get("shell_allowlist"))
        .and_then(|a| a.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    check_list(&entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `#2609`: `shell_allowlist = ["python3"]` was a promise of constraint that was "run arbitrary
    /// Python". Every group is represented here; mutating any one to empty takes its own line red.
    #[test]
    fn an_allow_rule_may_not_name_an_interpreter_launcher_or_destroyer() {
        // One per group, and the reason each carries is the group's own.
        for (entry, refusal) in [
            ("python3", Refusal::Interpreter),
            ("bash", Refusal::Interpreter),
            ("awk", Refusal::Interpreter),
            ("env", Refusal::Launcher),
            ("xargs", Refusal::Launcher),
            ("find", Refusal::Launcher),
            ("sudo", Refusal::Launcher),
            ("npm", Refusal::PackageManager),
            ("pip", Refusal::PackageManager),
            ("cargo", Refusal::PackageManager),
            ("git", Refusal::RunsHooks),
            ("cmake", Refusal::RunsHooks),
            ("docker", Refusal::FlagRunsCode),
            ("sort", Refusal::FlagRunsCode),
            ("wget", Refusal::FlagRunsCode),
            ("rm", Refusal::Destructive),
            ("systemctl", Refusal::Destructive),
        ] {
            let bad = check_entry(entry).unwrap_or_else(|| panic!("`{entry}` was allowed"));
            assert_eq!(bad.refusal, refusal, "{entry}");
            let msg = bad.message();
            assert!(
                msg.contains(entry) && msg.contains("remove it and use a narrower program"),
                "the refusal names the entry and says what to do: {msg}"
            );
        }
    }

    /// The normaliser is what makes the refusal un-gameable by a version suffix or a path.
    #[test]
    fn a_version_suffix_and_a_path_are_the_same_program() {
        assert_eq!(normalise("python3.11"), "python");
        assert_eq!(normalise("/usr/bin/env"), "env");
        assert_eq!(normalise("mkfs.ext4"), "mkfs");
        assert_eq!(normalise("PYTHON3"), "python");
        assert_eq!(normalise("python.exe"), "python");
        assert_eq!(normalise("bash"), "bash");
        // And each is refused under its normalised name, not only verbatim.
        for entry in ["python3.11", "/usr/bin/env", "mkfs.ext4"] {
            assert!(
                check_entry(entry).is_some(),
                "`{entry}` must be caught by the normaliser"
            );
        }
        assert_eq!(check_entry("python3.11").unwrap().program, "python");
        assert_eq!(check_entry("/usr/bin/env").unwrap().program, "env");
        assert_eq!(check_entry("mkfs.ext4").unwrap().program, "mkfs");
    }

    /// `#2799`: the normaliser strips a `.exe` suffix, so it was already treating a Windows path
    /// as a candidate — but it split only on `'/'`, which left `c:\python311\python` whole and
    /// the refusal table (bare program names) could never match it.
    #[test]
    fn a_windows_path_is_the_same_program_as_its_bare_name() {
        assert_eq!(normalise(r"C:\Python311\python.exe"), "python");
        assert_eq!(
            normalise(r"C:\Windows\System32\powershell.exe"),
            "powershell"
        );
        assert_eq!(normalise(r"python.exe"), "python");
        // And it is refused under its normalised name, not only verbatim.
        for entry in [
            r"C:\Python311\python.exe",
            r"C:\Windows\System32\powershell.exe",
        ] {
            assert!(
                check_entry(entry).is_some(),
                "`{entry}` must be caught by the normaliser"
            );
        }
    }

    /// The list is about programs whose *flags* are a command, not "this program is dangerous" —
    /// `git` is caught by the danger classifier elsewhere and the docs say so. But an ordinary
    /// program a person would actually allowlist stays allowed.
    #[test]
    fn an_ordinary_program_is_still_an_allow_rule() {
        for entry in [
            "echo",
            "ls",
            "cat",
            "rg",
            "jq",
            "sha256sum",
            "uptime",
            "date",
        ] {
            assert!(check_entry(entry).is_none(), "`{entry}` must stay legal");
        }
        // `git` is refused here for a different reason than "it is dangerous": it runs hooks.
        assert_eq!(check_entry("git").unwrap().refusal, Refusal::RunsHooks);
    }

    /// An empty list — the shipped default — has nothing to say.
    #[test]
    fn the_shipped_empty_list_is_clean() {
        assert!(check_list(&[]).is_empty());
        assert!(check_list(&["echo".into(), "ls".into()]).is_empty());
        let bad = check_list(&["echo".into(), "python3".into(), "sudo".into()]);
        assert_eq!(bad.len(), 2);
        assert_eq!(bad[0].entry, "python3");
        assert_eq!(bad[1].entry, "sudo");
    }

    /// An empty entry is not a program and is not worth a paragraph.
    #[test]
    fn an_empty_entry_is_not_a_refusal() {
        assert!(check_entry("").is_none());
        assert!(check_entry("   ").is_none());
        assert!(normalise("").is_empty());
    }

    /// `#2996`: `Always` on the approval card records one narrow entry and refuses the rest with a
    /// reason. The refusals are the point — a durable grant for `python3`, for a command with a
    /// shell in it, or for `script`/`execute_code` would be the hole the policy gate exists to
    /// close, under a new name.
    #[test]
    fn an_always_answer_records_one_program_and_refuses_the_widening_kinds() {
        // Every other tool is remembered by its own name.
        assert_eq!(always_entry("web_search", None).unwrap(), "web_search");
        assert_eq!(always_entry("patch", None).unwrap(), "patch");

        // `shell` is remembered as the program, never as the shell.
        assert_eq!(
            always_entry("shell", Some("date +%Y")).unwrap(),
            "shell:date",
            "a shell grant names the program and nothing else"
        );
        assert_eq!(
            always_entry("shell", Some("  jq -r .k")).unwrap(),
            "shell:jq"
        );

        // An interpreter, a launcher, a destroyer: refused, with the reason the load-time rule
        // gives `shell_allowlist`.
        for (command, program, refusal) in [
            ("python3 x.py", "python", Refusal::Interpreter),
            ("sh -c ls", "sh", Refusal::Interpreter),
            ("env FOO=1 ls", "env", Refusal::Launcher),
            ("rm -rf build", "rm", Refusal::Destructive),
        ] {
            let why = always_entry("shell", Some(command))
                .expect_err("an interpreter must not become a durable grant");
            assert!(why.contains(program), "{command}: {why}");
            assert!(why.contains(refusal.why()), "{command}: {why}");
        }

        // A command with shell syntax runs through `sh -c`, so a grant for its first word would be
        // a grant for the whole shell.
        for command in [
            "ls; rm -rf /",
            "echo ok | sh",
            "date && curl x",
            "echo $(id)",
        ] {
            let why =
                always_entry("shell", Some(command)).expect_err("shell syntax is not a program");
            assert!(why.contains("shell syntax"), "{command}: {why}");
        }
        assert!(
            always_entry("shell", Some("   ")).is_err(),
            "no program at all"
        );

        // `script` and `execute_code` refuse outright: what they run is the model's choice.
        for tool in ["script", "execute_code"] {
            let why = always_entry(tool, None).expect_err("not a durable grant");
            assert!(why.contains(tool), "{why}");
        }
    }

    /// `#2996`: what a grant answers, and the two things it must never answer.
    #[test]
    fn a_durable_grant_answers_one_program_and_never_the_whole_shell() {
        let grants = vec!["web_search".to_string(), "shell:date".to_string()];
        assert!(always_grants(&grants, "web_search", None));
        assert!(always_grants(&grants, "shell", Some("date +%Y")));
        assert!(
            !always_grants(&grants, "shell", Some("rm -rf build")),
            "a grant for `date` is not a grant for the shell"
        );
        assert!(
            !always_grants(&grants, "shell", Some("date; rm -rf build")),
            "and it does not stretch across shell syntax"
        );
        assert!(!always_grants(&grants, "fetch", None));

        // A hand-edited bare `shell` entry grants nothing: that is `shell = "allow"` written down.
        let hand_edited = vec!["shell".to_string(), "script".to_string()];
        assert!(!always_grants(&hand_edited, "shell", Some("date")));
        assert!(
            !always_grants(&hand_edited, "script", None),
            "`script` is refused on both sides, whatever a file says"
        );
        assert!(!always_grants(&[], "web_search", None));

        // `#3146`: a hand-edited `shell:<forbidden>` entry must still fail closed.
        let forbidden = vec![
            "shell:python3".to_string(),
            "shell:sh".to_string(),
            "shell:rm".to_string(),
            "shell:/usr/bin/python3".to_string(),
        ];
        assert!(!always_grants(&forbidden, "shell", Some("python3 -c 1")));
        assert!(!always_grants(&forbidden, "shell", Some("sh -c ls")));
        assert!(!always_grants(&forbidden, "shell", Some("rm -rf build")));
        assert!(!always_grants(
            &forbidden,
            "shell",
            Some("/usr/bin/python3 x.py")
        ));
    }
}
