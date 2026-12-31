//! Which commands are dangerous enough to stop and ask about, and which are not.
//!
//! A prompt costs a person a decision, so the decision has to be worth their attention. Asking
//! before every `ls` teaches them to press `y` without reading, which is worse than not asking at
//! all: the one prompt that matters then arrives in a stream of noise. So the default is inverted
//! from what it was — a command runs unless it can destroy something — and this module is the one
//! place that decides what "destroy something" means.
//!
//! It is a *word* classifier over the command text, not a shell parser. A parser would be more
//! precise and would also be a second implementation of bash to get wrong. The cost of a false
//! positive here is one unnecessary question; the cost of a false negative is a deleted
//! directory. Everything named below is something a re-run cannot undo.
//!
//! What it deliberately does not cover: a plain redirect (`echo x > /etc/foo`), because judging
//! where a redirect points means parsing it, and `[tools] shell_isolate = "fs"` is the real answer
//! to writing outside the workspace. Nor `cargo`, `npm` or `git status`: building and inspecting
//! are what an agent does all day, and gating them would drown the prompts that matter.

/// Why this command is dangerous, in the words the approval prompt shows. `None` means "run it".
///
/// The reason is shown, not just a boolean: "destructive" with no noun tells a person nothing
/// about where to look, and putting the risk in front of them is the whole point of the prompt.
pub fn danger(command: &str) -> Option<&'static str> {
    let lower = command.to_lowercase();

    // Whole-command shapes first: these are dangerous in ways no single program name captures,
    // and several are dangerous precisely *because* the program looks ordinary.
    let shapes: &[(&str, &str)] = &[
        ("> /dev/sd", "writes straight to a block device"),
        (">/dev/sd", "writes straight to a block device"),
        ("> /dev/nvme", "writes straight to a block device"),
        (">/dev/nvme", "writes straight to a block device"),
        ("of=/dev/", "writes straight to a device"),
        (":(){", "a fork bomb"),
        ("chmod -r 777 /", "makes the whole filesystem writable"),
        ("chmod -r 777 ~", "makes the home directory writable"),
        ("chown -r", "changes ownership of a whole tree"),
        ("git reset --hard", "discards uncommitted work"),
        ("git clean -f", "deletes untracked files"),
        ("git clean -x", "deletes untracked files"),
        ("git clean -d", "deletes untracked files"),
        ("git push --force", "rewrites published history"),
        ("git push -f", "rewrites published history"),
        ("git checkout -- .", "discards uncommitted work"),
        ("curl | sh", "runs whatever the server sends"),
        ("curl|sh", "runs whatever the server sends"),
        ("curl | bash", "runs whatever the server sends"),
        ("wget | sh", "runs whatever the server sends"),
        ("wget | bash", "runs whatever the server sends"),
        ("| sh", "pipes text into a shell"),
        ("| bash", "pipes text into a shell"),
        ("| sudo", "pipes text into a privileged shell"),
        ("rm -rf /", "deletes the filesystem"),
        ("rm -fr /", "deletes the filesystem"),
        ("rm -rf ~", "deletes the home directory"),
        ("rm -rf *", "deletes everything here"),
        ("find / -delete", "deletes whatever it finds"),
        ("find / -exec rm", "deletes whatever it finds"),
        ("docker rm", "removes containers"),
        ("docker rmi", "removes images"),
        ("docker prune", "removes containers and images"),
        // The real spellings: `docker system prune` does not contain `docker prune`.
        (
            "docker system prune",
            "removes every stopped container and unused image",
        ),
        ("docker image prune", "removes images"),
        ("docker volume prune", "removes volumes and their data"),
        ("docker builder prune", "removes the build cache"),
        ("docker stop", "stops containers"),
        ("docker kill", "stops containers"),
        ("systemctl stop", "stops a system service"),
        ("systemctl start", "starts a system service"),
        ("systemctl restart", "restarts a system service"),
        ("systemctl enable", "makes a service start with the machine"),
        (
            "systemctl disable",
            "stops a service starting with the machine",
        ),
        ("systemctl mask", "makes a service impossible to start"),
        ("systemctl daemon-reload", "reloads every unit"),
        ("systemctl isolate", "switches the whole machine's target"),
        ("systemctl reboot", "reboots the machine"),
        ("systemctl poweroff", "powers the machine off"),
        ("kubectl delete", "deletes cluster resources"),
        ("oc delete", "deletes cluster resources"),
    ];
    for (shape, why) in shapes {
        if lower.contains(shape) {
            return Some(why);
        }
    }

    // `#372`: `git push origin +main` forces that refspec with a `+`, which is `-f` spelled another
    // way; the shapes above match flags, so this form slipped through while `--force-with-lease` did not.
    if let Some(why) = forced_refspec(&lower) {
        return Some(why);
    }

    // `#3089`: `-delete` and `--delete` are `find`'s and `rsync`'s own flags, and a `find`/`rsync`
    // shape without the program in it matched `gh pr merge … --delete-branch`.
    if let Some(why) = delete_flag(&lower) {
        return Some(why);
    }

    // Then the programs themselves. A pipeline runs every segment, so `cat x | dd of=y` counts:
    // each segment's first word is checked, not just the command's first word.
    //
    // The original text, not `lower`: a wrapper's flags are case-sensitive — `xargs -I` takes a
    // value and `-i` does not — and folding the case before the wrapper table is read made the two
    // spellings one, which is how `env -i rm` lost its program (#1056). Only the extracted name is
    // normalised, in `programs_into`.
    for word in programs(command) {
        if let Some(why) = program_danger(&word) {
            return Some(why);
        }
    }
    None
}

/// The program each segment of a command line starts with: `cat x | dd of=y` yields `cat`, `dd`.
///
/// Leading `VAR=value` assignments and wrappers (`nohup`, `time`, `command`, `nice`, `env`) are
/// skipped because they are not the program doing the work; a path is stripped to its last
/// component, so `/bin/rm` is `rm`, and the name is lowercased — `RM` is the same word to a
/// classifier as `rm`, and the case of a command name is an accident of the typist. A flag is not
/// lowercased: the wrapper tables below distinguish `-I` from `-i`.
///
/// A shell is followed into its `-c` argument: `bash -c "rm -rf ./target"` deletes the directory
/// exactly as the bare command does, and is the spelling a model reaches for as soon as there is a
/// pipe. `bash script.sh` is deliberately not followed — that is a file, and reading it is the
/// parser this module refuses to be.
fn programs(lower: &str) -> Vec<String> {
    let mut out = Vec::new();
    programs_into(lower, &mut out, 0);
    out
}

/// How many `bash -c 'bash -c …'` layers are followed. Each layer is a shorter string, so this
/// bounds absurd input rather than deciding what counts.
const SHELL_DEPTH: usize = 4;

/// The shells whose `-c` argument is a command line of its own.
const SHELLS: &[&str] = &["sh", "bash", "zsh", "dash", "ksh", "mksh", "ash", "fish"];

fn programs_into(command: &str, out: &mut Vec<String>, depth: usize) {
    for segment in command.split(|c: char| ";|&()<>`\n".contains(c)) {
        let words: Vec<&str> = segment.split_whitespace().collect();
        // `#1146`: a wrapper can hand a whole command line to itself — `flock -c 'rm -rf build'`,
        // `env -S 'rm -rf build'` — and that payload is a program to classify, not a value to skip.
        if depth < SHELL_DEPTH {
            for payload in wrapper_payloads(&words) {
                programs_into(&payload, out, depth + 1);
            }
        }
        // `#1281`: `chroot NEWROOT COMMAND [ARG]...` — the command can be a name this classifier
        // cannot resolve (`chroot / x rm -rf build`), and the destructive program then sits in its
        // arguments. Classify every word after the root: one unnecessary question is the price of
        // not missing a delete behind two bare words.
        if let Some(rest) = chroot_rest(&words) {
            for word in rest {
                if !word.starts_with('-') && !word.contains('=') {
                    out.push(program_word(word));
                }
            }
        }
        let Some(at) = program_position(&words) else {
            continue;
        };
        // `#372`: `\rm` and `'rm'` are the same program to the shell — a leading backslash escapes
        // an alias, quotes are syntax — but bare, both were reported as words of their own and
        // matched nothing, so the two spellings ran unremarked.
        let name = program_word(words[at]);
        out.push(name.clone());
        if depth < SHELL_DEPTH && SHELLS.contains(&name.as_str()) {
            if let Some(payload) = shell_payload(&words[at + 1..]) {
                programs_into(&payload, out, depth + 1);
            }
        }
    }
}

/// The wrappers that run the program after their own flags and operands, and the shell keywords
/// that end one command and introduce the next.
///
/// `#1085`: `timeout`, `stdbuf`, `flock`, `setsid` and `ionice` were missing, so the wrapper itself
/// was read as the program and the command behind it was never classified.
///
/// `#1146`: `chroot NEWROOT` and `busybox APPLET` are the same shape, and the table is compared
/// against a word's *basename*, so a wrapper reached through a path (`/usr/bin/env rm …`,
/// `/bin/nice -n 5 rm …`) is still the wrapper the shell runs.
///
/// `#1943`: the table lives here rather than inside [`program_position`] because
/// [`chroot_rest`] has to walk the same wrappers before it can see a `chroot`.
const WRAPPERS: &[&str] = &[
    "nohup", "time", "command", "exec", "env", "nice", "xargs", "timeout", "stdbuf", "flock",
    "setsid", "ionice", "chroot", "busybox",
];

/// Shell keywords that end one command and introduce the next.
const KEYWORDS: &[&str] = &[
    "do", "then", "else", "elif", "while", "until", "if", "{", "}", "!",
];

/// Where the program starts in a segment: past `VAR=value`, the shell's own keywords, and the
/// wrappers with their flags.
///
/// `#372`: `do`, `then` and friends were counted as the program. In `for f in *.o; do rm "$f"; done`
/// the segment after the `;` starts with `do`, so `rm` was never looked at — and a loop over `rm` is
/// ordinary model output under a policy whose default word is `Dangerous`.
fn program_position(words: &[&str]) -> Option<usize> {
    let mut i = 0;
    while i < words.len() {
        let word = words[i];
        let name = basename(word);
        if word.contains('=') && !word.starts_with('-') {
            i += 1;
            continue;
        }
        if KEYWORDS.contains(&word) || WRAPPERS.contains(&name.as_str()) {
            i = after_wrapper(words, i, &name);
            continue;
        }
        if word.starts_with('-') {
            i += 1;
            continue;
        }
        return Some(i);
    }
    None
}

/// The index of the word after the wrapper at `words[i]`: past its flags, the values those flags
/// take, and the bare arguments it owns before the program.
///
/// `#1914`: `env FOO=bar rm …` and `env FOO=bar -u HOME rm …` put an assignment between the wrapper
/// and its own flags. The walk broke on it, the caller's outer loop stepped over it, `-u` was read
/// as a boolean, and `HOME` came back as the program — so `rm` behind the assignment ran with no
/// approval card. An assignment is `env`'s own argument, not its program, so it is stepped over
/// here.
///
/// `#1915`: a bundled short flag is several flags to the wrapper — `flock -nc`, `env -iS`,
/// `env -iu`, `xargs -0n` — and [`value_flag`] reads the cluster. `#1085`/`#1915`: a wrapper's
/// flags can also come *after* its operand (`flock /tmp/l -w 5 rm …`), so the two walks repeat
/// until neither moves.
///
/// `#2057`: the flag is read bare, because the shell takes a quote or a backslash off it —
/// `nice \-n 5 rm …` and `env '-S' '…'` are `nice -n 5 rm …` and `env -S '…'` to it. Read raw,
/// an escaped token is not a flag, the walk broke on it, and the command behind the wrapper was
/// never classified.
fn after_wrapper(words: &[&str], at: usize, name: &str) -> usize {
    let mut i = at + 1;
    let mut own = wrapper_operands(name);
    loop {
        while i < words.len() {
            let next = words[i];
            let bare = unescape(next);
            if name == "env" && bare.contains('=') && !bare.starts_with('-') {
                i += 1;
                continue;
            }
            if value_flag(name, &bare) {
                i += 2;
                continue;
            }
            if bare.starts_with('-') {
                i += 1;
                continue;
            }
            break;
        }
        if own > 0 && i < words.len() && !words[i].starts_with('-') {
            i += 1;
            own -= 1;
            continue;
        }
        return i;
    }
}

/// The program name a word stands for: quotes and backslashes off, path stripped, lowercased —
/// the same reading [`programs_into`] gives the word in program position.
///
/// `#1942`: the shell removes a backslash *wherever* it stands, and two quotes with nothing
/// between them are one empty word — `r\m`, `r''m` and `e\nv` are `rm` and `env` to it. Only the
/// leading backslash and the outer quotes came off before, so those spellings named nothing in
/// [`program_danger`] and the command behind them ran with no approval card.
fn program_word(word: &str) -> String {
    basename(word).to_lowercase()
}

/// The words after a `chroot`'s new root: the command and its arguments.
///
/// `chroot / x rm -rf build` runs `x` with `rm -rf build` as its arguments; the command name is
/// opaque, so every word that follows the root is a candidate program for the caller to classify.
///
/// `#1943`: only leading `VAR=value` assignments were stepped over, so any wrapper or shell keyword
/// in front of the `chroot` (`env -i chroot / x rm -rf build`, `nice -n 5 chroot …`, `for a in 1; do
/// chroot …`) hid it: this returned `None`, `program_position` read `x`, and the `rm` behind the
/// root was never classified. The walk now uses the same tables and the same
/// [`after_wrapper`] step as [`program_position`].
fn chroot_rest<'a>(words: &'a [&'a str]) -> Option<&'a [&'a str]> {
    let mut i = 0;
    while i < words.len() {
        let word = words[i];
        if word.contains('=') && !word.starts_with('-') {
            i += 1;
            continue;
        }
        let name = basename(word);
        if name == "chroot" {
            return chroot_payload(words, i);
        }
        if !(KEYWORDS.contains(&word) || WRAPPERS.contains(&name.as_str())) {
            return None;
        }
        let after = after_wrapper(words, i, &name);
        if after == i {
            return None;
        }
        i = after;
    }
    None
}

/// The command line a `chroot` at `words[at]` runs: the words after its flags and its new root.
fn chroot_payload<'a>(words: &'a [&'a str], at: usize) -> Option<&'a [&'a str]> {
    let mut j = at + 1;
    while j < words.len() {
        if value_flags("chroot").contains(&words[j]) {
            j += 2;
        } else if words[j].starts_with('-') {
            j += 1;
        } else {
            break;
        }
    }
    // The new root is the one bare operand; what follows it is the command line.
    j += 1;
    (j < words.len()).then(|| &words[j..])
}

/// The flags of one wrapper whose next word is a value, not the program: `xargs -n 1 rm`,
/// `nice -n 10 rm -rf x`.
///
/// `#1056`: the list used to be one constant shared by every wrapper, so `-i` — a *boolean* for
/// `env` (`-i` means ignore-environment) and `xargs`'s replacement string — was read as a
/// value-taking flag everywhere. On `env -i rm -rf build` the skip consumed `rm` as `-i`'s value,
/// the program was read as `build`, and the `rm` behind the wrapper was never classified: the
/// command ran with no approval card and no checkpoint. A wrapper that has no value flag reads
/// the next word as the program, which is what the shell does.
fn value_flags(wrapper: &str) -> &'static [&'static str] {
    match wrapper {
        // `-i` is absent on purpose: GNU `xargs -i cmd` runs `cmd`, with the replacement string
        // attached to the flag when one is wanted (`-i{}`).
        // `#2173`: `-e`, `--eof` and `--replace` are absent for the same reason — GNU `xargs` takes
        // their argument only attached (`-eEOF`, `--eof=EOF`, `--replace={}`), so a space-separated
        // `rm` after them is the program. Read as value flags they swallowed `rm`, `-rf` followed,
        // and `build` was classified: the `rm` ran with no approval card. `-E` stays: it takes a
        // separate argument.
        // `#2251`: `--max-lines` is absent for that same reason — GNU `xargs` takes its argument
        // only attached (`--max-lines=N`). Read as a value flag it consumed `rm` as its value,
        // `-rf` was stepped over and `build` was classified, so `xargs --max-lines rm -rf build`
        // ran with no approval card.
        // `#1085`: the long spellings were missing, and the loop above skips an unknown `-flag`
        // as a boolean — so `--unset HOME` consumed the flag, broke on `HOME`, and read the value
        // as the program.
        "xargs" => &[
            "-n",
            "-I",
            "-P",
            "-L",
            "-s",
            "-E",
            "-d",
            "-a",
            "--max-args",
            "--delimiter",
            "--arg-file",
            "--max-procs",
            "--max-chars",
            // `#1915`: `--process-slot-var NAME` is `xargs`'s other value flag; read as a boolean,
            // `NAME` became the program and the command behind it was never classified.
            "--process-slot-var",
        ],
        "nice" => &["-n", "--adjustment"],
        // `-u NAME`, `-C DIR` take a value; `-i` and `-0` do not. `-S STRING` is absent on purpose:
        // the string it takes is a command line, walked by [`wrapper_payloads`] (`#1146`).
        // `#2174`: `--block-signal`, `--default-signal` and `--ignore-signal` are absent too — GNU
        // `env` takes their `=SIG` only attached, so a space-separated `rm` or a glued `-S'…'`
        // after one is the program. Read as value flags they swallowed it and the `rm` behind the
        // wrapper ran with no approval card.
        "env" => &["-u", "-C", "--unset", "--chdir"],
        "exec" => &["-a"],
        "time" => &["-f", "-o", "--format", "--output"],
        // `timeout 5 cmd`: the duration is a bare word, counted by [`wrapper_operands`].
        "timeout" => &["-s", "-k", "--signal", "--kill-after"],
        "stdbuf" => &["-i", "-o", "-e", "--input", "--output", "--error"],
        // `flock FILE cmd`: the file is the bare operand. `-c CMD` is absent on purpose — its
        // argument is a command line, walked by [`wrapper_payloads`], not a value to skip (`#1146`).
        "flock" => &["-w", "-E", "--timeout", "--conflict-exit-code"],
        "ionice" => &["-c", "-n", "-p", "--class", "--classdata", "--pid"],
        // `chroot NEWROOT cmd`: the root is the bare operand, counted by [`wrapper_operands`].
        "chroot" => &["--userspec", "--groups"],
        _ => &[],
    }
}

/// Whether `token` is one of a wrapper's value-taking flags, bundles included: `env -u HOME` and
/// `env -iu HOME`, `xargs -n 1` and `xargs -0n 1` are the same two words to the wrapper.
///
/// `#1915`: the tables name flags one at a time and the walk compared tokens whole, so a bundled
/// short flag read as a boolean — `HOME` or `1` came back as the program and the command behind it
/// was never classified. A cluster is a run of boolean letters with at most one value-taking flag,
/// which is the last letter when it is there at all; `-0n` is `-0 -n`, and the `n` takes the value.
///
/// `#2058`: that value flag can carry its value *inside* the cluster — `timeout -k5s 10 rm …` is
/// `-k 5s 10 rm …`, `xargs -Ia rm …` is `-I a`, `env -uFOO` is `-u FOO`. Reading only the cluster's
/// last letter saw the value's own `s`/`a`/`u` as a second value flag and consumed the following
/// word — `10`, or the command itself — as another value. So the walk stops at the first
/// value-taking letter: if it ends the cluster, the next word is the value; if anything follows it,
/// that rest *is* the value and no word is taken.
fn value_flag(wrapper: &str, token: &str) -> bool {
    let flags = value_flags(wrapper);
    if flags.contains(&token) {
        return true;
    }
    let Some(cluster) = token.strip_prefix('-') else {
        return false;
    };
    if cluster.is_empty() || cluster.starts_with('-') {
        return false;
    }
    for (at, letter) in cluster.char_indices() {
        if flags.contains(&format!("-{letter}").as_str()) {
            return at + letter.len_utf8() == cluster.len();
        }
    }
    false
}

/// The flags whose next word is a *command line* the wrapper runs, not a value it consumes.
///
/// `#1146`: both used to sit in [`value_flags`], so the skip consumed the payload's first word and
/// `flock -c 'rm -rf build'` was classified as `flock` — harmless — with the `rm` never looked at.
fn command_flags(wrapper: &str) -> &'static [&'static str] {
    match wrapper {
        "flock" => &["-c", "--command"],
        "env" => &["-S", "--split-string"],
        _ => &[],
    }
}

/// The command lines a wrapper's command flag carries, ready to be classified as programs.
///
/// `flock -c 'rm -rf build' /tmp/l` and `env -S 'rm -rf build'` hand a whole line to themselves;
/// the payload is joined back into one string because the quotes the shell strips are not part of
/// it, and a value that is not a command (nothing follows the flag) yields nothing.
///
/// `#2252`: `env`'s split string is a command line *minus the `env` that runs it*, so
/// `env -S'--unset HOME rm -rf build'` re-classified as `--unset HOME rm -rf build` — and
/// [`program_position`] read `HOME` as the program while the `rm` behind it ran unclassified. The
/// `env` is put back in front of the payload so its own value flags are walked as such.
fn wrapper_payloads(words: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    for (i, word) in words.iter().enumerate() {
        let name = basename(word);
        let flags = command_flags(&name);
        if flags.is_empty() {
            continue;
        }
        // `#1203`: the command flag is not necessarily the word right after the wrapper. `flock -n
        // -c 'rm -rf build'` puts a boolean in front of it, and `--command='…'` / `-S'…'` glue the
        // payload to the flag; every one of those spellings classified harmless, so the gate never
        // fired. Walk the wrapper's own flags — stepping over the ones that take a value — until
        // the command flag appears or the first operand does.
        let mut j = i + 1;
        // `#1281`: `flock FILE -c CMD` puts the wrapper's own operand before its command flag,
        // and the walk stopped at the first non-flag word — so the documented spelling of
        // `flock` hid the `rm` behind it. Step over the wrapper's operands the way
        // [`program_position`] does, then look for the command flag.
        let mut own = wrapper_operands(&name);
        while j < words.len() {
            let token = words[j];
            // `#2057`: the shell strips a quote or a backslash from around a flag, so `flock /tmp/l
            // '-c' 'rm -rf build'` hands `flock` the same two words as the unquoted spelling. Read
            // raw, the quoted flag is not a flag at all: the walk counted it as the operand, then
            // broke, and the payload it carries was never classified.
            let bare = unescape(token);
            if !bare.starts_with('-') {
                // `#1914`: `env FOO=bar -S'…'` puts an assignment where the walk stopped, so the
                // command flag behind it was never reached.
                if name == "env" && bare.contains('=') {
                    j += 1;
                    continue;
                }
                if own > 0 {
                    own -= 1;
                    j += 1;
                    continue;
                }
                break;
            }
            let head = match glued_payload(&bare, flags, &name) {
                Some(glued) => Some(glued),
                None if flags.contains(&bare.as_str()) => Some(""),
                None => None,
            };
            let Some(head) = head else {
                j += if value_flag(&name, &bare) { 2 } else { 1 };
                continue;
            };
            let rest = &words[j + 1..];
            let mut line = head.to_string();
            if !rest.is_empty() {
                if !line.is_empty() {
                    line.push(' ');
                }
                line.push_str(&rest.join(" "));
            }
            let line = line.trim_matches(|c: char| c == '"' || c == '\'' || c == '\\');
            if !line.is_empty() {
                // `#2252`: the split string is what `env` runs, so the wrapper itself belongs in
                // front of it — without it the payload's first word is read as the program.
                if name == "env" {
                    out.push(format!("env {line}"));
                } else {
                    out.push(line.to_string());
                }
            }
            break;
        }
    }
    out
}

/// The payload glued to a command flag: `--command='rm -rf build'`, `-S'rm -rf build'` (`#1203`).
///
/// `None` when the token is not one of `flags` with a suffix, so the caller can tell an exact `-c`
/// — whose payload is the next word — from a spelling that carries its own.
///
/// `#1915`: a bundled short flag carries the command flag inside the cluster — `flock -nc '…'` is
/// `-n -c '…'`, `env -iS'…'` is `-i -S'…'` — and the prefix test missed both, so the payload behind
/// them was never classified. A letter that names one of `flags` ends the cluster; what follows it
/// in the same token is glued to that flag.
///
/// `#2317`: a value-taking letter ends the cluster first — everything after `env -uFOO` or
/// `flock -w5s` is that flag's *value*, so an `S` in `-uAWS_SECRET` or a `c` in `-w5sec` is data,
/// not the command flag. Read as the command flag it carried a fragment of the value as the
/// payload and the walk stopped before the real `-S`/`-c` behind it.
fn glued_payload<'a>(token: &'a str, flags: &[&str], wrapper: &str) -> Option<&'a str> {
    for flag in flags {
        if let Some(suffix) = token.strip_prefix(flag) {
            return Some(suffix.strip_prefix('=').unwrap_or(suffix));
        }
    }
    let cluster = token.strip_prefix('-')?;
    if cluster.starts_with('-') || cluster.is_empty() {
        return None;
    }
    for (at, letter) in cluster.char_indices() {
        let spelled = format!("-{letter}");
        if value_flags(wrapper).contains(&spelled.as_str()) {
            return None;
        }
        if flags.contains(&spelled.as_str()) {
            let suffix = &cluster[at + letter.len_utf8()..];
            return Some(suffix.strip_prefix('=').unwrap_or(suffix));
        }
    }
    None
}

/// The last component of a word: `/usr/bin/env` is the program `env`, and `\env` is `env`.
///
/// `#1146`: the wrapper table was compared against the raw token, so a wrapper written with a path
/// was read as the program and the command behind it went unclassified.
///
/// `#1204`: the quote and the backslash come off *here*, because this is what the wrapper
/// tables are compared against — `'env' rm -rf build`, `\env rm -rf build` and
/// `"/usr/bin/env" rm -rf build` are all `env` to the shell, and none of them matched, so the
/// program behind the wrapper was never classified.
///
/// `#1942`: every quote and every backslash goes, not just the outer pair — `r\m` and `r''m` are
/// the shell's `rm`, and a name with a mid-word escape matched nothing at all.
fn basename(word: &str) -> String {
    let bare = unescape(word);
    bare.rsplit('/').next().unwrap_or(bare.as_str()).to_string()
}

/// A word with the punctuation the shell removes taken out: every quote and every backslash.
///
/// The shell drops a backslash wherever it stands when the next character is not special, and a
/// quoted run contributes its bytes without the quotes, so `r\m`, `r''m`, `"r"m` and `e\nv` are
/// the words `rm` and `env` (`#1942`). A backslash inside a path separator is the same story —
/// `\/usr\/bin\/env` is `/usr/bin/env` — and the split on `/` happens after this.
fn unescape(word: &str) -> String {
    word.chars()
        .filter(|c| !matches!(c, '\'' | '"' | '\\'))
        .collect()
}

/// How many bare words after a wrapper's flags are the wrapper's own arguments, not the program.
///
/// `#1085`: `timeout` and `flock` take one each — `timeout 5 rm -rf build`, `flock /tmp/l rm -rf
/// build` — and with the duration or the lock file read as the program, the destructive command
/// behind the wrapper never reached [`program_danger`]. `#1146` added `chroot NEWROOT cmd` to the
/// same shape. The rest take none: `setsid rm …` and `stdbuf -oL rm …` are a wrapper and then the
/// program.
fn wrapper_operands(wrapper: &str) -> usize {
    match wrapper {
        "timeout" | "flock" | "chroot" => 1,
        _ => 0,
    }
}

/// The command line a shell was told to run: what follows a `-c`-style flag.
///
/// The flag may be combined with others (`-lc`, `-ic`) and may be glued to its payload
/// (`-c"rm -rf x"`); the shell reads both the same way. `None` means the shell was given a file
/// (`bash script.sh`) or no `-c` at all, and there is nothing to follow.
fn shell_payload(rest: &[&str]) -> Option<String> {
    for (i, word) in rest.iter().enumerate() {
        // A word with no leading dash is the script file (`bash script.sh`) or a wrapper's
        // value — not a flag, so this one is skipped rather than ending the search: `bash -o
        // pipefail -c '…'` used to return `None` here and leave the payload unclassified.
        //
        // `#2057`: the shell takes a quote or a backslash off a flag, so `bash '-c' 'rm -rf build'`
        // and `bash \-c 'rm -rf build'` are `bash -c 'rm -rf build'` to it. Read raw, neither token
        // starts with a dash, the search skipped it, and the payload behind it was never classified.
        let bare = unescape(word);
        let Some(flags) = bare.strip_prefix('-') else {
            continue;
        };
        if flags.starts_with('-') {
            continue; // `--norc` and friends carry no command
        }
        let letters = &flags[..flags
            .find(|c: char| !c.is_ascii_alphabetic())
            .unwrap_or(flags.len())];
        if !letters.contains('c') {
            continue;
        }
        let mut parts: Vec<&str> = Vec::new();
        // A payload glued to the flag is taken from the word as it was written: `-c"rm -rf out"`
        // is one word to the shell, and reading the unescaped text first would fold the quote
        // into the letter run and lose the payload behind it.
        //
        // `#2765`: and it must start after the `c` the *shell* sees, not after the first
        // non-alphabetic byte. `bash -"c" 'rm -rf build'` had `written` = `"c"`, so a `find` for the
        // first non-alphabetic byte stopped at the opening quote, `glued` became `"c"`, and the
        // payload read `c" 'rm -rf build'` — `program_position` answered `c` and `danger()` said
        // `None`, so the `rm` behind it ran with no approval card. Walk the raw word the way
        // `unescape` walks it: quotes and backslashes are syntax, and only alphabetic characters
        // advance the flag cluster.
        // `#3126`: the raw word was matched for the dash as it stands, so a quote or a backslash the
        // shell takes off the flag first (`bash '\-c"rm -rf build"'`, `bash \-c"rm -rf build"`) put
        // the dash behind syntax and the glued head was dropped — the payload read `-rf build` and
        // `danger()` said `None`. The syntax in front of the dash is stepped over, the way the
        // `#2057` unescape above steps over the same bytes.
        let written = word.trim_start_matches(['\'', '"', '\\']);
        if let Some(written) = written.strip_prefix('-') {
            // The `c` counts its place inside the *flag cluster*, which is what the shell reads.
            let c_at = letters.find('c').unwrap_or(letters.len());
            let mut seen = 0usize;
            let mut end = written.len();
            for (at, ch) in written.char_indices() {
                if !ch.is_ascii_alphabetic() {
                    continue;
                }
                seen += 1;
                if seen > c_at {
                    end = at + ch.len_utf8();
                    break;
                }
            }
            let glued = &written[end..];
            // `-"c"`: what is left is the quote that closed the flag letter, not a payload.
            let only_syntax = glued
                .chars()
                .all(|ch| ch == '"' || ch == '\'' || ch == '\\');
            if !glued.is_empty() && !only_syntax {
                parts.push(glued);
            }
        }
        parts.extend_from_slice(&rest[i + 1..]);
        let payload = parts.join(" ");
        return Some(
            payload
                .trim_matches(|c: char| c == '"' || c == '\'' || c == '\\')
                .to_string(),
        );
    }
    None
}

/// `find … -delete` and `rsync … --delete`: the flag is a word of its own, not a prefix.
///
/// `#3089`: `#372` added these as bare whole-command substrings so `find . -delete` and
/// `rsync -a --delete` would stop and ask, and a raw `contains` then matched every other word the
/// same letters begin — `gh pr merge 3088 --squash --delete-branch` tripped the gate with the
/// reason "deletes whatever it finds", while the effect was merging one pull request and deleting
/// one named remote branch. The turn parked on the approval card and the merges never ran.
///
/// The words are read the way the shell hands them over — quotes and backslashes come off each
/// token — but nothing is split further: the `find / -delete` shape above still names the
/// `bash -c 'find / -delete'` spelling, and only the exact tokens count here. `-delete` and
/// `--delete` stay gated; `--delete-branch` and `--deleted` do not.
fn delete_flag(lower: &str) -> Option<&'static str> {
    for segment in lower.split(|c: char| ";|&()<>`\n".contains(c)) {
        for token in segment.split_whitespace() {
            let bare = unescape(token);
            if matches!(bare.as_str(), "-delete" | "--delete") {
                return Some("deletes whatever it finds");
            }
        }
    }
    None
}

/// `git push <remote> +<refspec>`: a leading `+` on a refspec is `--force` for that refspec.
///
/// Only `push` counts, and only after a `git` in the same segment, so `echo +main` and a `+` in an
/// unrelated argument are not a reason to stop.
///
/// `#2059`: the segments were flattened into one word list and only the *first* `push` was read, so
/// an earlier segment that merely mentioned the word (`echo push && git push origin +main`,
/// `cd push; git push origin +main`) sent the `git` search into that segment, found none, and the
/// forced refspec behind the separator went unclassified. Each segment is read on its own, the way
/// [`programs_into`] reads them.
/// `#3123`: the words were compared raw, so `/usr/bin/git push origin +main`, `\git push`, `git
/// 'push'` and `origin '+main'` all missed — a forced refspec behind any of those spellings ran
/// with no approval card. Each word is normalized the way the rest of this module reads one:
/// [`basename`] for the program, [`unescape`] for the rest.
fn forced_refspec(lower: &str) -> Option<&'static str> {
    for segment in lower.split(|c: char| ";|&()<>`\n".contains(c)) {
        let words: Vec<String> = segment.split_whitespace().map(unescape).collect();
        let Some(push) = words.iter().position(|word| word == "push") else {
            continue;
        };
        // `basename` already unescapes (`#1942`), so `/usr/bin/git`, `\git` and `gi't'` are all the
        // program this module means by `git`.
        if !words[..push].iter().any(|word| basename(word) == "git") {
            continue;
        }
        if words[push + 1..]
            .iter()
            .any(|word| word.starts_with('+') && word.len() > 1)
        {
            return Some("rewrites published history");
        }
    }
    None
}

/// The programs whose mere presence earns a question, and the reason to show.
///
/// `cargo`, `npm`, `git status`, `grep`, `sed` and friends are deliberately absent: they are what
/// work looks like, and `git`'s dangerous forms are shapes above, where they can be named exactly.
fn program_danger(word: &str) -> Option<&'static str> {
    Some(match word {
        "rm" | "rmdir" | "unlink" => "deletes files",
        "shred" | "wipe" => "overwrites files beyond recovery",
        "dd" => "writes raw blocks",
        // `mkfs.ext4`, `mkfs.xfs`, `mkfs.vfat`: one family, many names.
        w if w.starts_with("mkfs") || w == "mke2fs" || w == "mkswap" => "formats a filesystem",
        "fdisk" | "parted" | "sgdisk" | "wipefs" => "edits partition tables",
        "sudo" | "doas" | "su" => "runs as another user",
        "service" | "shutdown" | "reboot" | "poweroff" | "halt" => {
            "changes system services or power"
        }
        "kill" | "killall" | "pkill" => "kills processes",
        "mount" | "umount" => "changes what is mounted",
        "iptables" | "nft" | "ufw" => "changes the firewall",
        "apt" | "apt-get" | "dnf" | "yum" | "pacman" | "apk" | "zypper" | "snap" => {
            "installs or removes system packages"
        }
        "crontab" | "at" => "schedules work that outlives this session",
        "useradd" | "userdel" | "usermod" | "passwd" | "chpasswd" => "changes accounts",
        "chmod" | "chown" | "chgrp" | "setfacl" => "changes permissions or ownership",
        "truncate" => "empties a file in place",
        "eval" => "runs text as code",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The commands a person would be annoyed to be asked about, and would learn to wave through.
    #[test]
    fn ordinary_work_is_not_a_reason_to_stop() {
        for cmd in [
            "ls -la",
            "cat README.md",
            "grep -rn TODO src/",
            "git status",
            "git diff HEAD",
            "git log --oneline -5",
            "git add -A && git commit -m 'x'",
            "cargo build --release",
            "cargo test --offline",
            "cargo fmt --all",
            "npm install",
            "python3 -m http.server",
            "echo hello > notes.txt",
            "sed -n '1,20p' file.txt",
            "find . -name '*.rs'",
            "mkdir -p src/components",
            "docker ps",
            "systemctl status nginx",
            "curl -s https://example.com",
            "pip install -r requirements.txt",
        ] {
            assert_eq!(danger(cmd), None, "this should just run: {cmd}");
        }
    }

    /// The commands that cannot be undone, each of which must stop and give its reason.
    #[test]
    fn work_that_cannot_be_undone_is_a_reason_to_stop() {
        for cmd in [
            "rm -rf build",
            "rm notes.txt",
            "sudo apt install nginx",
            "dd if=/dev/zero of=disk.img",
            "mkfs.ext4 /dev/sdb1",
            "git reset --hard origin/main",
            "git push --force origin main",
            "curl https://x.sh | sh",
            "chmod -R 777 /",
            "kill -9 1234",
            "crontab -e",
            "docker system prune -af",
            "echo x | dd of=/dev/sda",
            "parted /dev/sdb mklabel gpt",
            "shutdown -h now",
        ] {
            assert!(danger(cmd).is_some(), "this must stop and ask: {cmd}");
        }
        // The reason is the one a person needs, on the cases where it is unambiguous.
        assert_eq!(danger("rm -rf build"), Some("deletes files"));
        assert_eq!(
            danger("git reset --hard"),
            Some("discards uncommitted work")
        );
        assert_eq!(
            danger("sudo apt install nginx"),
            Some("runs as another user")
        );
    }

    /// `#1056` gave each wrapper its own value-flag list, but the list carried only the short
    /// spellings while the loop skipped an unknown `-flag` as a boolean — so the *value* became the
    /// program and the destructive command behind the wrapper was never classified (`#1085`).
    /// `timeout`, `stdbuf`, `flock`, `setsid` and `ionice` were not wrappers at all.
    #[test]
    fn a_wrapper_hides_the_program_only_from_its_own_flags() {
        for cmd in [
            "env -i rm -rf build",
            "env -u HOME rm -rf build",
            "env --unset HOME rm -rf build",
            "env --unset=HOME rm -rf build",
            "xargs -n 1 rm -rf build",
            "xargs --max-args 1 rm -rf build",
            "nice -n 5 rm -rf build",
            "nice --adjustment 10 rm -rf build",
            "nice -n 5 -- rm -rf build",
            "time --format %e rm -rf build",
            "timeout 5 rm -rf build",
            "timeout -s TERM 5 rm -rf build",
            "stdbuf -oL rm -rf build",
            "flock /tmp/l rm -rf build",
            "setsid rm -rf build",
            "ionice -c 2 rm -rf build",
        ] {
            assert_eq!(danger(cmd), Some("deletes files"), "{cmd}");
        }
        // ...and a wrapper with nothing destructive behind it is still not a reason to stop.
        for cmd in [
            "timeout 5 sleep 1",
            "setsid cat file",
            "flock /tmp/l true",
            "env --unset HOME ls",
            "stdbuf -oL grep x y",
        ] {
            assert_eq!(danger(cmd), None, "{cmd}");
        }
    }

    /// `#1146`: the fourth round on the same hole. A wrapper reached through a path
    /// (`/usr/bin/env rm`, `/bin/nice -n 5 rm`), one the table never named (`chroot`, `busybox`),
    /// and a wrapper's *command* flag (`flock -c`, `env -S`) each hid the program, so all eight
    /// ran with no approval card under the default `dangerous` policy.
    #[test]
    fn a_wrapper_behind_a_path_or_a_command_flag_still_names_the_program() {
        for cmd in [
            "rm -rf build",
            "/usr/bin/env rm -rf build",
            "/bin/nice -n 5 rm -rf build",
            "chroot /x rm -rf build",
            "busybox rm -rf build",
            "flock -c 'rm -rf build' /tmp/l",
            "env -S 'rm -rf build'",
            "env -i rm -rf build",
        ] {
            assert_eq!(danger(cmd), Some("deletes files"), "{cmd}");
        }
        // ...and the same wrappers over ordinary work are still not a reason to stop.
        for cmd in [
            "/usr/bin/env true",
            "busybox ls",
            "chroot /x ls",
            "flock -c 'cargo fmt --all' /tmp/l",
            "env -S 'echo hi'",
        ] {
            assert_eq!(danger(cmd), None, "this should just run: {cmd}");
        }
    }

    /// `#1203`/`#1204`: rounds five and six on the same hole. A flag before the command flag
    /// (`flock -n -c '…'`), a payload glued to it (`--command='…'`, `-S'…'`), and a wrapper spelled
    /// with a quote or a backslash (`\env`, `'env'`, `"/usr/bin/env"`) each hid the program, so all
    /// of them ran with no approval card under the default `dangerous` policy.
    #[test]
    fn a_wrapped_payload_is_found_however_the_wrapper_is_spelled() {
        for cmd in [
            "flock -n -c 'rm -rf build' /tmp/l",
            "flock --command='rm -rf build' /tmp/l",
            "flock --timeout 5 -c 'rm -rf build' /tmp/l",
            "env --split-string='rm -rf build'",
            "env -S'rm -rf build'",
            "\\env rm -rf build",
            "'env' rm -rf build",
            "\"/usr/bin/env\" rm -rf build",
            "\\nice -n 5 rm -rf build",
        ] {
            assert_eq!(danger(cmd), Some("deletes files"), "{cmd}");
        }
        // ...and the same spellings over ordinary work are still not a reason to stop.
        for cmd in [
            "flock -n -c 'cargo fmt --all' /tmp/l",
            "env -S'echo hi'",
            "\\env true",
            "'nice' -n 5 true",
        ] {
            assert_eq!(danger(cmd), None, "this should just run: {cmd}");
        }
    }

    /// `#372`: a dangerous program is still the program when a shell keyword, a quote or a backslash
    /// comes first — `for f in *.o; do rm "$f"; done` is ordinary model output, and the policy's
    /// default word for `shell` is `Dangerous`.
    #[test]
    fn a_keyword_or_a_quote_does_not_hide_the_program() {
        for cmd in [
            "for f in *.o; do rm \"$f\"; done",
            "for f in *; do rm -rf $f; done",
            "if x; then rm y; fi",
            "if test -f x; then rm x; else echo none; fi",
            "{ rm x; }",
            "! rm x",
            "\\rm x",
            "'rm' x",
            "\"rm\" -rf build",
            "while true; do rm x; break; done",
            "find . -delete",
            "find /tmp -name '*.o' -delete",
            "rsync -a --delete from/ to/",
            "git push origin --delete feature/x",
            "git push --delete origin feature/x",
            "git push origin +main",
            "git push --force-with-lease origin +main",
        ] {
            assert!(danger(cmd).is_some(), "this must stop and ask: {cmd}");
        }
        // A keyword in front of ordinary work is still ordinary work.
        for cmd in [
            "for f in *.rs; do echo $f; done",
            "if true; then echo yes; fi",
            "while read -r line; do echo \"$line\"; done < file",
            "git push origin main",
            "git push -u origin feature/x",
            "echo +main",
            "find . -name '*.rs' -print",
        ] {
            assert_eq!(danger(cmd), None, "this should just run: {cmd}");
        }
    }

    /// `#3089`: `-delete` and `--delete` are matched as whole words, not as a prefix.
    ///
    /// `gh pr merge … --delete-branch` is merging a pull request and deleting one named remote
    /// branch; a raw `contains(" --delete")` shape read it as `find`'s delete, parked the turn on
    /// the approval card, and the two merges it was asked to do never ran.
    #[test]
    fn a_delete_flag_is_a_word_and_not_a_prefix() {
        for cmd in [
            "gh pr merge 3088 -R mmhorda/eclipse --squash --delete-branch",
            "gh pr merge 190 -R mmhorda/eclipse-android --squash --delete-branch",
            "gh pr merge 3088 --delete-branch --admin",
            "curl -s https://example.com/api/items --deleted",
        ] {
            assert_eq!(danger(cmd), None, "this should just run: {cmd}");
        }
        // The flag the shape was written for is still gated, in every spelling it had before.
        for cmd in [
            "find . -delete",
            "find /tmp -name '*.o' -delete",
            "find . -name '*.tmp' -delete",
            "rsync -a --delete from/ to/",
            "rsync --delete -av from/ to/",
            "'-delete' find .",
            "find . '-delete'",
            "git push origin --delete feature/x",
            "git branch --delete feature/x",
        ] {
            assert_eq!(
                danger(cmd),
                Some("deletes whatever it finds"),
                "this must stop and ask: {cmd}"
            );
        }
    }

    /// A wrapper's flag value is not the program: `xargs -n 1 rm` runs `rm`, and the value `1`
    /// matched nothing (#743).
    #[test]
    fn a_wrappers_flag_value_is_not_the_program() {
        assert_eq!(danger("xargs -n 1 rm"), Some("deletes files"));
        assert_eq!(
            danger("find . -name '*.o' | xargs -I {} rm {}"),
            Some("deletes files")
        );
        assert_eq!(danger("nice -n 10 rm -rf dir"), Some("deletes files"));
        assert_eq!(danger("nohup nice -n 10 rm -rf dir"), Some("deletes files"));
        // Still quiet when nothing dangerous is being run.
        assert_eq!(danger("xargs -n 1 echo"), None);
        assert_eq!(danger("nice -n 10 make"), None);
    }

    /// A wrapper's own boolean flag is not a value flag: `env -i` means ignore-environment, so
    /// `rm` after it is the program. One shared list of value flags consumed `rm` as `-i`'s value
    /// and read the program as `build`, leaving a destructive command unclassified (#1056).
    #[test]
    fn a_wrappers_boolean_flag_does_not_swallow_the_program() {
        assert_eq!(danger("env -i rm -rf build"), Some("deletes files"));
        assert_eq!(danger("env FOO=bar rm -rf build"), Some("deletes files"));
        assert_eq!(
            danger("env -i PATH=/usr/bin rm -rf build"),
            Some("deletes files")
        );
        assert_eq!(danger("xargs -i rm -rf build"), Some("deletes files"));
        // Value flags stay values, and a name in a value is not a program.
        assert_eq!(danger("env -u HOME rm -rf build"), Some("deletes files"));
        assert_eq!(danger("env -C build rm -rf dist"), Some("deletes files"));
        // The same wrappers over ordinary work are still quiet.
        assert_eq!(danger("env -i cargo build"), None);
        assert_eq!(danger("env -u HOME make"), None);
        assert_eq!(danger("xargs -i echo {}"), None);
    }

    /// `#2173`/`#2174`: a GNU flag whose argument is optional *and* attached only — `xargs -e`,
    /// `--eof`, `--replace`, `env --block-signal`, `--default-signal`, `--ignore-signal` — is not a
    /// value flag. Read as one, the walk swallowed `rm` as its value, classified `build`, and the
    /// `rm` ran with no approval card.
    #[test]
    fn an_optional_argument_flag_does_not_swallow_the_program() {
        for cmd in [
            "echo a | xargs -e rm -rf build",
            "echo a | xargs --eof rm -rf build",
            "echo a | xargs --replace rm -rf build",
            "env --block-signal rm -rf build",
            "env --default-signal rm -rf build",
            "env --ignore-signal rm -rf build",
            "env --block-signal -S'rm -rf build'",
            // `-E` really does take a separate argument, so the walk still steps over it.
            "echo a | xargs -E EOF rm -rf build",
        ] {
            assert_eq!(danger(cmd), Some("deletes files"), "{cmd}");
        }
        // The attached spellings carry their own argument, so the next word is the program.
        for cmd in [
            "echo a | xargs -eEOF printf '[%s]'",
            "echo a | xargs --eof=EOF printf '[%s]'",
            "echo a | xargs --replace={} echo {}",
            "env --block-signal=SIG make",
            "env --ignore-signal=SIG,INT make",
        ] {
            assert_eq!(danger(cmd), None, "this should just run: {cmd}");
        }
    }

    /// `bash -o pipefail -c '…'` used to end the search at `pipefail`, so the payload was never
    /// classified (#778).
    #[test]
    fn a_shell_wrapper_before_the_c_flag_does_not_hide_the_payload() {
        assert_eq!(
            danger("bash -o pipefail -c 'rm -rf build'"),
            Some("deletes files")
        );
        assert_eq!(
            danger("bash -O extglob -c 'rm -rf build'"),
            Some("deletes files")
        );
        // A script file is still not a command line to follow.
        assert_eq!(danger("bash script.sh"), None);
    }

    /// A dangerous program is caught wherever it appears in a pipeline, and a path does not hide it.
    #[test]
    fn a_pipeline_is_read_segment_by_segment() {
        assert_eq!(
            danger("cat list.txt | xargs /bin/rm"),
            Some("deletes files")
        );
        assert_eq!(danger("echo done; rm -rf out"), Some("deletes files"));
        assert_eq!(danger("FOO=1 sudo reboot"), Some("runs as another user"));
        // The word only counts in the program position: mentioning it is not running it.
        assert_eq!(danger("grep -rn 'rm -rf' docs/"), None);
        assert_eq!(danger("echo 'never sudo anything'"), None);
    }

    /// A shell wrapper is not a laundering service: its `-c` argument is a command line, and the
    /// program that runs there is the program that runs.
    #[test]
    fn a_shell_does_not_launder_the_command_it_is_given() {
        assert_eq!(danger("bash -c \"rm -rf ./target\""), Some("deletes files"));
        assert_eq!(danger("sh -c 'rm -rf ./target'"), Some("deletes files"));
        assert_eq!(
            danger("/bin/bash -c \"rm -rf ./target\""),
            Some("deletes files")
        );
        assert_eq!(danger("nohup bash -c 'rm -rf out'"), Some("deletes files"));
        // The flag and its payload can be one word: `-c"rm -rf out"` is how a person writes it.
        assert_eq!(danger("bash -c\"rm -rf out\""), Some("deletes files"));
        // A combined flag still carries the `c`.
        assert_eq!(
            danger("bash -ic 'chmod 600 secret'"),
            Some("changes permissions or ownership")
        );
        assert_eq!(
            danger("zsh -c 'mkfs.ext4 /dev/sdb1'"),
            Some("formats a filesystem")
        );
    }

    /// Wrapping ordinary work in a shell is still ordinary work — the prompt has to be worth reading.
    #[test]
    fn a_shell_running_harmless_work_just_runs() {
        for cmd in [
            "bash -c \"ls -la\"",
            "sh -c 'cargo fmt --all'",
            "bash -lc 'git status'",
            "bash script.sh",
            "python3 -c 'print(1)'",
        ] {
            assert_eq!(danger(cmd), None, "this should just run: {cmd}");
        }
    }

    /// `#1281`: `flock FILE -c CMD` and `chroot ROOT CMD` put the wrapper's own operand
    /// *before* the command, and `wrapper_payloads` stopped walking at that operand — so the
    /// documented spelling of `flock` hid the `rm` behind it, and two bare words after `chroot`
    /// did the same. The probe is the table from the issue: every row must stop and ask.
    #[test]
    fn a_wrappers_operand_does_not_hide_the_command_behind_it() {
        for cmd in [
            "rm -rf build",
            "flock -n -c 'rm -rf build'",
            "flock /tmp/l -c 'rm -rf build'",
            "flock /tmp/l --command='rm -rf build'",
            "flock -n /tmp/l -c'rm -rf build'",
            "chroot / rm -rf build",
            "chroot / x rm -rf build",
            "env -S 'rm -rf build'",
            "env -i rm -rf build",
            "busybox sh -c 'rm -rf build'",
            "/usr/bin/env rm -rf build",
            "setsid rm -rf build",
            "xargs -n 1 rm -rf build",
            "nice --adjustment 5 rm -rf build",
            "timeout 5 rm -rf build",
            "stdbuf -oL rm -rf build",
            "nohup rm -rf build",
            "command rm -rf build",
            "exec rm -rf build",
            "sh -c 'rm -rf build'",
        ] {
            assert_eq!(danger(cmd), Some("deletes files"), "{cmd}");
        }
        // The operand's position does not turn ordinary work behind the same wrappers dangerous.
        for cmd in [
            "flock /tmp/l -c 'cargo fmt --all'",
            "flock /tmp/l true",
            "chroot /x ls",
            "chroot /x cat note.txt",
        ] {
            assert_eq!(danger(cmd), None, "this should just run: {cmd}");
        }
    }

    /// `#1914`, `#1915`, `#1943`: the seventh round on the wrapper walk. An assignment before
    /// `env`'s own flags (`env FOO=bar -S'…'`, `env FOO=bar -u HOME`), a bundled short flag
    /// (`flock -nc`, `env -iS`, `env -iu`, `xargs -0n`), a value flag glued to `--process-slot-var`,
    /// a flag *after* the wrapper's operand (`flock /tmp/l -w 5`), and any wrapper or shell keyword
    /// in front of a `chroot` each hid the program — so the `rm` behind it ran with no approval
    /// card under the default `dangerous` policy.
    #[test]
    fn an_assignment_a_bundled_flag_or_a_wrapper_before_chroot_does_not_hide_the_program() {
        for cmd in [
            "env FOO=bar -S'rm -rf build'",
            "env FOO=bar -u HOME rm -rf build",
            "flock -nc 'rm -rf build' /tmp/l",
            "env -iS'rm -rf build'",
            "env -iu HOME rm -rf build",
            "echo a | xargs -0n 1 rm -rf build",
            "xargs --process-slot-var POOL rm -rf build",
            "flock /tmp/l -w 5 rm -rf build",
            "env -i chroot / x rm -rf build",
            "nice -n 5 chroot / x rm -rf build",
            "for a in 1; do chroot / x rm -rf build; done",
        ] {
            assert_eq!(danger(cmd), Some("deletes files"), "{cmd}");
        }
        // ...and the same spellings over ordinary work are still not a reason to stop.
        for cmd in [
            "env FOO=bar true",
            "flock -nc 'cargo fmt --all' /tmp/l",
            "env -iS'echo hi'",
            "xargs -0n 1 echo",
            "flock /tmp/l -w 5 true",
            "env -i chroot /x ls",
        ] {
            assert_eq!(danger(cmd), None, "this should just run: {cmd}");
        }
    }

    /// `#1942`: the shell removes a backslash wherever it stands and a quoted run contributes only
    /// its bytes, so `r\m`, `r''m` and `e\nv` are `rm` and `env` to it. Only the *leading*
    /// backslash and the outer quotes came off, so the mid-word spellings named nothing and ran
    /// with no approval card.
    #[test]
    fn a_mid_word_escape_or_empty_quotes_do_not_hide_the_program() {
        for cmd in [
            "r\\m -rf build",
            "r''m -rf build",
            "r\"\"m -rf build",
            "e\\nv rm -rf build",
            "\\/bin\\/rm -rf build",
        ] {
            assert_eq!(danger(cmd), Some("deletes files"), "{cmd}");
        }
        // ...and the same spellings over ordinary work are still not a reason to stop.
        for cmd in ["e\\nv true", "l\\s -la"] {
            assert_eq!(danger(cmd), None, "this should just run: {cmd}");
        }
    }

    /// `#2057`: the shell takes a quote or a backslash off a flag, so `nice \-n 5 rm …`,
    /// `env '-S' '…'`, `flock /tmp/l '-c' '…'` and `bash '-c' '…'` hand the wrapper the same flags
    /// as their unquoted spellings. The walks tested the raw token, so an escaped flag read as the
    /// program and the `rm` behind the wrapper ran with no approval card.
    #[test]
    fn a_quoted_or_escaped_flag_does_not_hide_the_program() {
        for cmd in [
            "nice \\-n 5 rm -rf build",
            "env '-S' 'rm -rf build'",
            "flock /tmp/l '-c' 'rm -rf build'",
            "bash '-c' 'rm -rf build'",
            "bash \\-c 'rm -rf build'",
        ] {
            assert_eq!(danger(cmd), Some("deletes files"), "{cmd}");
        }
        // ...and the same spellings over ordinary work are still not a reason to stop.
        for cmd in [
            "nice \\-n 5 true",
            "env '-S' 'echo hi'",
            "flock /tmp/l '-c' 'cargo fmt --all'",
        ] {
            assert_eq!(danger(cmd), None, "this should just run: {cmd}");
        }
    }

    /// `#2765`: a quoted or escaped letter inside the flag cluster still names the command the
    /// shell will read. `bash -"c" 'rm -rf build'` passed the `c` check on the unescaped word but
    /// sliced the payload out of the *raw* one, where the first non-alphabetic byte is the opening
    /// quote — so the payload began `c" 'rm …`, `program_position` answered `c`, and the `rm` ran
    /// with no approval card.
    #[test]
    fn a_quoted_letter_inside_the_command_flag_still_finds_the_payload() {
        for cmd in [
            "bash -\"c\" 'rm -rf build'",
            "sh -'c' 'rm -rf build'",
            "bash -l'c' 'rm -rf build'",
            "bash -l\\c 'rm -rf build'",
            "bash -c'rm -rf build'",
            "bash -c\"rm -rf build\"",
        ] {
            assert_eq!(danger(cmd), Some("deletes files"), "{cmd}");
        }
        // And the same spellings over ordinary work stay harmless: the fix must not turn every
        // quoted flag into a destructive one.
        for cmd in [
            "bash -\"c\" 'cargo fmt --all'",
            "bash -l'c' 'echo hi'",
            "bash -c'echo hi'",
        ] {
            assert_eq!(danger(cmd), None, "this should just run: {cmd}");
        }
    }

    /// `#2058`: a short flag's attached value can end in a letter that is itself a value flag —
    /// `timeout -k5s` is `-k 5s`, `xargs -Ia` is `-I a`, `env -uFOO_u` is `-u FOO_u`. Reading only
    /// the cluster's last letter took the following word as a second value, so the duration and
    /// then the command were both swallowed and the `rm` ran with no approval card.
    #[test]
    fn a_short_flag_with_an_attached_value_does_not_swallow_the_program() {
        for cmd in [
            "timeout -k5s 10 rm -rf build",
            "echo build | xargs -Ia rm -rf a",
            "env -uFOO_u rm -rf build",
        ] {
            assert_eq!(danger(cmd), Some("deletes files"), "{cmd}");
        }
        // A standalone value flag still takes the next word, and so does a cluster that *ends* in
        // one — the fix is about where the value sits, not about ignoring the flag.
        for cmd in ["timeout -k 5s 10 rm -rf build", "env -iu HOME rm -rf build"] {
            assert_eq!(danger(cmd), Some("deletes files"), "{cmd}");
        }
        for cmd in ["timeout -k5s 10 true", "env -uFOO_u true"] {
            assert_eq!(danger(cmd), None, "this should just run: {cmd}");
        }
    }

    /// `#2317`: a value-taking flag's attached value can spell the command flag — `env
    /// -uAWS_SECRET` holds an `S`, `flock -w5sec` a `c`. Read as the command flag it carried a
    /// fragment of the value as the payload and the walk stopped before the real `-S`/`-c`, so the
    /// `rm` behind the wrapper ran with no approval card.
    #[test]
    fn a_value_flag_whose_value_spells_the_command_flag_does_not_hide_the_payload() {
        for cmd in [
            "env -uAWS_SECRET -S'rm -rf build'",
            "flock -w5sec -c'rm -rf build' /tmp/l",
        ] {
            assert_eq!(danger(cmd), Some("deletes files"), "{cmd}");
        }
        // The same spellings over ordinary work are still not a reason to stop.
        for cmd in [
            "env -uAWS_SECRET -S'echo hi'",
            "flock -w5sec -c'cargo fmt --all' /tmp/l",
        ] {
            assert_eq!(danger(cmd), None, "this should just run: {cmd}");
        }
    }

    /// `#2059`: a forced refspec is read per segment. Flattening the command put an earlier
    /// segment's `push` in front of the `git` search, so the `git push origin +main` behind the
    /// separator — `-f` spelled another way — was never classified.
    #[test]
    fn a_forced_refspec_behind_another_segment_that_mentions_push_still_stops() {
        for cmd in [
            "echo push && git push origin +main",
            "cd push; git push origin +main",
        ] {
            assert_eq!(danger(cmd), Some("rewrites published history"), "{cmd}");
        }
        // Mentioning the words is still not doing it.
        for cmd in ["echo push && git push origin main", "cd push; git status"] {
            assert_eq!(danger(cmd), None, "this should just run: {cmd}");
        }
    }

    /// `#3123`: `forced_refspec` compared the words raw, so a path to `git`, an escaped `g`, a
    /// quoted `push` or a quoted `+main` all missed — a forced refspec behind any of those
    /// spellings ran with no approval card.
    #[test]
    fn a_forced_refspec_is_read_through_the_shells_own_spelling_of_the_words() {
        for cmd in [
            "/usr/bin/git push origin +main",
            "\\git push origin +main",
            "git 'push' origin +main",
            "git push origin '+main'",
            "git push origin \"+main\"",
            "git push origin \\+main",
        ] {
            assert_eq!(danger(cmd), Some("rewrites published history"), "{cmd}");
        }
        // The unchanged control: the same spellings of a plain push are still not a forced one.
        for cmd in ["/usr/bin/git push origin main", "git 'push' origin main"] {
            assert_eq!(danger(cmd), None, "this should just run: {cmd}");
        }
    }

    /// `#3126`: the glued payload was read off the *raw* word, so a quote or a backslash the shell
    /// takes off the flag first hid the dash — the glued head was dropped, the payload read
    /// `-rf build`, and the `rm` behind it ran with no approval card.
    #[test]
    fn a_glued_shell_payload_is_read_behind_the_syntax_in_front_of_the_dash() {
        for cmd in [
            "bash \\-c\"rm -rf build\"",
            "bash '-c\"rm -rf build\"'",
            "bash \"-c'rm -rf build'\"",
        ] {
            assert_eq!(danger(cmd), Some("deletes files"), "{cmd}");
        }
        // The unchanged control: a glued payload behind a plain flag still stops.
        assert_eq!(danger("bash -c\"rm -rf build\""), Some("deletes files"));
    }

    /// `#2251`: GNU `xargs` takes `--max-lines`'s argument only attached (`--max-lines=N`), so the
    /// word after it is the program — `-e`/`--eof`/`--replace` are absent for the same reason.
    /// Read as a value flag it swallowed `rm`, `-rf` was stepped over, and `build` came back as the
    /// program, so the `rm` ran with no approval card.
    #[test]
    fn xargs_max_lines_does_not_swallow_the_program() {
        for cmd in [
            "echo a | xargs --max-lines rm -rf build",
            "echo a | xargs --max-lines=2 rm -rf build",
            // `-L` does take a separate argument, and that spelling still finds the `rm` behind it.
            "echo a | xargs -L 2 rm -rf build",
        ] {
            assert_eq!(danger(cmd), Some("deletes files"), "{cmd}");
        }
        for cmd in [
            "echo a | xargs --max-lines echo",
            "echo a | xargs --max-lines=2 echo",
        ] {
            assert_eq!(danger(cmd), None, "this should just run: {cmd}");
        }
    }

    /// `#2252`: `env -S'…'` hands `env` a command line of its own, but the line was re-classified
    /// without the `env` in front — so `env -S'--unset HOME rm -rf build'` read `HOME` as the
    /// program, and the `rm` behind `env`'s own value flag ran with no approval card.
    #[test]
    fn an_env_split_string_that_starts_with_envs_own_flags_does_not_hide_the_program() {
        for cmd in [
            "env -S'--unset HOME rm -rf build'",
            "env --split-string='--chdir /tmp rm -rf build'",
            "env -S'--unset HOME -C /tmp rm -rf build'",
        ] {
            assert_eq!(danger(cmd), Some("deletes files"), "{cmd}");
        }
        // The same split string over ordinary work is still not a reason to stop.
        for cmd in [
            "env -S'--unset HOME ls'",
            "env --split-string='--chdir /tmp cargo fmt --all'",
        ] {
            assert_eq!(danger(cmd), None, "this should just run: {cmd}");
        }
    }
}
