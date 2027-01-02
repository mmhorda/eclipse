//! The `execute_code` tool: code the model writes for one job and does not keep.
//!
//! `script` is for a program that earns a name — a workflow run again next week. `execute_code`
//! is for the other half: read these forty files and tell me which disagree, rename nine things,
//! compute a checksum. Making the model name it, write it, `chmod` it and delete it is four calls
//! and a directory it has to clean up; here it is one call that leaves nothing behind.
//!
//! **The code is a file, not an eval loop.** It is written to the scripts directory (which is
//! already the one place the agent may write an executable, mode 0700 while it exists) and run
//! through the same process path as `script`: same timeout, same process-group kill, same output
//! cap. The name is generated and the file removed afterwards, so a `execute_code` cannot collide
//! with a real script's name — and cannot be called again by name, which is the difference
//! between it and `script`.
//!
//! What it can *reach* is the point: the run has a tool bridge ([`crate::tools_bridge`]), so the
//! code can call `eclipse tool patch '{…}'` and the call is dispatched through the registry like
//! any other. A hundred edits can be a shell loop instead of a hundred round trips, each of which
//! would re-send the conversation.

use crate::tools::{call_timeout, opt_str_arg, str_arg, CallScope, Tool, ToolError};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Languages this tool will run, and the shebang each becomes.
///
/// A closed list, deliberately. The model names a language it knows rather than inventing an
/// interpreter path, and an unknown name is refused with the list rather than guessed at — the
/// one guess that would be a privilege escalation is "run this file with whatever it says".
const LANGUAGES: &[(&str, &str)] = &[
    ("sh", "#!/bin/sh"),
    ("bash", "#!/usr/bin/env bash"),
    ("python", "#!/usr/bin/env python3"),
    ("python3", "#!/usr/bin/env python3"),
    ("node", "#!/usr/bin/env node"),
];

/// The default when `language` is not given and the code names no language of its own: the one
/// interpreter a Unix host is certain to have.
const DEFAULT_LANGUAGE: &str = "sh";

/// The names this tool runs, as one sentence for a refusal.
fn language_list() -> String {
    LANGUAGES
        .iter()
        .map(|(name, _)| *name)
        .collect::<Vec<_>>()
        .join(", ")
}

/// What a `#!` line names: the interpreter, by name, and the flags it was given.
struct Declared {
    program: String,
    flags: Vec<String>,
}

/// The body of a program's `#!` line, if the first line that holds anything is one.
///
/// "The first line that holds anything", not `lines().next()`: a shebang below a blank line was
/// invisible, so the program fell to [`DEFAULT_LANGUAGE`] and ran under `sh` whatever the file
/// said — silently, with the wrong interpreter's semantics. A person reading the code means the
/// first thing in it, and line one of the file this tool writes is ours to set, so the declaration
/// is read from there.
fn declared_line(code: &str) -> Option<&str> {
    code.trim_start_matches('\u{feff}')
        .lines()
        .find(|line| !line.trim().is_empty())?
        .trim()
        .strip_prefix("#!")
        .map(str::trim)
}

/// The interpreter and the flags a program's `#!` line names.
///
/// Only a *name* is read from the line — never a path — because the one guess this tool must not
/// make is "run this file with whatever it says" ([`LANGUAGES`] is a closed list for exactly that
/// reason). `#!/usr/bin/env python3`, `#!/usr/bin/python3 -u` and `#!/usr/bin/env -S python3 -u`
/// all answer `python3`, and the flags after it are kept so the approved interpreter can be given
/// them back.
///
/// The flags are *data* from the tool argument, so they are held to the same rule as the program:
/// they are handed to an interpreter from [`LANGUAGES`], never used to pick one.
fn declared_shebang(code: &str) -> Option<Declared> {
    let mut words = declared_line(code)?.split_whitespace();
    let first = words.next()?;
    let (program, rest): (&str, Vec<&str>) = if first.rsplit('/').next() == Some("env") {
        // `env` runs the first word that is not one of its own flags (`-S`, `-i`, …) and not a
        // `VAR=value` it was asked to set; the words after that one are the interpreter's.
        let mut found = None;
        let mut rest = Vec::new();
        for word in words {
            if found.is_none() && (word.starts_with('-') || word.contains('=')) {
                continue;
            }
            match found {
                None => found = Some(word),
                Some(_) => rest.push(word),
            }
        }
        (found?, rest)
    } else {
        (first, words.collect())
    };
    Some(Declared {
        program: program.rsplit('/').next().unwrap_or(program).to_string(),
        flags: rest.into_iter().map(str::to_string).collect(),
    })
}

/// The `LANGUAGES` name an interpreter maps to, if this tool runs it.
fn approved_language(program: &str) -> Option<&'static str> {
    LANGUAGES
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(program))
        .map(|(name, _)| *name)
}

/// `#1603`: the interpreter written into the program instead of its own field.
///
/// The first non-empty line, when it says `language: <name>` (or `language = <name>`) — the shape a
/// model reaches for when it means the argument. Nothing else is read: a program is otherwise its
/// own business, and a shell program cannot start with `language:` as a command.
fn inline_language(code: &str) -> Option<&str> {
    let first = code.lines().find(|line| !line.trim().is_empty())?.trim();
    let rest = first.strip_prefix("language:").or_else(|| {
        first
            .strip_prefix("language")?
            .trim_start()
            .strip_prefix('=')
    })?;
    let name = rest.trim();
    (!name.is_empty() && !name.contains(char::is_whitespace)).then_some(name)
}

/// The language a call runs under (#1110): `language` when the caller names one, else the shebang
/// the code carries when it names a language this tool runs, else the default.
///
/// An explicit `language` still wins, as it always did — the caller naming one has stated its
/// intent. A shebang naming something outside the list is a refusal rather than a silent fall back
/// to `sh`: the caller declared an interpreter, and running the program under a different one is
/// how `import: not found` became a false claim about the machine.
fn language_for<'a>(language: Option<&'a str>, code: &'a str) -> Result<&'a str, ToolError> {
    if let Some(name) = language {
        return Ok(name);
    }
    match declared_shebang(code) {
        Some(declared) => approved_language(&declared.program).ok_or_else(|| {
            ToolError::InvalidArgs(format!(
                "the shebang names {:?}, which this tool does not run; it runs {}. Name \
                 `language` to pick one",
                declared.program,
                language_list()
            ))
        }),
        None => Ok(DEFAULT_LANGUAGE),
    }
}

/// The shebang line a language runs under.
fn shebang_of(language: &str) -> Result<&'static str, ToolError> {
    LANGUAGES
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(language))
        .map(|(_, shebang)| *shebang)
        .ok_or_else(|| {
            ToolError::InvalidArgs(format!(
                "unknown language {language:?}; this tool runs {}",
                language_list()
            ))
        })
}

/// The flags the code's own `#!` line asked for, kept only when that line names the interpreter
/// that will actually run (#1150).
///
/// `#!/bin/bash -e` under an explicit `language: "sh"` would be bash's flag set on `sh`, and a flag
/// set is part of an interpreter's contract, so an override drops it. `#!/bin/bash -e` with no
/// `language` keeps it: the caller declared the interpreter *and* what it was told.
fn flags_for(language: &str, code: &str) -> Vec<String> {
    match declared_shebang(code) {
        Some(declared) if approved_language(&declared.program) == Some(language) => declared.flags,
        _ => Vec::new(),
    }
}

/// The `#!` line to write: the approved interpreter, plus the caller's flags in the one form the
/// kernel and `env` both accept (#1150).
///
/// The kernel hands everything after the interpreter on a `#!` line to it as a **single** argument,
/// so `#!/usr/bin/env bash -e` asks for a program called `bash -e` and `#!/bin/bash -e -u` gives
/// bash one argument. `env -S` splits the words itself, which is where the flags go.
fn shebang_for(language: &str, flags: &[String]) -> Result<String, ToolError> {
    let base = shebang_of(language)?;
    if flags.is_empty() {
        return Ok(base.to_string());
    }
    for flag in flags {
        if flag.chars().any(char::is_control) {
            return Err(ToolError::InvalidArgs(format!(
                "the shebang's {flag:?} holds a control character; a `#!` line is one line"
            )));
        }
    }
    let program = base
        .strip_prefix("#!/usr/bin/env ")
        .or_else(|| base.strip_prefix("#!"))
        .unwrap_or(base);
    Ok(format!("#!/usr/bin/env -S {program} {}", flags.join(" ")))
}

/// The largest program this tool will write out. The code is a tool argument that stays in the
/// conversation, and a file that big is a job for `script`; without a ceiling the write was bounded
/// only by the model's own output limit (#866).
const MAX_CODE_BYTES: usize = 1024 * 1024;

/// How much of the program the approval card shows before it keeps only the head and the tail.
const SUMMARY_CHARS: usize = 1200;
const SUMMARY_TAIL: usize = 300;
/// How much of the argument list a card shows before it says how many there are (`#1951`).
const ARGS_ON_CARD: usize = 400;

pub struct ExecuteCode {
    /// Where the temporary file goes: the scripts directory, the one place the agent may put an
    /// executable.
    dir: PathBuf,
    /// Where the program *runs*, which is the workspace. `script` runs from its own directory
    /// because a script addresses its neighbours; inline code addresses the user's project, and
    /// a program that quietly wrote `notes.txt` into a config directory would be a surprise.
    workspace: PathBuf,
    timeout: Duration,
    max_bytes: usize,
    kill_grace: Duration,
    /// The policy `shell` enforces, so code the agent writes runs under the same containment
    /// (#550). `off` until a registry hands in the profile's own sandbox.
    sandbox: crate::sandbox::Sandbox,
    /// `#1639`: what this execution may call, from `[tools] compose`. The card names it and the
    /// bridge grants it; nothing else about the run changes.
    compose: crate::tools_compose::Compose,
}

impl ExecuteCode {
    pub fn new(
        dir: PathBuf,
        workspace: PathBuf,
        timeout: Duration,
        max_bytes: usize,
        kill_grace: Duration,
    ) -> Self {
        Self {
            dir,
            workspace,
            timeout,
            max_bytes,
            kill_grace,
            sandbox: crate::sandbox::Sandbox::off(),
            compose: crate::tools_compose::Compose::default_safe(),
        }
    }

    /// `#1639`: what a script run by this tool may call without a second card.
    pub fn with_compose(mut self, compose: crate::tools_compose::Compose) -> Self {
        self.compose = compose;
        self
    }

    /// Run this tool's code under the same sandbox the `shell` tool got (#550).
    pub fn with_sandbox(mut self, sandbox: crate::sandbox::Sandbox) -> Self {
        self.sandbox = sandbox;
        self
    }

    /// Where the file goes, and what to call it. A generated name so that two runs cannot
    /// collide and so that the leftovers of a killed run cannot be mistaken for a script.
    fn target(&self) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::{SystemTime, UNIX_EPOCH};
        // A counter as well as the clock (#866): two calls in the same clock tick — parallel tool
        // calls, or a coarse clock — generated one name, and `create_new` then refused the second
        // with `EEXIST` instead of writing it.
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let serial = NEXT.fetch_add(1, Ordering::Relaxed);
        self.dir
            .join(format!(".exec-{}-{nanos}-{serial}.sh", std::process::id()))
    }
}

/// The code without the `#!` line it carries: the line written above it is the one that runs, and
/// a second `#!` inside the file would only be a comment to the interpreter.
fn body_of(code: &str) -> &str {
    let code = code.trim_start_matches('\u{feff}');
    let mut offset = 0;
    for line in code.split_inclusive('\n') {
        let text = line.trim_end_matches(['\n', '\r']);
        if text.trim().is_empty() {
            offset += line.len();
            continue;
        }
        if text.trim_start().starts_with("#!") {
            return &code[offset + line.len()..];
        }
        break;
    }
    code
}

/// The file to run: the shebang for `language` — with the flags the caller's own `#!` named — then
/// the code, ending in a newline.
fn script_text(language: &str, code: &str) -> Result<String, ToolError> {
    let shebang = shebang_for(language, &flags_for(language, code))?;
    let mut text = String::with_capacity(shebang.len() + code.len() + 2);
    text.push_str(&shebang);
    text.push('\n');
    // A `#!` the caller wrote is not repeated: the shebang above is the one that runs.
    text.push_str(body_of(code));
    if !text.ends_with('\n') {
        text.push('\n');
    }
    Ok(text)
}

/// A short fingerprint of the code, so a card and a transcript name the same text without printing
/// a megabyte of it.
fn digest(code: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    code.hash(&mut hasher);
    format!("{:08x}", hasher.finish() as u32)
}

/// The code as the approval card shows it: whole while it is short, else its head and its tail with
/// the cut named. Control characters are dropped so a card cannot be driven by what the model wrote.
///
/// `#2769`: the filter built a `String` and then a `Vec<char>` over the **whole** argument before
/// the first character was cut, and `describe_call` runs before `call_scoped`'s `MAX_CODE_BYTES`
/// check — so a megabyte argument was copied twice for a card that shows fifteen hundred
/// characters. Now the head and the tail are counted and collected on their own and only the
/// characters between them are counted, never kept.
fn shown_code(code: &str) -> String {
    let clean = |c: &char| matches!(*c, '\n' | '\t') || !c.is_control();
    let shown = SUMMARY_CHARS + SUMMARY_TAIL;
    let mut head = String::new();
    let mut tail = std::collections::VecDeque::new();
    let mut total = 0usize;
    for c in code.chars().filter(clean) {
        if total < SUMMARY_CHARS {
            head.push(c);
        } else {
            if tail.len() == SUMMARY_TAIL {
                tail.pop_front();
            }
            tail.push_back(c);
        }
        total += 1;
    }
    if total <= shown {
        let mut whole = head;
        whole.extend(tail);
        return whole.trim_end().to_string();
    }
    // The characters the card cut: everything after the head and before the tail it kept.
    let tail: String = tail.into_iter().collect();
    format!(
        "{}\n… {} chars not shown …\n{}",
        head.trim_end(),
        total - shown,
        tail.trim_start()
    )
}

/// The arguments the card shows, or nothing when the program runs with none (`#1951`).
///
/// JSON, because that is what the call carried: quoting is what keeps `["/data", "-rf"]` from
/// reading as the single argument `/data -rf`. A list too long for a card is cut, and the item count
/// stays, so a cut list cannot read as the whole one.
///
/// `#3127`: stream into a bounded `fmt::Write` sink so a huge `args` array never allocates its full
/// serialized JSON string before slicing to `ARGS_ON_CARD`.
fn shown_args(args: &Value) -> String {
    struct CappedWriter {
        out: String,
        chars: usize,
        limit: usize,
        truncated: bool,
    }

    impl std::fmt::Write for CappedWriter {
        fn write_str(&mut self, s: &str) -> std::fmt::Result {
            for ch in s.chars() {
                if self.chars == self.limit {
                    self.truncated = true;
                    return Err(std::fmt::Error);
                }
                self.out.push(ch);
                self.chars += 1;
            }
            Ok(())
        }
    }

    let listed = match args.get("args") {
        None | Some(Value::Null) => return String::new(),
        Some(Value::Array(items)) if items.is_empty() => return String::new(),
        Some(value) => value,
    };
    let mut cap = CappedWriter {
        out: String::with_capacity(ARGS_ON_CARD.min(256)),
        chars: 0,
        limit: ARGS_ON_CARD,
        truncated: false,
    };
    let _ = std::fmt::write(&mut cap, format_args!("{listed}"));
    let items = listed.as_array().map_or(1, Vec::len);
    if cap.truncated {
        format!(" with arguments {} … [{items} item(s)]", cap.out)
    } else {
        format!(" with arguments {}", cap.out)
    }
}

#[async_trait]
impl Tool for ExecuteCode {
    fn name(&self) -> &str {
        "execute_code"
    }

    /// `#1271`: the paths the program names. A heredoc that writes a file is a write, and the
    /// judge has to be able to see where it lands.
    ///
    /// `#1603`: the literals it names, not the words it is made of. See
    /// [`crate::tools::path_facts_from_literals`].
    fn facts(&self, args: &Value) -> Vec<String> {
        match args.get("code").and_then(Value::as_str) {
            Some(code) => crate::tools::path_facts_from_literals(&self.workspace, code),
            None => Vec::new(),
        }
    }

    fn description(&self) -> &str {
        "Run a short program you write here, in a temporary file that is deleted afterwards. For \
         work a loop does better than many tool calls: read forty files look for those that \
         disagree, rename nine, compute something. Repetitive multi-step tool work belongs in one \
         of these, not in fifty calls. The code reaches tools with `eclipse tool <name> '{json}'` \
         — the tools `[tools] compose` grants, which the approval card names, and those run \
         without asking again because the card already did. A tool outside that grant is refused \
         and the script carries on; writes that outlive the run (skills, cron, memory writes) are \
         never granted. Use `script` instead when the program should exist again next time. \
         Each run is bounded by `[tools] shell_timeout_secs`: pass `timeout` (whole seconds, \
         capped at that) to ask for less."
    }

    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{
            "code":{"type":"string","description":"The program. A shebang is optional: one this tool runs picks the interpreter, its flags are kept, and the line for `language` is written above the code. Without a shebang and without `language` the code runs under `sh`, so anything that is not shell says so: \"language\": \"python3\" — or \"node\" for JavaScript."},
            "language":{"type":"string","description":"sh (default), bash, python, python3 or node."},
            "args":{"type":"array","items":{"type":"string"},"description":"Arguments passed to the program."},
            "timeout":{"type":"number","description":"Seconds this run may take before it is stopped (whole seconds, capped by `[tools] shell_timeout_secs`)."}
        },"required":["code"]})
    }

    fn describe_call(&self, args: &Value) -> String {
        let code = args["code"].as_str().unwrap_or("");
        // The card names the interpreter that will actually run, which is the shebang's when the
        // caller did not name a language (#1110). A shebang this tool refuses still reads as the
        // default here — `call_scoped` is where the refusal belongs, with its list.
        let language = language_for(args["language"].as_str(), code).unwrap_or(DEFAULT_LANGUAGE);
        let lines = code.lines().count();
        let chars = code.chars().count();
        // The program, not its first line (#866): `import os` followed by forty lines of anything
        // used to be what a person approved, with the rest behind an ellipsis. Long code keeps its
        // head and its tail, and the hash names the exact text that was approved.
        //
        // `#1639`: the card names the **grant**, not a call count — how many calls a script will
        // make is not knowable before it runs — and `shell` is called out on its own line, because
        // one card that green-lights a program is the largest thing this grants.
        //
        // `#1951`: `args` is shown too. `rm -rf "$1"` with `["/data"]` and the same line with no
        // arguments are two different programs, and a card that approved only the first reading of
        // one was not a card the person could judge.
        format!(
            "execute_code {language}: {lines} line(s), {chars} chars, {}{} —\n{}\n{}",
            digest(code),
            shown_args(args),
            self.compose.card(),
            shown_code(code)
        )
    }

    async fn call(&self, _args: Value) -> Result<String, ToolError> {
        Err(ToolError::Failed(
            "execute_code needs the registry, to answer the code's tool calls; it only runs \
             inside a run"
                .into(),
        ))
    }

    async fn call_scoped(&self, args: Value, scope: &CallScope<'_>) -> Result<String, ToolError> {
        let code = str_arg(&args, "code")?;
        let timeout = call_timeout(&args, self.timeout)?;
        if code.trim().is_empty() {
            return Err(ToolError::InvalidArgs("`code` is empty".into()));
        }
        // `#1603`: the interpreter declared *inside* the program instead of beside it. A local
        // model wrote `language: python3` as the first line of `code` and the program ran under
        // `sh`, failing with `import: not found` — a message about the wrong language. Naming it
        // back costs one round trip; running python as shell costs the same round trip and teaches
        // nothing.
        if let Some(named) = inline_language(code) {
            return Err(ToolError::InvalidArgs(format!(
                "the program's first line declares its interpreter ({named:?}). `execute_code` \
                 takes `language` as its own field, so that line is part of the program and would \
                 run under {DEFAULT_LANGUAGE:?}. Pass \"language\": {named:?} beside `code` and \
                 drop the line"
            )));
        }
        // The program rides in the tool argument and in the conversation, so it is bounded here
        // rather than by whatever the model's own output limit happens to be (#866).
        if code.len() > MAX_CODE_BYTES {
            return Err(ToolError::InvalidArgs(format!(
                "`code` is {} bytes, over the {MAX_CODE_BYTES}-byte limit for `execute_code`. Write \
                 the program to a file with `write_file` and run it with `script`",
                code.len()
            )));
        }
        // `#2015`: `args["language"].as_str()` read a wrong type as *absent*, so
        // `"language": ["python3"]` ran the program under `sh` and reported success. Every other
        // field here refuses a mistyped value, and `opt_str_arg` is the same refusal.
        let language = language_for(opt_str_arg(&args, "language")?, code)?;
        // A wrong type is refused, not dropped: `{"args": ["a", 7]}` used to run with only `["a"]`
        // and `{"args": "x"}` with none, and both reported success. Every other field in this file
        // refuses the same way.
        let script_args: Vec<String> = match args.get("args") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(items)) => items
                .iter()
                .map(|v| {
                    v.as_str().map(str::to_string).ok_or_else(|| {
                        ToolError::InvalidArgs("`args` must be a list of strings".into())
                    })
                })
                .collect::<Result<_, _>>()?,
            Some(_) => {
                return Err(ToolError::InvalidArgs(
                    "`args` must be a list of strings".into(),
                ))
            }
        };
        let text = script_text(language, code)?;
        // The line that will run, as written — flags included, since they are part of what ran.
        let shebang = text.lines().next().unwrap_or_default().to_string();

        std::fs::create_dir_all(&self.dir)
            .map_err(|e| ToolError::Failed(format!("cannot create {}: {e}", self.dir.display())))?;
        // The bridge is bound before the file is written (#779). Bound after, a `Bridge::bind`
        // failure returned through `?` and left the executable it had already written behind —
        // an executable in the scripts directory that `script` listing then described.
        let bridge = crate::tools_bridge::Bridge::bind()?;
        let path = self.target();
        write_private(&path, &text)?;
        // Removed when this scope ends however it ends — `?` on a refusal, a panic, or the call
        // future being dropped by a cancelled turn. The explicit `remove_file` after the `.await`
        // only ran when the call returned (#874), and a cancelled `execute_code` left a `0700`
        // executable in a directory that is on `PATH`.
        let _temp = TempFile(path.clone());

        // The same policy `shell` gets, planned against the directory the code will run in
        // (#550): under `fs` this either wraps the run in bubblewrap or refuses, and under
        // `process` it scopes the process tree. A retry after `ETXTBSY` rebuilds this plan.
        let argv: Vec<std::ffi::OsString> =
            script_args.iter().map(std::ffi::OsString::from).collect();
        // The bridge is bound before the plan so the run can mount its directory: under
        // `shell_isolate = "fs"` the child gets a fresh `/tmp` and would not see it (#550).
        let plan = self.sandbox.plan_with(
            path.as_os_str(),
            &argv,
            &self.workspace,
            &[bridge.dir().to_path_buf()],
        );
        let plan = plan?;
        // `#1639`: the licence this execution hands its script. It exists only when a **person**
        // paid for it — this call's own card, or the licence the execution that made this call
        // already held (a script calling `execute_code` from inside itself). An execution that ran
        // without a card (`execute_code = "allow"`, `/yolo`) passes `None` down, so its nested
        // calls fall back to their own policies and a gated one is refused exactly as before.
        let licence = (scope.authority.person || scope.authority.licence.is_some()).then_some(
            crate::tools_compose::Licence {
                compose: &self.compose,
            },
        );
        let inner = CallScope {
            approver: scope.approver,
            run: scope.run,
            registry: scope.registry,
            call_id: scope.call_id,
            authority: crate::tools::Authority {
                // The script's own calls are not approved one by one: the licence is the approval.
                person: false,
                licence,
            },
        };
        // Built inside the closure, not before it: a start refused with `ETXTBSY` is retried, and
        // the retry needs a fresh `Command` (#740).
        let out = crate::tools_bridge::run_with_bridge(
            || {
                let mut cmd = tokio::process::Command::new(&plan.program);
                cmd.args(&plan.args);
                cmd.current_dir(&self.workspace);
                crate::tools_script::apply_env(&mut cmd, &self.dir);
                cmd
            },
            &bridge,
            self.max_bytes,
            timeout,
            self.kill_grace,
            &self.sandbox,
            &inner,
        )
        .await?;
        // `#1110`: the result names the interpreter that ran. A program started under one it did
        // not expect fails in that language's terms (`import: not found`), and the reader — often
        // the model, not the person who saw the card — has no other way to tell that from a broken
        // program. One line, and the ambiguity is gone.
        Ok(format!("ran under {shebang}\n{out}"))
    }
}

/// The program file, removed when it goes out of scope.
///
/// `Drop` is the only hook that runs on every path — a return, a `?`, a panic and a dropped future —
/// and a dropped future is what a cancelled turn does.
struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Write an executable that nobody else can read. Mode 0700 from the moment it exists: `write`
/// then `chmod` leaves a window in which the file is world-readable (#779 — and `set_permissions`
/// that follows `create_new` is exactly that window, since `create_new` takes the umask).
fn write_private(path: &Path, text: &str) -> Result<(), ToolError> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o700);
    }
    let mut file = options
        .open(path)
        .map_err(|e| ToolError::Failed(format!("cannot create {}: {e}", path.display())))?;
    // `#1645`: the file exists from the line above, so a failed write has to take it with it. The
    // caller's `TempFile` guard is built after this returns, and its `?` used to leave a `0700`
    // executable in the scripts directory — the leak that guard was added to stop (#874).
    if let Err(e) = file.write_all(text.as_bytes()) {
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(ToolError::Failed(format!(
            "cannot write {}: {e}",
            path.display()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(dir: &Path) -> ExecuteCode {
        ExecuteCode::new(
            dir.to_path_buf(),
            dir.to_path_buf(),
            Duration::from_secs(20),
            64 * 1024,
            Duration::from_millis(500),
        )
    }

    /// `#1645`: whatever way the write fails, it leaves no executable behind. The file exists from
    /// the `create_new` that `write_private` opens, so a `?` out of it used to leave a mode-`0700`
    /// script in the scripts directory — the leak `TempFile` was added to stop (#874).
    #[test]
    fn a_failed_write_leaves_no_executable_behind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".exec-probe.sh");
        std::fs::write(&path, "old").unwrap();
        assert!(
            write_private(&path, "new").is_err(),
            "`create_new` refuses a file that is already there"
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "old",
            "and the refusal leaves what was there alone"
        );
        std::fs::remove_file(&path).unwrap();
        let gone = dir.path().join("no-such-dir").join(".exec-probe.sh");
        assert!(write_private(&gone, "new").is_err());
        assert!(
            !gone.exists(),
            "a write that never opened a file leaves none"
        );
    }

    fn scope<'a>(
        registry: &'a crate::tools::ToolRegistry,
        run: &'a crate::tools::RunScope,
        approver: &'a dyn crate::tools::Approver,
    ) -> CallScope<'a> {
        CallScope {
            approver,
            run,
            registry,
            call_id: None,
            authority: Default::default(),
        }
    }

    /// A tool a grant can name, standing in for `read_file` or anything else (`#1639`).
    struct Named(&'static str);

    #[async_trait::async_trait]
    impl crate::tools::Tool for Named {
        fn name(&self) -> &str {
            self.0
        }
        fn description(&self) -> &str {
            "named"
        }
        fn parameters(&self) -> serde_json::Value {
            json!({"type":"object"})
        }
        async fn call(&self, _args: serde_json::Value) -> Result<String, crate::tools::ToolError> {
            Ok(format!("{} ran", self.0))
        }
    }

    /// Counts the cards a run puts in front of a person, and answers them as the person would.
    struct Cards(std::sync::atomic::AtomicUsize);

    #[async_trait::async_trait]
    impl crate::tools::Approver for Cards {
        async fn decide(&self, _call: &crate::approvals::Pending) -> crate::approvals::Decision {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            crate::approvals::Decision::Allow
        }
    }

    /// A program that speaks the bridge protocol over the socket, as `eclipse tool` does.
    ///
    /// Written in Python because the point of the test is the *protocol and the grant*, not the
    /// client: this is the same one-JSON-line-each-way the CLI implements, and it keeps the test
    /// free of a built `eclipse` binary.
    const BRIDGE_CLIENT: &str = r#"
import json, os, socket

def call(name, args):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.connect(os.environ["ECLIPSE_TOOL_SOCKET"])
    s.sendall((json.dumps({"name": name, "arguments": args}) + "\n").encode())
    buf = b""
    while not buf.endswith(b"\n"):
        chunk = s.recv(65536)
        if not chunk:
            break
        buf += chunk
    s.close()
    return json.loads(buf.decode())
"#;

    /// `#1639`: a script calling an in-grant tool gets **one card in total** — the execution's own —
    /// and the call inside it runs instead of being refused. Before the licence this call could not
    /// run at all: a scripted call has nowhere to pause, so a gated tool was refused outright.
    #[tokio::test]
    async fn a_script_calling_an_in_grant_tool_gets_one_card_in_total() {
        let dir = tempfile::tempdir().unwrap();
        let mut registry = crate::tools::ToolRegistry::new(4096);
        registry.register(
            std::sync::Arc::new(Named("read_file")),
            crate::config::Policy::Ask,
        );
        registry.register(
            std::sync::Arc::new(tool(dir.path())),
            crate::config::Policy::Ask,
        );
        let run = crate::tools::RunScope::default();
        let cards = Cards(std::sync::atomic::AtomicUsize::new(0));
        let code = format!(
            r#"{BRIDGE_CLIENT}
answer = call("read_file", {{"path": "notes.txt"}})
print("granted:" + json.dumps(answer))
"#
        );
        let out = registry
            .dispatch_scoped(
                "execute_code",
                &json!({"code": code, "language": "python3"}).to_string(),
                &cards,
                None,
                &run,
            )
            .await;
        assert!(!out.is_error, "{}", out.output);
        assert!(
            out.output.contains("granted:{\"ok\": true"),
            "the in-grant call ran: {}",
            out.output
        );
        assert!(out.output.contains("read_file ran"), "{}", out.output);
        assert_eq!(
            cards.0.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "one card for the execution, and none for the call inside it: {}",
            out.output
        );
    }

    /// `#1639` decision 3: an out-of-grant call is refused, the refusal names the tool, and **the
    /// script carries on** — a batch rename should skip one out-of-scope file, not die.
    #[tokio::test]
    async fn an_out_of_grant_call_is_refused_and_the_script_carries_on() {
        let dir = tempfile::tempdir().unwrap();
        let mut registry = crate::tools::ToolRegistry::new(4096);
        registry.register(
            std::sync::Arc::new(Named("web_search")),
            crate::config::Policy::Allow,
        );
        registry.register(
            std::sync::Arc::new(tool(dir.path())),
            crate::config::Policy::Ask,
        );
        let run = crate::tools::RunScope::default();
        let cards = Cards(std::sync::atomic::AtomicUsize::new(0));
        let code = format!(
            r#"{BRIDGE_CLIENT}
answer = call("web_search", {{"query": "x"}})
print("refused:" + json.dumps(answer))
print("after")
"#
        );
        let out = registry
            .dispatch_scoped(
                "execute_code",
                &json!({"code": code, "language": "python3"}).to_string(),
                &cards,
                None,
                &run,
            )
            .await;
        assert!(!out.is_error, "{}", out.output);
        assert!(
            out.output.contains("refused:{\"ok\": false"),
            "the call was refused: {}",
            out.output
        );
        assert!(
            out.output.contains("`web_search`"),
            "the refusal names the tool: {}",
            out.output
        );
        assert!(
            out.output.contains("after"),
            "the script carried on: {}",
            out.output
        );
        assert!(
            !out.output.contains("web_search ran"),
            "and the tool did not run: {}",
            out.output
        );
        assert_eq!(
            cards.0.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "still one card: the refusal is not a prompt"
        );
    }

    /// `#1639` decision 5: an execution that ran **without a card** hands its script no licence, so
    /// a gated call inside it still reaches the gate — and a gate that is a script has nowhere to
    /// pause, so it is refused exactly as it was before the feature. Otherwise a blanket
    /// `execute_code = "allow"` would turn one rule into "everything the execution can reach".
    #[tokio::test]
    async fn an_execution_without_a_card_hands_its_script_no_licence() {
        /// Nobody can answer from inside a script: the gate is consulted and says so.
        struct Defers(std::sync::atomic::AtomicUsize);

        #[async_trait::async_trait]
        impl crate::tools::Approver for Defers {
            async fn decide(
                &self,
                _call: &crate::approvals::Pending,
            ) -> crate::approvals::Decision {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                crate::approvals::Decision::Defer
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let mut registry = crate::tools::ToolRegistry::new(4096);
        registry.register(
            std::sync::Arc::new(Named("read_file")),
            crate::config::Policy::Ask,
        );
        // `Allow` for `execute_code` itself: no card is shown, so nothing licenses the script.
        registry.register(
            std::sync::Arc::new(tool(dir.path())),
            crate::config::Policy::Allow,
        );
        let run = crate::tools::RunScope::default();
        let asked = Defers(std::sync::atomic::AtomicUsize::new(0));
        let code = format!(
            r#"{BRIDGE_CLIENT}
answer = call("read_file", {{"path": "notes.txt"}})
print("answer:" + json.dumps(answer))
"#
        );
        let out = registry
            .dispatch_scoped(
                "execute_code",
                &json!({"code": code, "language": "python3"}).to_string(),
                &asked,
                None,
                &run,
            )
            .await;
        assert!(!out.is_error, "{}", out.output);
        assert_eq!(
            asked.0.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "without a licence the nested call still reaches the gate, which is today's behaviour"
        );
        assert!(
            out.output.contains("answer:{\"ok\": false"),
            "and there it is refused: {}",
            out.output
        );
        assert!(
            out.output.contains("cannot wait"),
            "with the reason `#453` established: {}",
            out.output
        );
        assert!(
            !out.output.contains("read_file ran"),
            "the tool did not run: {}",
            out.output
        );
    }

    /// The card names the grant, not a count — and `shell` gets its own line, because one card that
    /// green-lights a program is the largest thing this feature hands over (`#1639` decision 4).
    #[test]
    fn the_approval_card_names_the_grant_and_calls_out_shell() {
        let dir = tempfile::tempdir().unwrap();
        let card = tool(dir.path()).describe_call(&json!({"code": "echo hi"}));
        assert!(card.contains("may call without another card"), "{card}");
        assert!(card.contains("read_file"), "{card}");
        assert!(
            card.lines().any(|line| line.starts_with("shell: yes")),
            "{card}"
        );
        assert!(
            card.contains("echo hi"),
            "and still shows the program: {card}"
        );

        let narrowed = tool(dir.path()).with_compose(
            crate::tools_compose::Compose::resolve(&["read_file".to_string(), "patch".to_string()])
                .0,
        );
        let card = narrowed.describe_call(&json!({"code": "echo hi"}));
        assert!(
            card.lines().any(|line| line.starts_with("shell: no")),
            "a grant without shell says so: {card}"
        );
    }

    /// `#1110`: an explicit `language` still wins — the caller has stated its intent, and the
    /// `#!` it wrote is not repeated because the shebang above is the one that runs.
    #[test]
    fn an_explicit_language_wins_over_the_code_shebang() {
        assert_eq!(
            script_text("sh", "echo hi").unwrap(),
            "#!/bin/sh\necho hi\n"
        );
        assert_eq!(
            script_text("python", "print(1)").unwrap(),
            "#!/usr/bin/env python3\nprint(1)\n"
        );
        assert_eq!(
            script_text("sh", "#!/bin/bash\necho hi").unwrap(),
            "#!/bin/sh\necho hi\n"
        );
        assert_eq!(
            language_for(Some("sh"), "#!/usr/bin/env python3\nprint(1)").unwrap(),
            "sh"
        );
    }

    /// `#1150`: the flags on the shebang are part of the interpreter's contract — `#!/bin/bash -e`
    /// stops on the first error and `-u` on `python3` unbuffers — and they used to be dropped, so a
    /// script that asked for `-e` carried on after a failure. The kernel gives the interpreter one
    /// argument, so the flags are written through `env -S`.
    #[test]
    fn the_flags_a_shebang_names_are_kept_for_that_interpreter() {
        assert_eq!(
            script_text("bash", "#!/bin/bash -eu\necho hi").unwrap(),
            "#!/usr/bin/env -S bash -eu\necho hi\n"
        );
        assert_eq!(
            script_text("python3", "#!/usr/bin/env -S python3 -u\nprint(1)").unwrap(),
            "#!/usr/bin/env -S python3 -u\nprint(1)\n"
        );
        // An explicit `language` is not handed another interpreter's flags.
        assert_eq!(
            script_text("sh", "#!/bin/bash -e\necho hi").unwrap(),
            "#!/bin/sh\necho hi\n"
        );
    }

    /// `#1150`: and the flag reaches the interpreter, not just the file. `false` under a dropped
    /// `-e` let the next line run and the whole program report success.
    #[tokio::test]
    async fn a_shebang_flag_stops_the_program_the_way_it_asks() {
        let dir = tempfile::tempdir().unwrap();
        let registry = crate::tools::ToolRegistry::new(4096);
        let run = crate::tools::RunScope::default();
        let s = scope(&registry, &run, &crate::tools::AllowAll);
        let out = tool(dir.path())
            .call_scoped(
                json!({"code": "#!/bin/sh -e\nfalse\necho should-not-print"}),
                &s,
            )
            .await
            .unwrap();
        assert!(
            !out.contains("should-not-print"),
            "`-e` was dropped and the program carried on: {out}"
        );
        assert!(out.contains("exit code: 1"), "{out}");
        assert!(
            out.contains("ran under #!/usr/bin/env -S /bin/sh -e"),
            "{out}"
        );
    }

    /// `#1150`: a shebang below a blank line was invisible — the program then ran as `sh` whatever
    /// the file said. The first line that holds anything is the declaration.
    #[test]
    fn a_shebang_below_a_blank_line_is_still_the_declaration() {
        assert_eq!(
            language_for(None, "\n#!/usr/bin/env python3\nprint(1)").unwrap(),
            "python3"
        );
        assert_eq!(
            script_text("python3", "\n#!/usr/bin/env python3\nprint(1)").unwrap(),
            "#!/usr/bin/env python3\nprint(1)\n"
        );
    }

    /// `#1110`: the other half of that rule. With no `language`, a shebang the tool runs *is* the
    /// declaration — today it was stripped and the program ran under `sh` anyway.
    #[test]
    fn a_shebang_names_the_language_when_the_caller_does_not() {
        for (code, want) in [
            ("#!/usr/bin/env python3\nprint(1)", "python3"),
            ("#!/usr/bin/python3 -u\nprint(1)", "python3"),
            ("#!/usr/bin/env -S python3 -u\nprint(1)", "python3"),
            ("#!/usr/bin/python\nprint(1)", "python"),
            ("#!/bin/bash -eu\necho hi", "bash"),
            ("#!/bin/sh\necho hi", "sh"),
            ("\u{feff}#!/usr/bin/env python3\nprint(1)", "python3"),
            // No shebang and no language: the default the constant was chosen for.
            ("echo hi", "sh"),
        ] {
            assert_eq!(language_for(None, code).unwrap(), want, "for {code:?}");
        }
    }

    /// `#1110`: a shebang outside the list is refused with the list. The security property is the
    /// same one `LANGUAGES` exists for — "run this file with whatever it says" is the guess that
    /// would be an escalation — so the refusal names what it does run and asks for `language`.
    #[test]
    fn an_unapproved_shebang_is_refused_with_the_list_rather_than_run_as_sh() {
        let e = language_for(None, "#!/usr/bin/perl\nprint 1")
            .unwrap_err()
            .to_string();
        assert!(e.contains("perl") && e.contains("does not run"), "{e}");
        assert!(e.contains("python3"), "the list is the fix: {e}");
    }

    /// `#1603`: the interpreter written as the program's first line is named back, not run as shell.
    ///
    /// The reported session's first call carried `language: python3` as the first line of `code`,
    /// and the reply was `/bin/sh: import: not found` — a message about the wrong language.
    #[test]
    fn a_language_line_inside_the_program_is_named_back() {
        assert_eq!(
            inline_language("language: python3\nimport re"),
            Some("python3")
        );
        assert_eq!(inline_language("\n  language = node\n"), Some("node"));
        // Nothing else is read: a real program, and a directive with nothing after it.
        assert_eq!(inline_language("import re\nlanguage: python3"), None);
        assert_eq!(inline_language("language:\nprint(1)"), None);
        assert_eq!(inline_language("echo hi"), None);
    }

    /// `#1603`: and the call is refused with that sentence, rather than run under the default.
    #[tokio::test]
    async fn a_program_that_declares_its_interpreter_inline_is_refused_with_the_fix() {
        let dir = tempfile::tempdir().unwrap();
        let registry = crate::tools::ToolRegistry::new(4096);
        let run = crate::tools::RunScope::default();
        let s = scope(&registry, &run, &crate::tools::AllowAll);
        let e = tool(dir.path())
            .call_scoped(
                json!({"code": "language: python3\nimport re\nprint(re.S)}"}),
                &s,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("python3"),
            "the name it gave is handed back: {e}"
        );
        assert!(
            e.contains("\"language\": \"python3\""),
            "the fix is spelled out: {e}"
        );
        assert!(e.contains("sh"), "it says what would have run: {e}");
    }

    /// `#1110`: and it really runs under the interpreter the shebang named, with the result saying
    /// which one that was.
    #[tokio::test]
    async fn a_shebang_runs_and_the_result_names_the_interpreter() {
        let dir = tempfile::tempdir().unwrap();
        let registry = crate::tools::ToolRegistry::new(4096);
        let run = crate::tools::RunScope::default();
        let s = scope(&registry, &run, &crate::tools::AllowAll);
        let out = tool(dir.path())
            .call_scoped(
                json!({"code": "#!/usr/bin/env python3\nprint('python ran')"}),
                &s,
            )
            .await
            .unwrap();
        assert!(out.contains("ran under #!/usr/bin/env python3"), "{out}");
        assert!(
            out.contains("python ran"),
            "the program ran under python: {out}"
        );
        // The default is unchanged for the case it was chosen for: no shebang, no language.
        let out = tool(dir.path())
            .call_scoped(json!({"code": "echo shell ran"}), &s)
            .await
            .unwrap();
        assert!(out.contains("ran under #!/bin/sh"), "{out}");
        assert!(out.contains("shell ran"), "{out}");
    }

    /// `#1270`: JavaScript is the language a model reaches for when the artifact is a page — to
    /// check its inline script or run a headless simulation of it — and it was not on the list, so
    /// one check cost five calls and three approval cards.
    #[test]
    fn node_is_an_approved_language_with_its_own_shebang() {
        assert_eq!(
            script_text("node", "console.log(1)").unwrap(),
            "#!/usr/bin/env node\nconsole.log(1)\n"
        );
        assert_eq!(
            language_for(None, "#!/usr/bin/env node\nconsole.log(1)").unwrap(),
            "node"
        );
        assert!(
            language_list().contains("node"),
            "the list names it: {}",
            language_list()
        );
        // The list stays closed, and the refusal keeps naming what it does run.
        let e = script_text("perl", "print 1").unwrap_err().to_string();
        assert!(e.contains("node"), "{e}");
    }

    /// `#1270`: and the program really runs under node, with the result saying which interpreter
    /// did it — including when the caller names no `language` and the shebang is the declaration.
    #[tokio::test]
    async fn a_node_program_runs_and_the_result_names_the_interpreter() {
        if std::process::Command::new("node")
            .arg("--version")
            .output()
            .map(|o| !o.status.success())
            .unwrap_or(true)
        {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let registry = crate::tools::ToolRegistry::new(4096);
        let run = crate::tools::RunScope::default();
        let s = scope(&registry, &run, &crate::tools::AllowAll);
        let out = tool(dir.path())
            .call_scoped(
                json!({"language": "node", "code": "console.log('node-js-ran')"}),
                &s,
            )
            .await
            .unwrap();
        assert!(out.contains("ran under #!/usr/bin/env node"), "{out}");
        assert!(out.contains("node-js-ran"), "{out}");
        let out = tool(dir.path())
            .call_scoped(
                json!({"code": "#!/usr/bin/env node\nconsole.log('declared node ran')"}),
                &s,
            )
            .await
            .unwrap();
        assert!(out.contains("ran under #!/usr/bin/env node"), "{out}");
        assert!(out.contains("declared node ran"), "{out}");
    }

    #[test]
    fn an_unknown_language_is_refused_with_the_list_rather_than_guessed() {
        let e = script_text("ruby", "puts 1").unwrap_err().to_string();
        assert!(e.contains("unknown language"), "{e}");
        assert!(e.contains("python3"), "the list is the fix: {e}");
    }

    #[tokio::test]
    async fn a_wrongly_typed_args_field_is_refused_not_dropped() {
        // `filter_map` used to drop the non-string and run anyway (#791): the program then ran
        // with fewer arguments than the model asked for, and reported success.
        let dir = tempfile::tempdir().unwrap();
        let registry = crate::tools::ToolRegistry::new(4096);
        let run = crate::tools::RunScope::default();
        let s = scope(&registry, &run, &crate::tools::AllowAll);
        let e = tool(dir.path())
            .call_scoped(json!({"code": "echo \"$@\"", "args": ["a", 7]}), &s)
            .await
            .unwrap_err();
        assert!(e.to_string().contains("list of strings"), "{e}");
        let e = tool(dir.path())
            .call_scoped(json!({"code": "echo hi", "args": "x"}), &s)
            .await
            .unwrap_err();
        assert!(e.to_string().contains("list of strings"), "{e}");
    }

    /// `#2015`: `language` was read with `.as_str()`, so a list or a number read as *absent* and the
    /// program ran under `sh` — the wrong interpreter, and reported as success.
    #[tokio::test]
    async fn a_wrongly_typed_language_is_refused_not_read_as_absent() {
        let dir = tempfile::tempdir().unwrap();
        let registry = crate::tools::ToolRegistry::new(4096);
        let run = crate::tools::RunScope::default();
        let s = scope(&registry, &run, &crate::tools::AllowAll);
        for wrong in [json!(123), json!(["python3"])] {
            let e = tool(dir.path())
                .call_scoped(json!({"code": "print(1)", "language": wrong}), &s)
                .await
                .unwrap_err();
            assert!(
                e.to_string().contains("`language` must be a string"),
                "a mistyped language is refused, not run as sh: {e}"
            );
        }
    }

    /// `#1951`: the card showed the program but not the arguments it would run with, so
    /// `rm -rf "$1"` with `["/data"]` was approved as the harmless reading of the same line.
    #[test]
    fn the_card_shows_the_arguments_the_program_will_run_with() {
        let dir = tempfile::tempdir().unwrap();
        let card = tool(dir.path()).describe_call(&json!({
            "code": "rm -rf \"$1\"",
            "args": ["/data", "--now"]
        }));
        assert!(card.contains("with arguments"), "{card}");
        assert!(card.contains("\"/data\""), "{card}");
        assert!(card.contains("--now"), "{card}");
        // A program with no arguments says nothing about them, rather than naming an empty list.
        let plain = tool(dir.path()).describe_call(&json!({"code": "echo hi"}));
        assert!(!plain.contains("with arguments"), "{plain}");
    }

    #[tokio::test]
    async fn code_runs_and_its_output_comes_back() {
        let dir = tempfile::tempdir().unwrap();
        let registry = crate::tools::ToolRegistry::new(4096);
        let run = crate::tools::RunScope::default();
        let s = scope(&registry, &run, &crate::tools::AllowAll);
        let out = tool(dir.path())
            .call_scoped(json!({"code": "echo hello from the code"}), &s)
            .await
            .unwrap();
        assert!(out.contains("hello from the code"), "{out}");
        assert!(out.contains("exit code: 0"), "{out}");
    }

    /// `#842`: `execute_code` builds its own command over the scripts directory, so it had its own
    /// copy of the environment rules. It uses the shared one now, and `env` in generated code
    /// prints the allowlist rather than this process's environment.
    #[tokio::test]
    async fn code_cannot_print_the_provider_key() {
        std::env::set_var("ECLIPSE_API_KEY", "sk-live-but-not-for-the-code");
        let dir = tempfile::tempdir().unwrap();
        let registry = crate::tools::ToolRegistry::new(4096);
        let run = crate::tools::RunScope::default();
        let s = scope(&registry, &run, &crate::tools::AllowAll);
        let out = tool(dir.path())
            .call_scoped(json!({"code": "env", "language": "sh"}), &s)
            .await
            .unwrap();
        std::env::remove_var("ECLIPSE_API_KEY");
        assert!(
            !out.contains("sk-live-but-not-for-the-code") && !out.contains("ECLIPSE_API_KEY"),
            "the key reached the code: {out}"
        );
        // Not vacuous: it ran, and still reaches the bridge it was given.
        assert!(out.contains("ECLIPSE_TOOL_SOCKET="), "{out}");
        assert!(out.contains("PATH="), "{out}");
    }

    #[tokio::test]
    async fn the_file_is_gone_afterwards() {
        let dir = tempfile::tempdir().unwrap();
        let registry = crate::tools::ToolRegistry::new(4096);
        let run = crate::tools::RunScope::default();
        let s = scope(&registry, &run, &crate::tools::AllowAll);
        tool(dir.path())
            .call_scoped(json!({"code": "true"}), &s)
            .await
            .unwrap();
        let left: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert!(left.is_empty(), "{:?} left behind", left.len());
    }

    #[tokio::test]
    async fn a_read_only_promise_without_bubblewrap_refuses_instead_of_running() {
        // The same axis as `shell`: `fs` without bubblewrap must refuse, because a read-only
        // promise kept halfway is a lie about the machine. `execute_code` never saw the sandbox,
        // so it ran the code anyway (#550).
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ran");
        let registry = crate::tools::ToolRegistry::new(4096);
        let run = crate::tools::RunScope::default();
        let s = scope(&registry, &run, &crate::tools::AllowAll);
        let e = tool(dir.path())
            .with_sandbox(crate::sandbox::Sandbox::without_bwrap(
                crate::config::ShellIsolate::Fs,
            ))
            .call_scoped(json!({"code": format!("touch {}", marker.display())}), &s)
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("which is not on PATH"), "{e}");
        assert!(!marker.exists(), "the code must not have run");
        // And the refusal leaves no executable behind, because the next call gets a new name.
        let left: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert!(left.is_empty(), "{} left behind", left.len());
    }

    #[tokio::test]
    async fn a_cancelled_call_leaves_no_executable_behind() {
        // The cleanup used to sit after the `.await`, so only a call that *returned* ever reached
        // it: a cancelled turn dropped the future and left a 0700 `.exec-*.sh` in a directory that
        // is on `PATH` (#874).
        let dir = tempfile::tempdir().unwrap();
        let registry = crate::tools::ToolRegistry::new(4096);
        let run = crate::tools::RunScope::default();
        let s = scope(&registry, &run, &crate::tools::AllowAll);
        let elapsed = tokio::time::timeout(
            Duration::from_millis(150),
            tool(dir.path()).call_scoped(json!({"code": "sleep 5"}), &s),
        )
        .await;
        assert!(elapsed.is_err(), "the call was cancelled, not finished");
        let left: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert!(left.is_empty(), "{} left behind", left.len());
    }

    /// `#2769`: `shown_code` filtered the **whole** `code` argument into a `String` and then a
    /// `Vec<char>` before cutting a single character, and `describe_call` runs before
    /// `call_scoped`'s `MAX_CODE_BYTES` ceiling — so a megabyte argument was copied twice for a
    /// card showing fifteen hundred characters.
    ///
    /// This pins the card's shape: head kept, tail kept, the count in the middle exact. It does
    /// **not** prove the allocation — the old code produced the same string from a bigger copy, so
    /// no black-box test can tell the two apart. The evidence for that half is the code: characters
    /// past `SUMMARY_CHARS` go through a bounded `VecDeque` of `SUMMARY_TAIL` and the rest are
    /// counted, never stored.
    #[test]
    fn a_long_program_is_shown_as_its_head_and_tail_with_an_exact_count() {
        let mut code = String::from("HEAD_MARKER\n");
        code.push_str(&"x".repeat(5_000));
        code.push_str("\nTAIL_MARKER");
        let card = shown_code(&code);
        assert!(card.starts_with("HEAD_MARKER"), "{card}");
        assert!(card.ends_with("TAIL_MARKER"), "{card}");
        let clean = code
            .chars()
            .filter(|c| matches!(*c, '\n' | '\t') || !c.is_control())
            .count();
        assert!(
            card.contains(&format!(
                "{} chars not shown",
                clean - SUMMARY_CHARS - SUMMARY_TAIL
            )),
            "the cut is named exactly: {card}"
        );
        // A short program is shown whole, with no cut sentence at all.
        assert_eq!(shown_code("echo hi\n"), "echo hi");
        // And the control characters are still dropped rather than shown on a card.
        assert_eq!(shown_code("a\u{7}b"), "ab");
    }

    #[test]
    fn the_approval_summary_shows_the_program_and_not_just_its_first_line() {
        // Under the default `ask` policy this summary *is* what a person approves, and it used to be
        // the first non-comment line plus an ellipsis: a harmless `import os` followed by anything at
        // all was approved unseen (#866).
        let dir = tempfile::tempdir().unwrap();
        let mut code = String::from("import os\n");
        for i in 0..40 {
            code.push_str(&format!("print('step {i}')\n"));
        }
        let args = json!({ "code": code });
        let summary = tool(dir.path()).describe_call(&args);
        assert!(
            summary.contains("print('step 20')"),
            "the line in the middle is on the card: {summary}"
        );
        assert!(summary.contains("41 line(s)"), "{summary}");
    }

    #[tokio::test]
    async fn an_empty_program_is_refused_rather_than_run_for_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let registry = crate::tools::ToolRegistry::new(4096);
        let run = crate::tools::RunScope::default();
        let s = scope(&registry, &run, &crate::tools::AllowAll);
        let e = tool(dir.path())
            .call_scoped(json!({"code": "   "}), &s)
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("empty"), "{e}");
    }

    #[tokio::test]
    async fn a_program_too_big_to_be_an_argument_is_refused_with_the_way_out() {
        let dir = tempfile::tempdir().unwrap();
        let registry = crate::tools::ToolRegistry::new(4096);
        let run = crate::tools::RunScope::default();
        let s = scope(&registry, &run, &crate::tools::AllowAll);
        let e = tool(dir.path())
            .call_scoped(json!({ "code": "x".repeat(MAX_CODE_BYTES + 1) }), &s)
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("over the") && e.contains("`script`"), "{e}");
        let left: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert!(left.is_empty(), "{} left behind", left.len());
    }

    #[test]
    fn shown_args_caps_huge_argument_lists_without_losing_the_item_count() {
        let short = shown_args(&json!({"args": ["a", "b"]}));
        assert_eq!(short, " with arguments [\"a\",\"b\"]");
        let big = json!({"args": vec!["x".repeat(500); 5]});
        let shown = shown_args(&big);
        assert!(shown.ends_with(" … [5 item(s)]"), "{shown}");
        let prefix = shown
            .strip_prefix(" with arguments ")
            .unwrap()
            .strip_suffix(" … [5 item(s)]")
            .unwrap();
        assert_eq!(prefix.chars().count(), ARGS_ON_CARD);
    }
}
