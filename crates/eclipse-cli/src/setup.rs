//! The first five minutes.
//!
//! `eclipse setup` is the front door: it asks the questions a working install needs — which
//! model server, which model, a key if the server wants one, how much the tools may do, and
//! whether the local dashboard is wanted — and writes them into the config the rest of the
//! program reads. Bare `eclipse` on an install with no provider offers it, so `install.sh`
//! plus one answer gets you into a running TUI.
//!
//! What it does not do, on purpose: it never starts a server, never prints a secret back, and
//! never rewrites a line it did not ask about. Every question defaults to the current value,
//! so a second run changes one thing and leaves the rest alone.
//!
//! Output goes to stdout and input comes from stdin, one line at a time. With no stdin at all
//! it says so and writes nothing: a half-written config is worse than none.

use anyhow::{bail, Context, Result};
use eclipse_core::config;
use eclipse_core::setup_record::{self, Probe};
use std::io::Write;
use std::path::Path;

/// The file the wizard writes. The main config by default; a named profile's overlay when
/// `--profile` names one, in which case the base config is untouched and the overlay is what
/// the loader merges on top of it.
pub struct Target {
    /// The file written.
    pub path: std::path::PathBuf,
    /// The base config this overlay is merged over; `None` writes the main config.
    pub base: Option<std::path::PathBuf>,
    /// The profile this overlay belongs to.
    pub profile: Option<String>,
}

impl Target {
    fn overlay(&self) -> bool {
        self.profile.is_some()
    }

    /// The file the wizard reads its defaults from (`#587`).
    ///
    /// A profile reads the base it is merged over, and with no base the loader's own default is
    /// right. A run with no profile reads **the file it is about to write**: passing `None` sent
    /// the loader to the default install, so `eclipse --config /custom/config.toml setup` showed
    /// the stock defaults and Enter wrote them over the custom file.
    fn config_base(&self) -> Option<&Path> {
        if self.overlay() {
            self.base.as_deref()
        } else {
            Some(self.path.as_path())
        }
    }
}

/// Enough for the caller to say what to do next. Everything the wizard wants to tell the
/// user it has already printed — this is not a second summary.
pub struct Done {
    pub dashboard: bool,
}

pub enum Outcome {
    Wrote(Done),
    /// No input (EOF, or nothing left to read). Nothing was written.
    Cancelled,
}

/// Where the model lives: the presets `setup` offers (#642, #641).
///
/// A preset is an address, the wire profile that spells requests for it, and — for a cloud — the
/// variable its key lives in. `Server` is the shape the wizard always had: the person names the
/// URL and picks the profile.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(usize)]
enum Home {
    Server,
    OllamaLocal,
    OllamaCloud,
}

impl Home {
    const ALL: [Home; 3] = [Home::Server, Home::OllamaLocal, Home::OllamaCloud];
    const LABELS: [&'static str; 3] = ["server", "ollama", "ollama-cloud"];
    const OLLAMA_LOCAL: &'static str = "http://127.0.0.1:11434/v1";
    const OLLAMA_CLOUD: &'static str = "https://ollama.com/v1";

    /// What a config's current `base_url` says about where it lives, so Enter keeps it.
    fn of(url: Option<&str>) -> Self {
        match url.map(|u| u.trim_end_matches('/')) {
            Some(Self::OLLAMA_CLOUD) => Self::OllamaCloud,
            Some(Self::OLLAMA_LOCAL) => Self::OllamaLocal,
            _ => Self::Server,
        }
    }

    fn base_url(self) -> Option<&'static str> {
        match self {
            Self::Server => None,
            Self::OllamaLocal => Some(Self::OLLAMA_LOCAL),
            Self::OllamaCloud => Some(Self::OLLAMA_CLOUD),
        }
    }

    /// The profile a preset writes; `None` means the wizard asks.
    fn profile(self) -> Option<&'static str> {
        match self {
            Self::Server => None,
            // A local Ollama speaks the plain OpenAI dialect on `/v1`; its reasoning knob is a
            // separate question and no config here needs the cloud profile for it.
            Self::OllamaLocal => Some("openai"),
            Self::OllamaCloud => Some("ollama-cloud"),
        }
    }

    /// The `.env` variable a preset's key belongs in; `None` keeps whatever the config names.
    fn key_env(self) -> Option<&'static str> {
        match self {
            Self::OllamaCloud => Some("OLLAMA_API_KEY"),
            _ => None,
        }
    }
}

/// How much the model may do without asking.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Preset {
    Standard,
    ReadOnly,
    Trusting,
}

impl Preset {
    /// Every policy a preset decides, in one place: eight, because a tool that edits the tree
    /// without a prompt is a preset decision whether or not it is written here (#1439).
    fn policies(self) -> [(&'static str, &'static str); 8] {
        match self {
            // The defaults the starter config ships with — `patch = "ask"` included, because that
            // is what `SHIPPED_SPELLING` pins over the struct's own `allow`: a fresh install that
            // edits an existing file without asking is the regression the question above this
            // preset offers to prevent (`#1561`). The test compares this table with the file's.
            Preset::Standard => [
                ("read_file", "allow"),
                ("write_file", "ask"),
                ("patch", "ask"),
                ("shell", "ask"),
                ("fetch", "ask"),
                ("script", "ask"),
                ("execute_code", "ask"),
                ("memory", "ask"),
            ],
            // A guard rail for a first run with a model you do not trust yet, and the name has to
            // be true of the tools, not of four of them: `patch` edits a file that already exists
            // with no prompt (`ToolsConfig::default` allows it), and one `y` at a `script` or
            // `execute_code` prompt runs arbitrary code — the two things a cautious user picked
            // this preset to prevent (#1439).
            Preset::ReadOnly => [
                ("read_file", "allow"),
                ("write_file", "deny"),
                ("patch", "deny"),
                ("shell", "deny"),
                ("fetch", "deny"),
                ("script", "deny"),
                ("execute_code", "deny"),
                ("memory", "deny"),
            ],
            // Everything runs: only for a workspace and a model you trust completely.
            Preset::Trusting => [
                ("read_file", "allow"),
                ("write_file", "allow"),
                ("patch", "allow"),
                ("shell", "allow"),
                ("fetch", "allow"),
                ("script", "allow"),
                ("execute_code", "allow"),
                ("memory", "allow"),
            ],
        }
    }

    fn label(self) -> &'static str {
        match self {
            Preset::Standard => "standard",
            Preset::ReadOnly => "read-only",
            Preset::Trusting => "trusting",
        }
    }
}

/// The word a policy is written as — in the config file, and in this wizard's summary.
fn policy_word(p: config::Policy) -> &'static str {
    match p {
        config::Policy::Deny => "deny",
        config::Policy::Ask => "ask",
        config::Policy::Allow => "allow",
    }
}

/// The word `tools.<key>` is in force with, for the summary line a re-run prints when it keeps the
/// file's policies (`#1970`: four of the eight keys a preset writes used to report `fetch`'s word).
fn tool_policy_word(tools: &config::ToolsConfig, key: &str) -> &'static str {
    policy_word(match key {
        "shell" => tools.shell,
        "read_file" => tools.read_file,
        "write_file" => tools.write_file,
        "patch" => tools.patch,
        "script" => tools.script,
        "execute_code" => tools.execute_code,
        "memory" => tools.memory,
        _ => tools.fetch,
    })
}

/// A second endpoint the wizard collected, owned (the `[[provider.route]]` block is built from it
/// at write time).
struct RouteDraft {
    name: String,
    base_url: String,
    model: String,
    profile: String,
    api_key_env: Option<String>,
    typed_key: Option<String>,
    /// What the model-list probe was told, carried out so `setup.json` can record it (`#1726`).
    answered: bool,
    why: Option<String>,
}

/// The optional last question: a second endpoint, as a named `[[provider.route]]` (`#641`).
///
/// EOF here means "no", not "cancel": everything above was answered, and a script written before
/// this question existed must still get its config — the question is last for exactly that reason.
/// The name is checked against the names the config already uses, the endpoint is probed for its
/// models, and the block is appended, never written over a line somebody wrote.
async fn ask_second_endpoint(existing: &[String]) -> Result<Option<RouteDraft>> {
    let Ok(Some(wanted)) = ask_yes_no("\nAdd another machine as a named provider? [y/N]", false)
    else {
        return Ok(None);
    };
    if !wanted {
        return Ok(None);
    }
    let name = loop {
        let Some(answer) = ask("Name for this provider (e.g. aux)", Some("aux"))? else {
            return Ok(None);
        };
        let name = answer.trim().to_ascii_lowercase();
        if name.is_empty() {
            continue;
        }
        if !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            println!("  a name is letters, digits, `-` and `_` — it is written into a URL path");
            continue;
        }
        if name == config::DEFAULT_ROUTE || existing.contains(&name) {
            println!("  `{name}` is already a route; pick another name");
            continue;
        }
        break name;
    };
    let base_url = loop {
        let Some(answer) = ask("\nIts URL (OpenAI-compatible, up to the /v1)", None)? else {
            return Ok(None);
        };
        let url = answer.trim().trim_end_matches('/').to_string();
        if valid_url(&url) {
            break url;
        }
        println!("  that needs http:// or https://");
    };
    let Some(answer) = ask_secret("\nAPI key for it (empty = none)", None)? else {
        return Ok(None);
    };
    let typed_key = match answer.trim() {
        "" => None,
        t => Some(t.to_string()),
    };
    // Its own variable, derived from the name: two providers under one `ECLIPSE_API_KEY` is a key
    // that overwrites the other (#642's rule, one endpoint further along).
    let api_key_env = typed_key
        .as_ref()
        .map(|_| format!("{}_API_KEY", name.replace('-', "_").to_ascii_uppercase()));
    // `#2829`: the prompt says "empty = none", and the probe used to fall back to the *primary*
    // provider's `ECLIPSE_API_KEY` from `.env` anyway — so a key for one endpoint was sent to a
    // different `base_url` the person had just typed. An empty answer is the caller saying this
    // endpoint has no key, and the probe asks with none.
    let probe_key = typed_key.clone();
    let (models, answered, why): (Option<Vec<String>>, bool, Option<String>) =
        match eclipse_core::provider::list_models(
            &base_url,
            probe_key.as_deref(),
            std::time::Duration::from_secs(4),
        )
        .await
        {
            Ok(list) if !list.is_empty() => {
                println!("\n  {base_url} says it serves:");
                for (i, m) in list.iter().take(12).enumerate() {
                    println!("    {}) {m}", i + 1);
                }
                (Some(list), true, None)
            }
            Ok(_) => {
                println!("\n  {base_url} answered but listed no models; type one by hand.");
                (None, true, None)
            }
            Err(why) => {
                let why = why.to_string();
                println!("\n  {base_url} did not answer: {why}");
                println!(
                    "  the route is written anyway; a machine you have not started is not an error"
                );
                (None, false, Some(why))
            }
        };
    let model = loop {
        let Some(answer) = ask("Model", None)? else {
            return Ok(None);
        };
        let a = answer.trim().to_string();
        if a.is_empty() {
            println!("  a model name is required");
            continue;
        }
        match (&models, a.parse::<usize>()) {
            (Some(list), Ok(n)) if n >= 1 && n <= list.len() => break list[n - 1].clone(),
            _ => break a,
        }
    };
    let Some(p) = ask_choice(
        "\nWire profile for it (1 = custom: any local server, 2 = the full OpenAI dialect)",
        &["custom", "openai"],
        0,
    )?
    else {
        return Ok(None);
    };
    let profile = ["custom", "openai"][p].to_string();
    Ok(Some(RouteDraft {
        name,
        base_url,
        model,
        profile,
        api_key_env,
        typed_key,
        answered,
        why,
    }))
}

/// The sentinel that clears a value: `-` or `none`. Everything else is trimmed and
/// slash-trimmed, as before.
fn clear_sentinel(answer: &str) -> String {
    match answer.trim() {
        "-" | "none" => String::new(),
        other => other.trim_end_matches('/').to_string(),
    }
}

fn asks_to_clear(answer: &str) -> bool {
    matches!(answer.trim(), "-" | "none")
}

fn apply_clears(text: &str, search: bool, audio: bool, generation: bool) -> String {
    let mut out = text.to_string();
    if search {
        out = config::toml_set_string(&out, "search", "url", "");
    }
    if audio {
        // `#1895`: clearing the key used to leave the `aux-audio` route `setup` had written behind,
        // referenced by nothing — so a Whisper endpoint appeared in the model picker as a chat route
        // and `doctor` reported it unreachable. Answering `-` is the documented way to turn audio
        // off; it should not leave a landmine.
        let named = config::parse_text(&out).ok().and_then(|cfg| {
            let key = cfg.audio.transcribe.trim().to_string();
            (!key.is_empty()).then_some(key)
        });
        out = config::toml_set_string(&out, "audio", "transcribe", "");
        if let Some(key) = named {
            if key == "aux-audio" {
                // A route the person added by hand and references elsewhere is left alone: the name
                // must occur nowhere after its own `name` line.
                let quoted = format!("\"{key}\"");
                if out.matches(quoted.as_str()).count() <= 1 {
                    out = remove_route(&out, &key);
                }
            }
        }
    }
    if generation {
        // `#2074`: the same landmine as `#1895` above. `comfy` is the route `setup` writes for the
        // ComfyUI endpoint; answering `-` turns generation off, and a route left behind is a chat
        // route in the model picker and an unreachable endpoint in `doctor`.
        let named = config::parse_text(&out).ok().and_then(|cfg| {
            let key = cfg.generation.comfyui.trim().to_string();
            (!key.is_empty()).then_some(key)
        });
        out = config::toml_set_string(&out, "generation", "comfyui", "");
        if let Some(key) = named {
            if key == "comfy" {
                // A route the person references elsewhere is left alone: the name must occur
                // nowhere after its own `name` line.
                let quoted = format!("\"{key}\"");
                if out.matches(quoted.as_str()).count() <= 1 {
                    out = remove_route(&out, &key);
                }
            }
        }
    }
    out
}

/// Which key variable the written file names (`#2350`).
///
/// With a key in hand the secret stays in `.env` and the config only names the variable, so the
/// file remains safe to paste into a bug report. With none, the file must name none either: an
/// `api_key_env` left over from another install (`OLLAMA_API_KEY`, which an Ollama Cloud run wrote)
/// is a token the loader still resolves out of `.env` and sends as a Bearer header — to the server
/// this run has just configured *without* one. The exception is a file that already names the
/// variable this run derived: that is how a key living only in the process environment stays
/// reachable, and "empty = keep the saved key" was a question about `.env`.
fn apply_api_key_env(text: &str, key_env: &str, have_key: bool) -> String {
    if have_key {
        return config::toml_set_string(text, "provider", "api_key_env", key_env);
    }
    match config::toml_value(text, "provider", "api_key_env") {
        Some(named) if !named.is_empty() && named != key_env => {
            config::toml_set_string(text, "provider", "api_key_env", "")
        }
        _ => text.to_string(),
    }
}

/// The names the second-endpoint prompt must refuse: what the file already declares, plus what the
/// generation and audio steps claimed earlier in this same run (`#1896`).
fn seeded_route_names(existing: Vec<String>, comfy: bool, audio: bool) -> Vec<String> {
    let mut names = existing;
    for (claimed, name) in [(comfy, "comfy"), (audio, "aux-audio")] {
        if claimed && !names.iter().any(|n| n == name) {
            names.push(name.to_string());
        }
    }
    names
}

/// Set `base_url` and `model` inside the `[[provider.route]]` block named `route_name`, or append
/// the block when there is none (`#1894`: re-running `setup` against a new endpoint used to leave
/// the old URL in the file while printing the new one).
fn put_route(text: &str, route_name: &str, base_url: &str, model: &str) -> String {
    let q_url = serde_json::to_string(base_url).unwrap_or_else(|_| format!("\"{base_url}\""));
    let q_model = serde_json::to_string(model).unwrap_or_else(|_| format!("\"{model}\""));
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let mut block: Option<(usize, usize)> = None;
    let mut idx = 0;
    while idx < lines.len() {
        if lines[idx].trim() == "[[provider.route]]" {
            let mut end = idx + 1;
            while end < lines.len() && !lines[end].trim_start().starts_with('[') {
                end += 1;
            }
            let wanted = format!("\"{route_name}\"");
            let named = lines[idx + 1..end].iter().any(|line| {
                let trimmed = line.trim();
                trimmed.starts_with("name") && trimmed.contains(&wanted)
            });
            if named {
                block = Some((idx, end));
                break;
            }
            idx = end;
        } else {
            idx += 1;
        }
    }
    let mut out = match block {
        Some((start, end)) => {
            let key_at = |wanted: &str| {
                (start + 1..end)
                    .find(|&i| lines[i].split('=').next().unwrap_or("").trim() == wanted)
            };
            let url_at = key_at("base_url");
            let model_at = key_at("model");
            let mut inserts: Vec<(usize, String)> = Vec::new();
            match url_at {
                Some(i) => lines[i] = format!("base_url = {q_url}"),
                None => inserts.push((end, format!("base_url = {q_url}"))),
            }
            match model_at {
                Some(i) => lines[i] = format!("model = {q_model}"),
                None => inserts.push((end, format!("model = {q_model}"))),
            }
            for (at, line) in inserts.into_iter().rev() {
                lines.insert(at, line);
            }
            lines.join("\n")
        }
        None => {
            let mut out = lines.join("\n");
            if !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(&format!(
                "\n[[provider.route]]\nname = \"{route_name}\"\nbase_url = {q_url}\nmodel = {q_model}\n"
            ));
            out
        }
    };
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// Remove the `[[provider.route]]` block named `route_name`, and the blank line before it (`#1895`).
fn remove_route(text: &str, route_name: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let wanted = format!("\"{route_name}\"");
    let mut keep: Vec<&str> = Vec::with_capacity(lines.len());
    let mut idx = 0;
    while idx < lines.len() {
        if lines[idx].trim() == "[[provider.route]]" {
            let mut end = idx + 1;
            while end < lines.len() && !lines[end].trim_start().starts_with('[') {
                end += 1;
            }
            let named = lines[idx + 1..end]
                .iter()
                .any(|line| line.trim().starts_with("name") && line.trim().contains(&wanted));
            if named {
                // Drop the blank separator the writer put in front of the block, if there is one.
                if keep.last().is_some_and(|line| line.trim().is_empty()) {
                    keep.pop();
                }
                idx = end;
                continue;
            }
            // `#1920`: a block named something else is not ours to delete.
            keep.extend_from_slice(&lines[idx..end]);
            idx = end;
            continue;
        }
        keep.push(lines[idx]);
        idx += 1;
    }
    let mut out = keep.join("\n");
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// One answered question, or `None` when stdin ended (Ctrl-D, or a script that gave fewer
/// answers than the wizard asked for).
fn ask(prompt: &str, default: Option<&str>) -> Result<Option<String>> {
    read_answer(&mut std::io::stdin().lock(), prompt, default, false)
}

/// The same question for a secret (`#1062`): what is typed is not echoed, so a key never reaches
/// the scrollback someone scrolls, a shared screen, or a recording.
///
/// With no terminal — `printf 'key\n' | eclipse setup` — the guard is inert and the answer is read
/// exactly as before: there is nobody to hide it from.
fn ask_secret(prompt: &str, default: Option<&str>) -> Result<Option<String>> {
    let guard = crate::term::EchoOff::new();
    let answer = read_answer(&mut std::io::stdin().lock(), prompt, default, true);
    // Before the guard drops, so the echo is back on every path out of the read.
    drop(guard);
    answer
}

fn read_answer(
    reader: &mut dyn std::io::BufRead,
    prompt: &str,
    default: Option<&str>,
    quiet: bool,
) -> Result<Option<String>> {
    match default {
        Some(d) if !d.is_empty() => print!("{prompt} [{d}]: "),
        _ => print!("{prompt}: "),
    }
    std::io::stdout().flush().ok();
    let mut line = String::new();
    let read = reader.read_line(&mut line);
    // A quiet read echoed nothing, not even the Enter that ended it; a spent input ends its own
    // line here for the same reason it always did.
    if quiet || matches!(read, Ok(0)) {
        println!();
    }
    if read? == 0 {
        return Ok(None);
    }
    let answer = line.trim();
    Ok(Some(match (answer.is_empty(), default) {
        (true, Some(d)) => d.to_string(),
        _ => answer.to_string(),
    }))
}

/// `[Y/n]` / `[y/N]`, with the default taken on an empty line.
fn ask_yes_no(prompt: &str, default: bool) -> Result<Option<bool>> {
    let hint = if default { "Y/n" } else { "y/N" };
    loop {
        let Some(answer) = ask(&format!("{prompt} [{hint}]"), None)? else {
            return Ok(None);
        };
        match answer.trim().to_ascii_lowercase().as_str() {
            "" => return Ok(Some(default)),
            "y" | "yes" => return Ok(Some(true)),
            "n" | "no" => return Ok(Some(false)),
            other => println!("  say y or n, not `{other}`"),
        }
    }
}

/// Ask until the answer names one of `labels` (by number or by word), then return its index.
fn ask_choice(prompt: &str, labels: &[&str], default: usize) -> Result<Option<usize>> {
    loop {
        let Some(answer) = ask(prompt, Some(&(default + 1).to_string()))? else {
            return Ok(None);
        };
        let a = answer.trim().to_ascii_lowercase();
        if let Ok(n) = a.parse::<usize>() {
            if n >= 1 && n <= labels.len() {
                return Ok(Some(n - 1));
            }
        }
        if let Some(i) = labels.iter().position(|l| *l == a) {
            return Ok(Some(i));
        }
        println!("  pick 1-{} ({})", labels.len(), labels.join(", "));
    }
}

/// A yes/no question for the caller (bare `eclipse`: "set it up now?").
pub fn confirm(prompt: &str, default: bool) -> Result<Option<bool>> {
    ask_yes_no(prompt, default)
}

fn valid_url(url: &str) -> bool {
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"));
    matches!(rest, Some(r) if !r.trim().is_empty() && !r.starts_with('/'))
}

/// Put a file back the way it was before this run touched it: its previous text, or nothing at all
/// when it did not exist. The error is dropped rather than layered on the failure being rolled
/// back — a `.env` that cannot be restored still has to let the original reason be the one said.
fn restore_file(path: &Path, previous: Option<&str>) {
    match previous {
        Some(previous) => {
            let _ = std::fs::write(path, previous);
        }
        None => {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Run the wizard. Writes only once every answer is in and the result parses as a config.
pub async fn run(target: &Target, verbose: bool) -> Result<Outcome> {
    let config_path = &target.path;
    let dotenv = config_path.parent().unwrap_or(Path::new(".")).join(".env");
    let existing = std::fs::read_to_string(config_path).ok();
    // `#1726`: what each probe was told, collected as the run goes and written once the config is
    // written. It is a record of *this* run's answers, so nothing here is read back from an older
    // record — a connection this run does not probe keeps what the last one recorded.
    let at_ms = eclipse_core::session::now_ms();
    let mut probes: Vec<Probe> = Vec::new();
    // A first run starts from the starter config, comments and all: the file the user ends up
    // reading should be the documented one, not a three-line minimum. A profile gets the
    // overlay starter instead — restating the base's every default would pin them.
    let base = match existing.clone() {
        Some(text) => text,
        None if target.overlay() => config::STARTER_PROFILE_CONFIG.to_string(),
        None => config::starter_config()?,
    };
    // The defaults are the *effective* values: for a profile that means base + overlay, so
    // Enter keeps what the program would actually use rather than what this file repeats.
    let effective = config::Config::load_with_profile(
        target.config_base(),
        target.profile.as_deref(),
        &config::process_env,
    )
    .ok();
    let current = |section: &str, key: &str| -> Option<String> {
        match (&effective, section, key) {
            (Some(c), "provider", "base_url") => Some(c.provider.base_url.clone()),
            (Some(c), "provider", "model") => Some(c.provider.model.clone()),
            (Some(c), "provider", "profile") => c.provider.profile.clone(),
            (Some(c), "tools", key) => Some(tool_policy_word(&c.tools, key).to_string()),
            _ => config::toml_value(&base, section, key),
        }
        .filter(|v| !v.is_empty())
    };

    println!();
    match (&target.profile, existing.is_none()) {
        (Some(name), _) if target.overlay() => println!(
            "  Configuring profile `{name}` — written as an overlay, {} stays as it is.",
            target
                .base
                .as_deref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "the base config".to_string())
        ),
        (_, true) => println!("  eclipse is installed. A few questions and it runs."),
        _ => println!(
            "  Reconfiguring {}. Enter keeps what is there.",
            config_path.display()
        ),
    }

    // 1. Where the model lives. A preset writes the address and the wire profile; only a server
    // the person runs needs a URL typed (#642, #641).
    let url_default = current("provider", "base_url")
        .or_else(|| std::env::var("ECLIPSE_BASE_URL").ok())
        .filter(|u| !u.is_empty());
    let saved_home = Home::of(url_default.as_deref());
    let home_default = saved_home as usize;
    let Some(h) = ask_choice(
        "\nWhere does the model live? (1 = a server I run, 2 = Ollama on this machine, \
         3 = Ollama Cloud)",
        &Home::LABELS,
        home_default,
    )?
    else {
        return Ok(Outcome::Cancelled);
    };
    let home = Home::ALL[h];
    // `ECLIPSE_BASE_URL` wins over a preset's address: the same variable has always been the
    // wizard's default URL, and a fleet script (or a test) needs to name the host while keeping
    // the preset's profile and key variable.
    let preset_url = std::env::var("ECLIPSE_BASE_URL")
        .ok()
        .filter(|u| !u.is_empty());
    let base_url = match home.base_url() {
        Some(fixed) => {
            let fixed = preset_url.unwrap_or_else(|| fixed.to_string());
            println!("  {fixed}");
            fixed
        }
        None => loop {
            let Some(answer) = ask(
                "\nModel server URL (OpenAI-compatible, up to the /v1)",
                url_default.as_deref(),
            )?
            else {
                return Ok(Outcome::Cancelled);
            };
            let a = answer.trim().trim_end_matches('/').to_string();
            if valid_url(&a) {
                break a;
            }
            println!("  that needs http:// or https://, e.g. http://127.0.0.1:8080/v1");
        },
    };

    // 2. A key, if the server wants one. Asked before the model so the model list can use it, and
    // the variable is derived from the preset: two cloud providers with one `ECLIPSE_API_KEY`
    // overwrote each other (#642).
    let key_env = match home.key_env() {
        Some(fixed) => fixed.to_string(),
        None => current("provider", "api_key_env")
            .filter(|v| v != "OLLAMA_API_KEY")
            .unwrap_or_else(|| "ECLIPSE_API_KEY".to_string()),
    };
    let saved_key = config::dotenv_var(&dotenv, &key_env);
    let keep_note = saved_key.as_ref().map(|_| "(keep the saved key)");
    let key_prompt = match home {
        Home::OllamaCloud => "\nOllama Cloud token (empty = none)",
        _ => "\nAPI key (empty = none)",
    };
    let Some(answer) = ask_secret(key_prompt, keep_note)? else {
        return Ok(Outcome::Cancelled);
    };
    let typed_key = match answer.trim() {
        "" => None,
        // That default is a note, not a value: enter means "keep what is in .env".
        "(keep the saved key)" => None,
        t => Some(t.to_string()),
    };
    let key_to_use = typed_key.clone().or_else(|| saved_key.clone());

    // 3. Which model. Offer the server's own list when it answers. A cloud probe with no token
    // simply fails, and that is reported and never blocks the write: an install that cannot
    // reach the endpoint yet is still an install.
    let (models, unreachable) = match eclipse_core::provider::list_models(
        &base_url,
        key_to_use.as_deref(),
        std::time::Duration::from_secs(4),
    )
    .await
    {
        Ok(list) if !list.is_empty() => {
            println!("\n  {} says it serves:", base_url);
            for (i, m) in list.iter().take(12).enumerate() {
                println!("    {}) {m}", i + 1);
            }
            if list.len() > 12 {
                println!("    ... and {} more", list.len() - 12);
            }
            (Some(list), None)
        }
        Ok(_) => {
            println!("\n  {base_url} answered but listed no models; type one by hand.");
            (None, None)
        }
        Err(why) => {
            println!("\n  could not list models; type one by hand.");
            (None, Some(why.to_string()))
        }
    };
    // `#1726`: the answer, not the scrollback. `Ok(_)` with an empty list still answered, so the
    // verdict is the error alone — a server that answers and lists nothing is a config to fix by
    // hand, not a dead connection.
    probes.push(Probe::provider(
        &base_url,
        unreachable.is_none(),
        unreachable.clone(),
        at_ms,
    ));
    let model = loop {
        let Some(answer) = ask("Model", current("provider", "model").as_deref())? else {
            return Ok(Outcome::Cancelled);
        };
        let a = answer.trim().to_string();
        if a.is_empty() {
            println!("  a model name is required");
            continue;
        }
        // A number picks from the list just printed; anything else is taken as written.
        match (&models, a.parse::<usize>()) {
            (Some(list), Ok(n)) if n >= 1 && n <= list.len() => break list[n - 1].clone(),
            _ => break a,
        }
    };

    // 4. Wire profile: how the request is spelled for this backend. A preset that names its own
    // profile does not ask, and Enter on the preset a config already used keeps the profile the
    // file names — a plugin's, or a hand-picked alias (#586).
    let saved_profile = current("provider", "profile");
    let profile = match home.profile() {
        Some(preset) if home == saved_home => saved_profile.unwrap_or_else(|| preset.to_string()),
        Some(preset) => preset.to_string(),
        None => {
            let profile_labels = ["openai", "custom"];
            let profile_default = usize::from(matches!(
                saved_profile.as_deref(),
                Some("custom" | "llamacpp")
            ));
            let Some(p) = ask_choice(
                "\nWire profile (1 = the full OpenAI dialect, 2 = custom: any local server)",
                &profile_labels,
                profile_default,
            )?
            else {
                return Ok(Outcome::Cancelled);
            };
            // Enter is not an answer. `[provider] profile` also accepts a name a plugin declares,
            // and this question can only offer the two this build knows, so writing the label
            // back replaced a working profile with `openai` on a second run (#586).
            match (&saved_profile, p == profile_default) {
                (Some(saved), true) => saved.clone(),
                _ => profile_labels[p].to_string(),
            }
        }
    };

    // 5. How much the model may do on its own.
    let presets = [Preset::Standard, Preset::ReadOnly, Preset::Trusting];
    let preset_default = match current("tools", "shell").as_deref() {
        Some("deny") => 1,
        Some("allow") => 2,
        _ => 0,
    };
    let Some(pi) = ask_choice(
        "\nTool permissions (1 = ask before writes/shell/fetch, 2 = read-only, 3 = allow everything)",
        &["standard", "read-only", "trusting"],
        preset_default,
    )?
    else {
        return Ok(Outcome::Cancelled);
    };
    let preset = presets[pi];
    // A preset is a decision; Enter is not. The default is derived from `tools.shell` alone, so
    // the other seven policies in `Preset::policies` are guessed from one value — writing them all
    // flattened a hand-set `deny` back to `ask` on a second run (#586). Accepting the offered
    // preset leaves every policy as the file has it; choosing a different one still writes all
    // eight, because that is what choosing a preset means.
    let rewrite_policies = pi != preset_default;

    // 6. Search: a SearXNG the person already runs (`#644`). Offered, never assumed. The probe is
    // the promise — a URL that does not answer is said plainly and not written, because a
    // `[search] url` that points at nothing turns every search into an error the model has to
    // explain.
    let Some(answer) = ask(
        "\nSearXNG URL for `web_search` (empty = keep the current one, `-` = no search)",
        current("search", "url").as_deref(),
    )?
    else {
        return Ok(Outcome::Cancelled);
    };
    let search_url = clear_sentinel(&answer);
    let search_cleared = asks_to_clear(&answer);
    let search_wanted = if search_url.is_empty() {
        false
    } else {
        match eclipse_core::tools_web_search::probe(&search_url, std::time::Duration::from_secs(5))
            .await
        {
            Ok(n) => {
                println!("  {search_url} answers; `web_search` will be on ({n} result(s) for a test query).");
                probes.push(Probe::search(&search_url, true, None, at_ms));
                true
            }
            Err(why) => {
                let why = why.to_string();
                println!("  {search_url} did not answer: {why}");
                println!(
                    "  not writing `[search] url`; put it in {} when the instance is up.",
                    config_path.display()
                );
                probes.push(Probe::search(&search_url, false, Some(why), at_ms));
                false
            }
        }
    };

    // 7. Audio transcription (`#648`): an OpenAI-compatible STT endpoint the person runs.
    // Probed with a one-second silent clip; written only when it answers, and refused if remote
    // without an explicit opt-in to `[audio] allow_cloud = true`.
    let current_audio_route = current("audio", "transcribe");
    let current_audio_url = current_audio_route
        .as_deref()
        .filter(|r| !r.is_empty())
        .and_then(|name| {
            config::parse_text(&base).ok().and_then(|c| {
                c.declared_routes()
                    .into_iter()
                    .find(|r| r.name == name)
                    .map(|r| r.config.base_url)
            })
        });
    let Some(answer) = ask(
        "\nAudio transcription URL (OpenAI-compatible /v1, empty = keep the current one, `-` = no audio input)",
        current_audio_url.as_deref(),
    )?
    else {
        return Ok(Outcome::Cancelled);
    };
    let audio_url = clear_sentinel(&answer);
    let audio_cleared = asks_to_clear(&answer);
    let audio_setup: Option<(String, String, bool)> = if audio_url.is_empty() {
        None
    } else {
        let local = eclipse_core::vision::is_local_url(&audio_url);
        let allow_cloud = if local {
            false
        } else {
            let Some(ok) = ask_yes_no(
                "  That endpoint is not on this machine; allow sending audio off-machine ([audio] allow_cloud = true)?",
                false,
            )?
            else {
                return Ok(Outcome::Cancelled);
            };
            if !ok {
                println!(
                    "  keeping audio local-only; not writing `[audio]` to {}.",
                    config_path.display()
                );
            }
            ok
        };
        if !local && !allow_cloud {
            None
        } else {
            let Some(model_ans) = ask(
                "  Transcription model name on that endpoint",
                Some("whisper-1"),
            )?
            else {
                return Ok(Outcome::Cancelled);
            };
            let audio_model = model_ans.trim().to_string();
            match eclipse_core::audio::probe_transcribe(
                &audio_url,
                &audio_model,
                None,
                std::time::Duration::from_secs(5),
            )
            .await
            {
                Ok(_) => {
                    println!(
                        "  {audio_url} answered the 1s silent clip; `[audio] transcribe = \"aux-audio\"` will be written."
                    );
                    probes.push(Probe::audio(&audio_url, &audio_model, true, None, at_ms));
                    Some((audio_url, audio_model, allow_cloud))
                }
                Err(why) => {
                    let why = why.to_string();
                    println!("  {audio_url} did not answer the 1s silent clip: {why}");
                    println!(
                        "  not writing `[audio]`; add it to {} when the transcription endpoint is up.",
                        config_path.display()
                    );
                    probes.push(Probe::audio(
                        &audio_url,
                        &audio_model,
                        false,
                        Some(why),
                        at_ms,
                    ));
                    None
                }
            }
        }
    };

    // 7b. Local image generation (`#1850`): the ComfyUI HTTP root, probed with `/system_stats`.
    // Written only when it answers, and refused if remote without an explicit opt-in to
    // `[generation] allow_cloud = true` — the audio question's pattern exactly.
    let current_comfy_url = current("generation", "comfyui")
        .as_deref()
        .filter(|r| !r.is_empty())
        .and_then(|name| {
            config::parse_text(&base).ok().and_then(|c| {
                c.declared_routes()
                    .into_iter()
                    .find(|r| r.name == name)
                    .map(|r| r.config.base_url)
            })
        });
    let Some(answer) = ask(
        "\nComfyUI URL for image generation (its HTTP root, empty = keep the current one, `-` = no local generation)",
        current_comfy_url.as_deref(),
    )?
    else {
        return Ok(Outcome::Cancelled);
    };
    let comfy_url = clear_sentinel(&answer);
    let comfy_cleared = asks_to_clear(&answer);
    let comfy_setup: Option<(String, bool)> = if comfy_url.is_empty() {
        None
    } else {
        let local = eclipse_core::vision::is_local_url(&comfy_url);
        let allow_cloud = if local {
            false
        } else {
            let Some(ok) = ask_yes_no(
                "  That endpoint is not on this machine; allow rendering there ([generation] allow_cloud = true)?",
                false,
            )?
            else {
                return Ok(Outcome::Cancelled);
            };
            if !ok {
                println!(
                    "  keeping generation local-only; not writing `[generation]` to {}.",
                    config_path.display()
                );
            }
            ok
        };
        if !local && !allow_cloud {
            None
        } else {
            match probe_comfy(&comfy_url).await {
                Ok(version) => {
                    println!(
                        "  {comfy_url} answered /system_stats ({version}); `[generation] comfyui = \"comfy\"` will be written."
                    );
                    Some((comfy_url, allow_cloud))
                }
                Err(why) => {
                    println!("  {comfy_url} did not answer: {why}");
                    println!(
                        "  not writing `[generation]`; add it to {} when ComfyUI is up.",
                        config_path.display()
                    );
                    None
                }
            }
        }
    };

    // 8. The dashboard is a second binary; this only decides whether it is set up. It reads
    // the base config, so a profile has nothing to say about it.
    let dashboard = if target.overlay() {
        false
    } else {
        let Some(answer) = ask_yes_no("\nSet up the local dashboard (eclipse-web)?", true)? else {
            return Ok(Outcome::Cancelled);
        };
        answer
    };

    // 8. A second endpoint as a named route (#641). Last on purpose: an install with one server
    // presses Enter here and is done, a script whose answers ended above is not cancelled by a
    // question it never knew about, and nothing already collected shifts by a line.
    let mut route_names: Vec<String> = effective
        .as_ref()
        .map(|c| c.declared_routes().into_iter().map(|r| r.name).collect())
        .unwrap_or_default();
    // The generation and audio steps above may already have claimed `comfy` / `aux-audio`; the
    // second endpoint has to refuse those names here, because two routes with one name is a file
    // `validate_routes` rejects — after the wizard has printed what it was about to write.
    //
    // `#1896`: only `comfy` was pushed, so on a first run with an audio step `aux-audio` was free to
    // be chosen as the second endpoint and the whole run rolled back.
    route_names = seeded_route_names(route_names, comfy_setup.is_some(), audio_setup.is_some());
    let second = ask_second_endpoint(&route_names).await?;
    if let Some(route) = &second {
        probes.push(Probe::route(
            &route.name,
            &route.base_url,
            &route.model,
            route.answered,
            route.why.clone(),
            at_ms,
        ));
    }

    // Nothing is written until the whole result loads the way the real loader loads it.
    let mut text = base.clone();
    text = config::toml_set_string(&text, "provider", "base_url", &base_url);
    text = config::toml_set_string(&text, "provider", "model", &model);
    text = config::toml_set_string(&text, "provider", "profile", &profile);
    if search_wanted {
        text = config::toml_set_string(&text, "search", "url", &search_url);
    }
    if let Some((ref url, ref audio_model, allow_cloud)) = audio_setup {
        text = apply_audio_transcribe_setup(&text, url, audio_model, allow_cloud);
    }
    if let Some((ref url, allow_cloud)) = comfy_setup {
        text = apply_generation_setup(&text, url, allow_cloud);
    }
    text = apply_clears(&text, search_cleared, audio_cleared, comfy_cleared);
    text = apply_api_key_env(&text, &key_env, key_to_use.is_some());
    if rewrite_policies {
        for (name, policy) in preset.policies() {
            text = config::toml_set_string(&text, "tools", name, policy);
        }
    }
    if let Some(route) = &second {
        text = config::append_route(
            &text,
            &config::NewRoute {
                name: &route.name,
                base_url: &route.base_url,
                model: &route.model,
                profile: &route.profile,
                api_key_env: route.api_key_env.as_deref(),
            },
        );
    }
    // Nothing is written until the result parses the way the loader parses a file. For a
    // profile the overlay wins over the base, so a key the overlay carries is the key the
    // merged view ends up with — this check is the whole guarantee.
    let parsed = config::parse_text(&text).context("the setup result does not parse")?;
    if parsed.provider.base_url != base_url || parsed.provider.model != model {
        bail!("the edited config does not read back as what was asked; nothing was written");
    }
    if let Some(dir) = config_path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    // `.env` is written first: it is additive and harmless on its own, while the config is the
    // file whose load depends on it — writing it first left a config that names a variable the
    // file never got, and made the failure impossible to undo by hand.
    //
    // `#2073`: "harmless on its own" is why it is safe to write first and *why it has to be put
    // back* when the config does not load. The rollback below restores `config_path`; without this
    // snapshot it left a new key — or a generated web token — in a `.env` whose config was never
    // installed.
    let previous_dotenv = std::fs::read_to_string(&dotenv).ok();
    // `#869`: kept so a config that will not load can be put back.
    let previous_text = std::fs::read_to_string(config_path).ok();
    // `#3185`: wrap every `.env` and `config.toml` write so ANY intermediate error rolls back
    // `.env` (and `config_path`) instead of leaving partial secrets behind.
    let mut made_token = false;
    let write_res: Result<()> = (|| {
        if let Some(key) = &typed_key {
            config::save_dotenv_var(&dotenv, &key_env, key)
                .with_context(|| format!("writing {}", dotenv.display()))?;
        }
        if let Some(route) = &second {
            if let (Some(var), Some(key)) = (&route.api_key_env, &route.typed_key) {
                config::save_dotenv_var(&dotenv, var, key)
                    .with_context(|| format!("writing {}", dotenv.display()))?;
            }
        }
        if !target.overlay() && config::dotenv_var(&dotenv, "ECLIPSE_WEB_AUTH_TOKEN").is_none() {
            let token = eclipse_core::token::generate()?;
            config::save_dotenv_var(&dotenv, "ECLIPSE_WEB_AUTH_TOKEN", &token)
                .with_context(|| format!("writing {}", dotenv.display()))?;
            made_token = true;
        }
        config::save_config_text(config_path, &text)
            .with_context(|| format!("writing {}", config_path.display()))?;
        Ok(())
    })();
    if let Err(e) = write_res {
        restore_file(&dotenv, previous_dotenv.as_deref());
        restore_file(config_path, previous_text.as_deref());
        return Err(e);
    }

    // Seed the context files (AGENT.md, USER.md, MEMORY.md) in the effective profile's memory
    // directory: an install whose agent cannot say who it is talking to is not finished.
    // `#869`: the read-back is the proof, not a decoration. A file that parses but does not load
    // used to be discovered by the next command, with the wizard's own output saying it worked —
    // so a failure here puts the previous file back and says why.
    let saved = match config::Config::load_with_profile(
        target.config_base(),
        target.profile.as_deref(),
        &config::process_env,
    ) {
        Ok(cfg) => Some(cfg),
        Err(e) => {
            match &previous_text {
                Some(previous) => {
                    let _ = config::save_config_text(config_path, previous);
                }
                None => {
                    let _ = std::fs::remove_file(config_path);
                }
            }
            // `#2073`: the secrets were written before the config was proved, so the rollback takes
            // them back too. A `.env` that did not exist before is removed rather than left holding
            // a key for an install that was never written.
            restore_file(&dotenv, previous_dotenv.as_deref());
            return Err(e).with_context(|| {
                format!(
                    "the setup result does not load, so {} was left as it was",
                    config_path.display()
                )
            });
        }
    };
    if let Some(cfg) = saved
        .as_ref()
        .and_then(|c| c.memory_dir(&config::process_env))
    {
        match config::seed_context_files(&cfg) {
            Ok(created) => {
                for p in &created {
                    println!("    wrote   {}", p.display());
                }
            }
            Err(e) => println!("    could not seed context files ({e}); edit memory/ by hand"),
        }
    }

    println!("\n  Wrote {}", config_path.display());
    println!("    server    {base_url}");
    println!("    model     {model}");
    println!("    profile   {profile}");
    if rewrite_policies {
        println!("    tools     {}", preset.label());
    } else {
        // Nothing was rewritten, so the preset's name would describe a guess and not the file.
        // Say what is actually in force instead (#586) — every key a preset would have written.
        let kept: Vec<String> = preset
            .policies()
            .into_iter()
            .filter_map(|(name, _)| current("tools", name).map(|p| format!("{name} {p}")))
            .collect();
        println!("    tools     kept ({})", kept.join(", "));
    }
    println!(
        "    api key   {}",
        match (&typed_key, &saved_key) {
            (Some(_), _) => "saved to .env",
            (None, Some(_)) => "unchanged (already in .env)",
            (None, None) => "none",
        }
    );
    if dashboard {
        println!(
            "    dashboard http://127.0.0.1:8787 — start it with `eclipse-web`{}",
            if made_token {
                " (token written to .env)"
            } else {
                ""
            }
        );
    } else if target.overlay() {
        println!("    dashboard not set up here: it reads the base config, not a profile");
    } else {
        println!("    dashboard left alone (start it with `eclipse-web` if you change your mind)");
    }
    if let Some(why) = &unreachable {
        println!(
            "    server    not reachable right now{} — saved anyway",
            if verbose {
                format!(" ({why})")
            } else {
                String::new()
            }
        );
    }
    if let Some(route) = &second {
        println!(
            "    route     {} → {}{}",
            route.name,
            route.base_url,
            match &route.api_key_env {
                Some(var) => format!(" (key in .env as {var})"),
                None => String::new(),
            }
        );
    }

    if let Some((ref url, ref audio_model, _)) = audio_setup {
        println!("    audio     transcribe -> aux-audio ({audio_model} @ {url})");
    }

    write_probes(target, probes);

    Ok(Outcome::Wrote(Done { dashboard }))
}

/// `#1726`: what the probes were told, written down where `config check` and `doctor` look.
///
/// One entry per connection, merged over what an earlier run recorded. A failure here is
/// bookkeeping and never fails a config that already wrote: the line names the file it could not
/// write, and `config check` simply has nothing to compare against.
fn write_probes(target: &Target, probes: Vec<Probe>) {
    if probes.is_empty() {
        return;
    }
    let Some(state) = config::state_dir_for(&config::process_env, target.profile.as_deref()) else {
        return;
    };
    let path = setup_record::SetupRecord::path(&state);
    // `#2007`: one locked read → merge → write, so two runs probing different connections cannot
    // each write a record holding only their own answers.
    match setup_record::SetupRecord::merge_and_write(&state, probes) {
        Ok(_) => println!("    probes    recorded in {}", path.display()),
        Err(e) => println!("    probes    not recorded ({}): {e}", path.display()),
    }
}

/// Write `[[provider.route]]` (`aux-audio`) and `[audio] transcribe = "aux-audio"` into the config
/// text when the setup silent-clip probe succeeded (`#648`).
fn apply_audio_transcribe_setup(text: &str, url: &str, model: &str, allow_cloud: bool) -> String {
    let mut out = config::toml_set_string(text, "audio", "transcribe", "aux-audio");
    // `#1894`: an over-permissive flag used to outlive the reason it was set, so switching back to
    // a local endpoint now clears it too.
    out = config::toml_set_value(
        &out,
        "audio",
        "allow_cloud",
        if allow_cloud { "true" } else { "false" },
    );
    // `#1894`: the key was always written, the route only on a first run — so re-running `setup`
    // against a new endpoint probed it, printed it, and left the old URL and model in the file.
    put_route(&out, "aux-audio", url, model)
}

/// Write `[[provider.route]]` (`comfy`) and `[generation] comfyui = "comfy"` into the config text
/// when the `/system_stats` probe answered (`#1850`).
fn apply_generation_setup(text: &str, url: &str, allow_cloud: bool) -> String {
    let mut out = config::toml_set_string(text, "generation", "comfyui", "comfy");
    out = config::toml_set_value(
        &out,
        "generation",
        "allow_cloud",
        if allow_cloud { "true" } else { "false" },
    );
    // `#1919`: the route was written on a first run only, so re-running `setup` against a new
    // ComfyUI endpoint probed it, printed it, and left the old URL and model in the file.
    put_route(&out, "comfy", url, "comfyui")
}

/// Ask the ComfyUI root for `/system_stats` through the production client, so the wizard proves
/// the same path the tool will use.
async fn probe_comfy(url: &str) -> std::result::Result<String, String> {
    let route = eclipse_core::comfy::GenerationRoute {
        route_name: "comfy".to_string(),
        base_url: url.trim().trim_end_matches('/').to_string(),
        api_key: None,
        timeout: eclipse_core::comfy::MIN_RENDER_DEADLINE,
    };
    let renderer = eclipse_core::comfy::Renderer::new(
        route,
        eclipse_core::config::ImageGenerationConfig::default(),
        eclipse_core::config::VideoGenerationConfig::default(),
        eclipse_core::config::MusicGenerationConfig::default(),
        std::path::PathBuf::new(),
        None,
        1,
    )?;
    renderer.probe().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// `#2350`: reconfiguring from Ollama Cloud to a keyless server left `api_key_env =
    /// "OLLAMA_API_KEY"` in the written file, so the old token was still resolved out of `.env` and
    /// sent as a Bearer header to the server the person had just configured without one.
    #[test]
    fn a_keyless_reconfiguration_stops_naming_the_token_an_earlier_install_wrote() {
        let held =
            "[provider]\nbase_url = \"https://ollama.com/v1\"\napi_key_env = \"OLLAMA_API_KEY\"\n";
        // `1` (server), a new URL, then Enter at "API key (empty = none)": nothing typed, and
        // `ECLIPSE_API_KEY` is not in `.env`, so the run has no key.
        let cleared = apply_api_key_env(held, "ECLIPSE_API_KEY", false);
        assert_eq!(
            config::toml_value(&cleared, "provider", "api_key_env").as_deref(),
            Some(""),
            "the file must name no key variable: {cleared}"
        );

        // With a key in hand the same line names the variable this run used.
        let named = apply_api_key_env(held, "ECLIPSE_API_KEY", true);
        assert_eq!(
            config::toml_value(&named, "provider", "api_key_env").as_deref(),
            Some("ECLIPSE_API_KEY")
        );

        // A variable only the environment holds is not a leftover: the name is the one this run
        // would write anyway, and the prompt's "keep" is about `.env`.
        let held_elsewhere = "[provider]\napi_key_env = \"MY_KEY\"\n";
        assert_eq!(
            apply_api_key_env(held_elsewhere, "MY_KEY", false),
            held_elsewhere
        );
    }

    /// `#869`: the prompts say `-` clears the search URL and the audio endpoint, but the answer
    /// became an empty string that the write step reads as "nothing wanted", so the old values
    /// stayed in the file.
    #[test]
    fn a_dash_at_the_search_and_audio_prompts_clears_the_values_the_file_holds() {
        let held = "[search]\nurl = \"http://searx.lan\"\n[audio]\ntranscribe = \"aux-audio\"\n";
        let cleared = apply_clears(held, asks_to_clear("-"), asks_to_clear(" none "), false);
        let parsed = config::parse_text(&cleared).unwrap();
        assert_eq!(parsed.search.url, "");
        assert_eq!(parsed.audio.transcribe, "");

        let kept = apply_clears(
            held,
            asks_to_clear(""),
            asks_to_clear("http://stt.lan/v1"),
            false,
        );
        assert_eq!(
            kept, held,
            "an empty or a typed answer is not a request to clear"
        );
    }

    /// `#1062`: a secret prompt still takes its answer, and the default note still means "keep".
    /// The echo guard is around the read, not around the value, so nothing about the answer moves.
    #[test]
    fn a_secret_answer_is_read_the_same_as_a_plain_one() {
        let mut typed: &[u8] = b"sk-test\n";
        let got = read_answer(&mut typed, "API key", None, true).unwrap();
        assert_eq!(got.as_deref(), Some("sk-test"));

        let mut enter: &[u8] = b"\n";
        let kept = read_answer(&mut enter, "API key", Some("(keep the saved key)"), true).unwrap();
        assert_eq!(kept.as_deref(), Some("(keep the saved key)"));

        let mut ended: &[u8] = b"";
        assert_eq!(
            read_answer(&mut ended, "API key", None, true).unwrap(),
            None
        );
    }

    /// `#2073`: `.env` is written before the config is proved, so the rollback that puts the config
    /// back has to put the secrets back too. A key typed for a setup that then failed used to stay
    /// behind — and so did the web token generated in the same run.
    #[test]
    fn a_rollback_puts_the_env_file_back_with_the_config() {
        let dir = tempfile::tempdir().unwrap();
        let dotenv = dir.path().join(".env");
        std::fs::write(&dotenv, "OLD_KEY=old\n").unwrap();
        let previous = std::fs::read_to_string(&dotenv).ok();

        // What the wizard does before it proves the config.
        config::save_dotenv_var(&dotenv, "OLD_KEY", "new").unwrap();
        config::save_dotenv_var(&dotenv, "ECLIPSE_WEB_AUTH_TOKEN", "generated").unwrap();
        assert!(std::fs::read_to_string(&dotenv)
            .unwrap()
            .contains("generated"));

        restore_file(&dotenv, previous.as_deref());
        assert_eq!(
            std::fs::read_to_string(&dotenv).unwrap(),
            "OLD_KEY=old\n",
            "the file is exactly what it was"
        );

        // A `.env` that did not exist before does not survive a failed run either.
        let fresh = dir.path().join("fresh.env");
        config::save_dotenv_var(&fresh, "API_KEY", "sk-test").unwrap();
        assert!(fresh.exists());
        restore_file(&fresh, None);
        assert!(!fresh.exists(), "a file the run created is removed");
    }

    #[test]
    fn clear_sentinel_clears_and_trims() {
        assert_eq!(clear_sentinel("-"), "");
        assert_eq!(clear_sentinel("  -  "), "");
        assert_eq!(clear_sentinel("none"), "");
        assert_eq!(
            clear_sentinel("http://127.0.0.1:8080/v1/"),
            "http://127.0.0.1:8080/v1"
        );
        assert_eq!(clear_sentinel("  http://x/v1/  "), "http://x/v1");
    }

    #[test]
    fn audio_setup_writes_the_dedicated_route_and_audio_section_and_loads_cleanly() {
        let starter = config::starter_config().unwrap();
        let edited = apply_audio_transcribe_setup(
            &starter,
            "http://127.0.0.1:18001/v1",
            "whisper-large-v3",
            false,
        );
        let parsed = config::parse_text(&edited).expect("edited starter parses");
        assert_eq!(parsed.audio.transcribe, "aux-audio");
        assert!(!parsed.audio.allow_cloud);
        let route = parsed
            .declared_routes()
            .into_iter()
            .find(|r| r.name == "aux-audio")
            .expect("aux-audio route declared");
        assert_eq!(route.config.base_url, "http://127.0.0.1:18001/v1");
        assert_eq!(route.config.model, "whisper-large-v3");
        parsed
            .validate_routes()
            .expect("local aux-audio route validates without allow_cloud");
    }

    /// `#587`: the wizard starts from the file it is about to write. With `base: None` it read the
    /// default install's config, so every default it offered belonged to an install the user was
    /// not editing.
    #[test]
    fn a_main_config_run_reads_the_file_it_writes() {
        let custom = Target {
            path: PathBuf::from("/custom/config.toml"),
            base: None,
            profile: None,
        };
        assert_eq!(
            custom.config_base(),
            Some(Path::new("/custom/config.toml")),
            "the defaults come from the custom file, not from ~/.eclipse/config.toml"
        );

        let overlay = Target {
            path: PathBuf::from("/home/x/.eclipse/profiles/work/config.toml"),
            base: Some(PathBuf::from("/home/x/.eclipse/config.toml")),
            profile: Some("work".into()),
        };
        assert_eq!(
            overlay.config_base(),
            Some(Path::new("/home/x/.eclipse/config.toml")),
            "a profile reads the base it is merged over"
        );

        let lone = Target {
            path: PathBuf::from("/home/x/.eclipse/profiles/work/config.toml"),
            base: None,
            profile: Some("work".into()),
        };
        assert_eq!(
            lone.config_base(),
            None,
            "no base means the loader's own default, not the overlay read twice"
        );
    }

    /// `#1439`: `read-only` wrote four keys and left `patch` at its `allow` default and `script` /
    /// `execute_code` at `ask`, so the preset a cautious user picks still let the model edit any
    /// existing file with no prompt and run arbitrary code on one `y`. Written through the two
    /// calls the wizard uses, then read back by the loader.
    #[test]
    fn the_read_only_preset_denies_every_tool_that_can_change_the_tree() {
        let mut text = config::starter_config().unwrap();
        for (name, policy) in Preset::ReadOnly.policies() {
            text = config::toml_set_string(&text, "tools", name, policy);
        }
        let parsed = config::parse_text(&text).expect("the preset's own config parses");
        let denied = [
            ("write_file", parsed.tools.write_file),
            ("patch", parsed.tools.patch),
            ("shell", parsed.tools.shell),
            ("fetch", parsed.tools.fetch),
            ("script", parsed.tools.script),
            ("execute_code", parsed.tools.execute_code),
            ("memory", parsed.tools.memory),
        ];
        for (tool, policy) in denied {
            assert_eq!(
                policy,
                config::Policy::Deny,
                "`read-only` must deny `{tool}`: it edits the tree or runs code"
            );
        }
        assert_eq!(
            parsed.tools.read_file,
            config::Policy::Allow,
            "and the one tool the preset promises stays"
        );

        // `trusting` is the other direction of the same list: what it says it allows, it allows.
        let mut trusting = config::starter_config().unwrap();
        for (name, policy) in Preset::Trusting.policies() {
            trusting = config::toml_set_string(&trusting, "tools", name, policy);
        }
        let parsed = config::parse_text(&trusting).unwrap();
        for (tool, policy) in [
            ("patch", parsed.tools.patch),
            ("script", parsed.tools.script),
            ("execute_code", parsed.tools.execute_code),
            ("memory", parsed.tools.memory),
        ] {
            assert_eq!(
                policy,
                config::Policy::Allow,
                "`trusting` allows `{tool}`, and used to leave it at a default"
            );
        }
    }

    /// `#1561`: `standard` claims to write "the defaults the starter config ships with", and it
    /// wrote `patch = "allow"` while `SHIPPED_SPELLING` pins `ask` — so the preset a first install
    /// picks let the model edit an existing file with no prompt, which is what the question above it
    /// offers to prevent. Every tool in the preset's own list is compared with the shipped file, so
    /// the next drift between the two tables fails here rather than in somebody's workspace.
    #[test]
    fn the_standard_preset_writes_what_the_starter_config_ships() {
        let shipped = config::parse_text(&config::starter_config().unwrap()).unwrap();
        let mut text = config::starter_config().unwrap();
        for (name, policy) in Preset::Standard.policies() {
            text = config::toml_set_string(&text, "tools", name, policy);
        }
        let written = config::parse_text(&text).expect("the preset's own config parses");

        fn policy_of(cfg: &config::Config, tool: &str) -> config::Policy {
            let tools = &cfg.tools;
            match tool {
                "read_file" => tools.read_file,
                "write_file" => tools.write_file,
                "patch" => tools.patch,
                "shell" => tools.shell,
                "fetch" => tools.fetch,
                "script" => tools.script,
                "execute_code" => tools.execute_code,
                "memory" => tools.memory,
                other => panic!("`{other}` is in the preset but not in this test's table"),
            }
        }

        for (name, _) in Preset::Standard.policies() {
            let want = policy_of(&shipped, name);
            assert_eq!(
                policy_of(&written, name),
                want,
                "`standard` must write `{name}` as the starter config ships it ({})",
                policy_word(want)
            );
        }
    }

    /// `#642`: the Ollama Cloud preset is the whole recipe — the cloud's address, the profile that
    /// knows its reasoning wire, and its own `.env` variable so a second provider's key cannot
    /// overwrite it. The wizard writes these; nothing about them is typed.
    #[test]
    fn the_ollama_cloud_preset_names_the_cloud_its_profile_and_its_own_key_variable() {
        let cloud = Home::OllamaCloud;
        assert_eq!(cloud.base_url(), Some("https://ollama.com/v1"));
        assert_eq!(cloud.profile(), Some("ollama-cloud"));
        assert_eq!(cloud.key_env(), Some("OLLAMA_API_KEY"));

        // A config already on either address offers that preset on Enter.
        assert_eq!(Home::of(Some("https://ollama.com/v1/")), cloud);
        assert_eq!(
            Home::of(Some("http://127.0.0.1:11434/v1")),
            Home::OllamaLocal
        );
        assert_eq!(Home::of(Some("http://127.0.0.1:8080/v1")), Home::Server);
        assert_eq!(Home::of(None), Home::Server);

        // The server preset asks, and writes `ECLIPSE_API_KEY` as it always has.
        assert_eq!(Home::Server.base_url(), None);
        assert_eq!(Home::Server.profile(), None);
        assert_eq!(Home::Server.key_env(), None);
    }
    /// `#1894`: re-running `setup` against a new endpoint used to print the new address and leave
    /// the old one in the file, and it never cleared `allow_cloud` on the way back to a local server.
    #[test]
    fn reconfiguring_audio_rewrites_the_route_it_already_wrote() {
        let before = "[provider]\nbase_url = \"http://old/v1\"\nmodel = \"m\"\n\n\
                      [[provider.route]]\nname = \"aux-audio\"\n\
                      base_url = \"http://old:18001/v1\"\nmodel = \"whisper-old\"\n\n\
                      [audio]\ntranscribe = \"aux-audio\"\nallow_cloud = true\n";
        let after =
            apply_audio_transcribe_setup(before, "http://new:18001/v1", "whisper-new", false);
        assert!(
            after.contains("base_url = \"http://new:18001/v1\""),
            "{after}"
        );
        assert!(!after.contains("http://old:18001"), "{after}");
        assert!(after.contains("model = \"whisper-new\""), "{after}");
        assert!(!after.contains("whisper-old"), "{after}");
        let cfg = config::parse_text(&after).unwrap();
        assert_eq!(cfg.audio.transcribe, "aux-audio");
        assert!(
            !cfg.audio.allow_cloud,
            "a local endpoint clears the flag: {after}"
        );

        // A first run still appends the block, exactly once.
        let fresh = apply_audio_transcribe_setup(
            "[provider]\nbase_url = \"http://x/v1\"\nmodel = \"m\"\n",
            "http://new/v1",
            "whisper",
            false,
        );
        assert_eq!(fresh.matches("name = \"aux-audio\"").count(), 1, "{fresh}");
        let cfg = config::parse_text(&fresh).unwrap();
        assert_eq!(cfg.audio.transcribe, "aux-audio");
        assert_eq!(cfg.provider.route.len(), 1, "{fresh}");
    }

    /// `#1919`: re-running `setup` against a new ComfyUI endpoint used to print the new address and
    /// leave the old `comfy` route in the file, and it never cleared `allow_cloud` on the way back
    /// to a local endpoint.
    #[test]
    fn reconfiguring_generation_rewrites_the_comfy_route_it_already_wrote() {
        let before = "[provider]\nbase_url = \"http://old/v1\"\nmodel = \"m\"\n\n\
                      [[provider.route]]\nname = \"comfy\"\n\
                      base_url = \"http://old:8188\"\nmodel = \"comfyui\"\n\n\
                      [generation]\ncomfyui = \"comfy\"\nallow_cloud = true\n";
        let after = apply_generation_setup(before, "http://new:8188", false);
        assert!(after.contains("base_url = \"http://new:8188\""), "{after}");
        assert!(!after.contains("http://old:8188"), "{after}");
        let cfg = config::parse_text(&after).unwrap();
        assert_eq!(cfg.generation.comfyui, "comfy");
        assert!(
            !cfg.generation.allow_cloud,
            "a local endpoint clears the flag: {after}"
        );
        assert_eq!(cfg.provider.route.len(), 1, "{after}");

        // A first run still appends the block, exactly once.
        let fresh = apply_generation_setup(
            "[provider]\nbase_url = \"http://x/v1\"\nmodel = \"m\"\n",
            "http://new:8188",
            true,
        );
        assert_eq!(fresh.matches("name = \"comfy\"").count(), 1, "{fresh}");
        let cfg = config::parse_text(&fresh).unwrap();
        assert_eq!(cfg.provider.route.len(), 1, "{fresh}");
        assert!(cfg.generation.allow_cloud, "{fresh}");
    }

    /// `#1970`: the "tools kept" summary reports each key's own policy. The four keys a preset
    /// writes that had no arm used to report `tools.fetch`'s word instead.
    #[test]
    fn the_kept_policies_summary_reports_each_tool_its_own_word() {
        let tools = config::ToolsConfig {
            fetch: config::Policy::Allow,
            patch: config::Policy::Deny,
            script: config::Policy::Ask,
            execute_code: config::Policy::Deny,
            memory: config::Policy::Ask,
            ..Default::default()
        };
        assert_eq!(tool_policy_word(&tools, "patch"), "deny");
        assert_eq!(tool_policy_word(&tools, "script"), "ask");
        assert_eq!(tool_policy_word(&tools, "execute_code"), "deny");
        assert_eq!(tool_policy_word(&tools, "memory"), "ask");
        assert_eq!(tool_policy_word(&tools, "fetch"), "allow");
    }

    /// `#1895`: answering `-` at the audio prompt leaves neither the key nor the route `setup` wrote,
    /// and a route the person references elsewhere is left alone.
    #[test]
    fn clearing_audio_removes_the_route_setup_wrote_and_leaves_a_hand_written_one() {
        let text = "[provider]\nbase_url = \"http://x/v1\"\nmodel = \"m\"\n\n\
                    [[provider.route]]\nname = \"aux-audio\"\n\
                    base_url = \"http://x:18001/v1\"\nmodel = \"whisper\"\n\n\
                    [audio]\ntranscribe = \"aux-audio\"\n";
        let cleared = apply_clears(text, false, true, false);
        assert!(!cleared.contains("aux-audio"), "{cleared}");
        let cfg = config::parse_text(&cleared).unwrap();
        assert_eq!(cfg.audio.transcribe, "");
        assert!(cfg.provider.route.is_empty(), "{cleared}");

        // Referenced elsewhere: the block stays.
        let shared = format!("{text}\n[vision]\nroute = \"aux-audio\"\n");
        let kept = apply_clears(&shared, false, true, false);
        assert!(kept.contains("name = \"aux-audio\""), "{kept}");
        assert_eq!(config::parse_text(&kept).unwrap().audio.transcribe, "");
    }

    /// `#1920`: removing the route `setup` wrote must not take the file's other
    /// `[[provider.route]]` blocks with it — `remove_route` used to drop every block it did not
    /// match, leaving `[generation] comfyui = "comfy"` pointing at a route that no longer existed.
    #[test]
    fn clearing_audio_keeps_the_other_routes_in_the_file() {
        let text = "[provider]\nbase_url = \"http://x/v1\"\nmodel = \"m\"\n\n\
                    [[provider.route]]\nname = \"comfy\"\n\
                    base_url = \"http://x:8188\"\nmodel = \"comfyui\"\n\n\
                    [[provider.route]]\nname = \"aux-audio\"\n\
                    base_url = \"http://x:18001/v1\"\nmodel = \"whisper\"\n\n\
                    [audio]\ntranscribe = \"aux-audio\"\n\n\
                    [generation]\ncomfyui = \"comfy\"\n";
        let cleared = apply_clears(text, false, true, false);
        assert!(!cleared.contains("aux-audio"), "{cleared}");
        let cfg = config::parse_text(&cleared).expect("the remaining routes still load");
        assert_eq!(cfg.provider.route.len(), 1, "{cleared}");
        assert_eq!(cfg.provider.route[0].name, "comfy");
        assert_eq!(cfg.generation.comfyui, "comfy");
    }

    /// `#2074`: the same rule for generation. Answering `-` at the ComfyUI prompt clears
    /// `[generation] comfyui` *and* the `comfy` route `setup` wrote, so a generation-only endpoint
    /// stops being listed as a chat route by the picker and checked for reachability by `doctor`. A
    /// `comfy` route the person references elsewhere stays.
    #[test]
    fn clearing_generation_removes_the_comfy_route_it_wrote() {
        let text = "[provider]\nbase_url = \"http://x/v1\"\nmodel = \"m\"\n\n\
                    [[provider.route]]\nname = \"aux-audio\"\n\
                    base_url = \"http://x:18001/v1\"\nmodel = \"whisper\"\n\n\
                    [[provider.route]]\nname = \"comfy\"\n\
                    base_url = \"http://x:8188\"\nmodel = \"comfyui\"\n\n\
                    [audio]\ntranscribe = \"aux-audio\"\n\n\
                    [generation]\ncomfyui = \"comfy\"\n";
        let cleared = apply_clears(text, false, false, true);
        let cfg = config::parse_text(&cleared).expect("the remaining routes still load");
        assert_eq!(cfg.generation.comfyui, "");
        assert_eq!(cfg.provider.route.len(), 1, "{cleared}");
        assert_eq!(cfg.provider.route[0].name, "aux-audio");

        // Referenced elsewhere: the block stays, and only the key is cleared.
        let shared = format!("{text}\n[vision]\nroute = \"comfy\"\n");
        let kept = apply_clears(&shared, false, false, true);
        assert!(kept.contains("name = \"comfy\""), "{kept}");
        assert_eq!(config::parse_text(&kept).unwrap().generation.comfyui, "");
    }

    /// `#1896`: the second-endpoint prompt must refuse `aux-audio` when the audio step claimed it in
    /// this run — `route_names` used to be seeded from the file alone, so a first run could pick the
    /// name twice and `validate_routes` rolled the whole run back afterwards.
    #[test]
    fn the_second_endpoint_refuses_the_names_this_run_claimed() {
        let names = seeded_route_names(Vec::new(), false, true);
        assert!(names.iter().any(|n| n == "aux-audio"), "{names:?}");
        let names = seeded_route_names(Vec::new(), true, false);
        assert!(names.iter().any(|n| n == "comfy"), "{names:?}");
        // Already in the file: not pushed twice.
        let names = seeded_route_names(vec!["aux-audio".into()], false, true);
        assert_eq!(names, vec!["aux-audio".to_string()]);
    }
}
