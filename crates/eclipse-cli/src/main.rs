mod approve;
mod bang;
mod bg;
mod checkpoints_cli;
mod compact_cli;
mod cron_cli;
mod docs_cli;
mod farewell;
mod gateway_cli;
mod gateway_view;
mod generation_cli;
mod loops_cli;
mod markdown;
mod plugins_cli;
mod profiles_cli;
mod provider_report;
mod reasoning_cli;
mod release;
mod repl;
mod retry;
mod scripts_cli;
mod settings_cli;
mod setup;
mod skills_cli;
mod status;
mod term;
mod tracelog;
mod tui;
mod ui;
mod upgrade;
mod verify_cli;
mod web_cmd;
// `yolo` moved to the core crate (#285): the dashboard needs the same switch and the same
// wording, and a message worded twice is a message that says two different things.
use eclipse_core::yolo;

use anyhow::{bail, Context, Result};
use approve::{AlwaysAllows, DeferAll, SessionAllows, TtyApprover};
use clap::{Parser, Subcommand};
use eclipse_core::cancel::Cancel;
use eclipse_core::config::{self, process_env, Config, Policy};
use eclipse_core::context_files;
use eclipse_core::loops;
use eclipse_core::message::Role;
use eclipse_core::plugins;
use eclipse_core::router::describe_hops;
use eclipse_core::runtime::{Agent, AgentEvent, RunOptions, Validator};
use eclipse_core::session::{
    now_ms, AutoPrune, CancelRun, ExportFormat, SessionStore, PRUNE_CONFIRM_ABOVE,
};
use eclipse_core::tasks;
use eclipse_core::tools::{AllowAll, Approver, ToolRegistry};
use eclipse_core::tools_delegate::describe_children;
use eclipse_core::usage::TurnUsage;
use eclipse_core::Error;
use std::io::{IsTerminal, Read, Write};
use std::path::Path;
use std::path::PathBuf;
use ui::{cells, clip, format_utc, pad, sanitize, EventPrinter, Style};

/// `#3044`: the miss warning used to send the reader to `eclipse notices --all`, which clap
/// refuses — bare `eclipse notices` already lists everything; `--ack all` marks them all read.
const NOTICES_MISS: &str = "no notice with that id — `eclipse notices` lists them";

/// How a server's credential variable is named in a sentence (`#3059`).
///
/// The two sites that print it wrote `token_env = {:?}`, so an unset one read `token_env = ""`
/// — Rust's debug formatting leaked into prose, and an empty pair of quotes says nothing.
fn token_env_text(var: Option<&str>) -> String {
    match var {
        Some(var) if !var.is_empty() => format!("`token_env = \"{var}\"`"),
        _ => "an unset `token_env`".to_string(),
    }
}

#[derive(Parser)]
#[command(name = "eclipse", version, about = "Self-hosted personal AI assistant")]
struct Cli {
    /// Path to config file (default: <home>/config.toml, home = $ECLIPSE_HOME or ~/.eclipse)
    #[arg(long, global = true, env = "ECLIPSE_CONFIG")]
    config: Option<PathBuf>,
    /// Resume this session in the interactive REPL
    #[arg(long, short = 's')]
    session: Option<String>,
    /// Reopen the most recently used session for this profile, without knowing its id.
    /// `-s <id>` stays the precise form; this is the one you use twenty times a day.
    #[arg(long = "continue", short = 'c', conflicts_with = "session")]
    continue_session: bool,
    /// Auto-approve tools whose policy is "ask" (dangerous)
    #[arg(long, short = 'y', global = true)]
    yes: bool,
    /// Use the line-based REPL instead of the full-screen interface
    #[arg(long)]
    plain: bool,
    /// Use this model instead of `[provider] model`, for this run or interface session.
    /// The configuration file is not changed.
    #[arg(long, global = true)]
    model: Option<String>,
    /// Use only this named route (`[[provider.route]]`, or `default`) and never fall back from
    /// it. Without it, `ECLIPSE_ROUTE` is read; without that, `[provider] fallback` applies.
    #[arg(long, global = true, value_name = "NAME")]
    route: Option<String>,
    /// Use a profile: its config overlay, its own sessions, its own plugins
    /// (default: `default`, or $ECLIPSE_PROFILE)
    #[arg(long, global = true, env = "ECLIPSE_PROFILE")]
    profile: Option<String>,
    /// Start no MCP server for this command: their tools are not offered and no process is
    /// spawned. For a server that hangs or crashes, and for a run that must not pay for one
    #[arg(long = "no-mcp", global = true)]
    no_mcp: bool,
    #[command(subcommand)]
    command: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Set up (or reconfigure) the model server, the tools and the dashboard, interactively
    Setup,
    /// Run a single prompt and print the reply ("-" reads the prompt from stdin)
    Run {
        prompt: Vec<String>,
        /// Continue an existing session
        #[arg(long, short = 's')]
        session: Option<String>,
        /// Stop after this many model <-> tool round-trips (default: [agent] max_iterations).
        /// 1 is the minimum: a run allowed no request is not a run.
        #[arg(long, value_name = "N")]
        max_iterations: Option<usize>,
        /// Stop the turn, wall clock, after this many seconds (0 for no limit). Overrides
        /// `[agent] turn_timeout_secs` for this run. The turn ends with a summary of what it did.
        #[arg(long, value_name = "N")]
        timeout: Option<u64>,
        /// Record this run's provider traffic to a cassette file under <state>/cassettes/
        #[arg(long, value_name = "NAME", conflicts_with = "replay_cassette")]
        cassette: Option<String>,
        /// Replay this run from a cassette file instead of the network
        #[arg(long, value_name = "NAME")]
        replay_cassette: Option<String>,
        /// Do not wait for an answer to a gated call: record it, write the waiting set to this
        /// file, and exit (status 3) so another process can answer it with `eclipse approve`.
        /// The opposite of `--yes`, which answers everything in advance — the run says so if both
        /// are asked for at once.
        #[arg(long, value_name = "FILE")]
        approvals_out: Option<std::path::PathBuf>,
        /// Require the reply to be JSON matching this schema: a file path, or the schema inline.
        /// Sent as `response_format`; a reply that does not parse gets one retry carrying the
        /// error, then exit status 4. Defaults to [agent] output_schema.
        #[arg(long, value_name = "FILE|JSON")]
        schema: Option<String>,
        /// Keep `<state>/tasks/<id>.json` up to date while this run works, and write how it ended.
        /// Set by `/bg`, which chose the id and printed it; not a flag to type by hand.
        #[arg(long, hide = true, value_name = "ID")]
        task: Option<String>,
    },
    /// Answer the tool calls a paused run left waiting, and pick the run back up
    Approve {
        /// The session whose calls are waiting
        session: String,
        /// Approve every waiting call
        #[arg(long)]
        all: bool,
        /// Approve one waiting call, counting from 1 in the order `--list` prints them
        #[arg(long, value_name = "N", value_delimiter = ',')]
        index: Vec<usize>,
        /// Deny instead of approving, with the reason the model will read
        #[arg(long, value_name = "REASON")]
        deny: Option<String>,
        /// Print what is waiting and change nothing
        #[arg(long)]
        list: bool,
        /// Record the answer but do not continue the run
        #[arg(long)]
        no_resume: bool,
    },
    /// Move an install from the old XDG layout into `~/.eclipse`
    ///
    /// Runs automatically on the first command after an upgrade, printing what it moves. This is
    /// the same code with the moving turned off, for looking first.
    Migrate {
        /// Print the moves without making them
        #[arg(long)]
        dry_run: bool,
    },
    /// Prompts that run on a timer: what is scheduled, and the tick the timer invokes
    Cron {
        #[command(subcommand)]
        action: CronCmd,
    },
    /// Keep the dashboard and the API up as one process
    Gateway {
        #[command(subcommand)]
        action: GatewayCmd,
    },
    /// Manage configuration
    Config {
        #[command(subcommand)]
        action: ConfigCmd,
    },
    /// Reach for each thing that can be wrong, and say what to do about it
    #[command(after_help = "EXAMPLES:\n  \
        eclipse doctor\n  \
        eclipse doctor --fix          # create what is missing, fix permissions, clear stale locks\n  \
        eclipse doctor --enable my-plugin")]
    Doctor {
        /// Apply the repairs that are safe to make unattended
        #[arg(long)]
        fix: bool,
        /// Exit 1 on warnings too, for a script or a CI step
        #[arg(long)]
        strict: bool,
        /// Machine-readable: one JSON object per finding
        #[arg(long)]
        json: bool,
        /// Do not ask the provider endpoint anything
        #[arg(long)]
        offline: bool,
        /// Put a plugin back into [plugins] enabled
        #[arg(long, value_name = "PLUGIN")]
        enable: Option<String>,
        /// Recover one malformed state file, or re-probe one doctor area: a state file moves aside
        /// to `<name>.bad-<ms>` and a fresh one is written (`#3019`), an area is asked again and
        /// nothing is written (`#3006`). Never automatic — `--fix` does neither
        #[arg(long, value_name = "FILE|AREA")]
        repair: Option<String>,
    },
    /// Inspect stored sessions
    Sessions {
        #[command(subcommand)]
        action: SessionsCmd,
    },

    /// What this install has to tell you without being asked: failed jobs, turns that died
    #[command(after_help = "EXAMPLES:\n  \
        eclipse notices              # everything that has happened\n  \
        eclipse notices --ack all    # mark them all read\n  \
        eclipse notices --ack <ID>   # mark one read")]
    Notices {
        /// Mark one notice read, or `all` for every one
        #[arg(long, value_name = "ID")]
        ack: Option<String>,
        /// Print the feed as JSON
        #[arg(long)]
        json: bool,
    },

    /// Run several read-only agents on one task, and read the runs that were started (`#171`)
    Flares {
        #[command(subcommand)]
        action: FlaresCmd,
    },
    /// The generation lanes: which graph each one runs, and where that graph comes from
    #[command(after_help = "EXAMPLES:\n  \
        eclipse generation templates\n  \
        eclipse generation templates --export   # write the shipped graphs out to be edited")]
    Generation {
        #[command(subcommand)]
        action: GenerationCmd,
    },
    /// Inspect plugins: what is installed, what is enabled, what failed to load
    Plugins {
        #[command(subcommand)]
        action: PluginsCmd,
    },

    /// MCP servers: what is configured, where, and whether it actually starts
    Mcp {
        #[command(subcommand)]
        action: McpCmd,
    },
    /// Inspect profiles
    Profiles {
        #[command(subcommand)]
        action: ProfilesCmd,
    },
    /// Show exactly what goes into the system prompt, and from where
    Context {
        #[command(subcommand)]
        action: ContextCmd,
    },
    /// Compile a session's dropped middle, and measure the document that comes out
    Compact {
        #[command(subcommand)]
        action: CompactCmd,
    },
    /// Read and edit what the agent remembers between sessions
    Memory {
        #[command(subcommand)]
        action: MemoryCmd,
    },
    /// Inspect skills: what exists, where each came from, which are broken
    Skills {
        #[command(subcommand)]
        action: SkillsCmd,
    },
    /// Does the artifact in this tree actually work? Run the recipe the project declares
    Verify {
        /// Project root (default: the current directory)
        path: Option<String>,
        /// Print the recipe that would run, and run nothing
        #[arg(long)]
        detect_only: bool,
        /// Write the recipe to .eclipse/environment.json
        #[arg(long)]
        save: bool,
        /// Machine-readable result
        #[arg(long)]
        json: bool,
        /// Run only this phase (repeatable): bootstrap, build, test, start
        #[arg(long)]
        phase: Vec<String>,
        /// Per-phase timeout in seconds
        #[arg(long)]
        timeout: Option<u64>,
        /// How long a declared `start` gets to answer, in seconds
        #[arg(long)]
        ready_timeout: Option<u64>,
    },
    /// The files the agent edits, snapped before and restorable after: list, diff, roll back
    Checkpoints {
        #[command(subcommand)]
        action: Option<CheckpointsCmd>,
    },
    /// The scripts the agent has written: list them, run one, read one
    Scripts {
        #[command(subcommand)]
        action: ScriptsCmd,
    },
    /// The dashboard's human sign-in: a username and a password, stored as a hash in `.env`
    Web {
        #[command(subcommand)]
        action: WebCmd,
    },
    /// Ask the configured server which models it serves
    Models,

    /// Show (or reset) which routes are benched, and why (`#2608`)
    ///
    /// A route that failed is benched for a cooling-off window so the next run, cron tick or
    /// flare does not pay its connect timeout again. This reads that table: what is open, how
    /// long is left, and the last error. `--reset` clears one, which is what to run after fixing
    /// the server or topping up the account.
    Route {
        #[command(subcommand)]
        action: RouteCmd,
    },

    /// Inspect the tools the model is offered, and the schema that describes them
    Tools {
        #[command(subcommand)]
        action: ToolsCmd,
    },
    /// Call a tool through the bridge of the run that started this program
    ///
    /// This is what a script or `execute_code` program uses: `eclipse tool patch '{"path": …}'`.
    /// Outside a run there is no bridge and the command exits 2; a plugin's own tool can be
    /// checked outside a run with `eclipse plugins test <tool> [args]`.
    #[command(name = "tool")]
    ToolCall {
        /// The tool to call
        name: String,
        /// Its arguments as JSON. Reads stdin when omitted.
        #[arg(default_value = "")]
        arguments: String,
    },
    /// Update this install: a checkout is pulled and rebuilt, a release tarball is downloaded
    /// and swapped in. Config and sessions are not touched
    Upgrade {
        /// Only report: exit 0 when current, 1 when behind (printing the commits an upgrade
        /// would take, or the tag a release install would fetch), 2 on error
        #[arg(long, conflicts_with = "dry_run")]
        check: bool,
        /// Print every command an upgrade would run; run none that changes anything
        #[arg(long)]
        dry_run: bool,
        /// Do not restart the gateway afterwards: it keeps the old build in memory until it is
        /// restarted by hand
        #[arg(long)]
        no_restart: bool,
        /// Wait this many seconds for live runs to end, instead of refusing on the first one.
        /// `/upgrade` passes 300: it runs in a detached unit, where a refusal reaches nobody
        #[arg(long, value_name = "SECS", default_value_t = 0, conflicts_with_all = ["check", "dry_run"])]
        wait_for_idle: u64,
    },
}

#[derive(Subcommand)]
enum ContextCmd {
    /// Every context file layer, with character counts and anything truncated or dropped
    Show,
    /// The handoff that would replace the dropped middle of a session, printed in full
    Handoff {
        /// Session to compile. Its transcript is only read.
        #[arg(short, long)]
        session: String,
        /// Characters to compile to (default: `[context] handoff_chars`)
        #[arg(long)]
        chars: Option<usize>,
        /// Machine-readable: the handoff and what it was built from
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum CompactCmd {
    /// Compile a session's dropped middle twice and re-read every `[#N]` from its row
    Verify {
        /// Session to compile. Its transcript is only read.
        #[arg(short, long)]
        session: String,
        /// Characters to compile to (default: `[context] handoff_chars`)
        #[arg(long)]
        chars: Option<usize>,
        /// Compile twice and compare the bytes: the determinism claim, checked
        #[arg(long)]
        determinism: bool,
        /// Machine-readable: what was measured and what did not check out
        #[arg(long)]
        json: bool,
    },
    /// Measure a compile against the transcript: wall clock, size, and the facts it did not keep
    Compare {
        /// Session to compile. Its transcript is only read.
        #[arg(short, long)]
        session: String,
        /// Characters to compile to (default: `[context] handoff_chars`)
        #[arg(long)]
        chars: Option<usize>,
        /// Machine-readable: the tallies, the ratios, and every log line that failed
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum MemoryCmd {
    /// List the entries in MEMORY.md
    List,
    /// Open MEMORY.md in $EDITOR
    Edit,
    /// Drop the oldest entries until the file fits its budget
    Prune,
}

#[derive(Subcommand)]
enum SkillsCmd {
    /// Every skill found: name, source, path, and why it is broken if it is
    List {
        /// Machine-readable: one JSON object per skill
        #[arg(long)]
        json: bool,
    },
    /// One skill in full: its frontmatter, its body and the files it ships
    View { name: String },
    /// Exit non-zero if any skill is broken, naming each one
    Validate,
    /// Copy a skill in from a directory or a git ref, and record where it came from
    Install {
        /// `git:github.com/user/repo@v1`, or a path to a skill directory
        source: String,
        /// Which directory inside the source is the skill. Defaults to the source itself
        #[arg(long)]
        name: Option<String>,
        /// Install whatever the source's `skills.json` names
        #[arg(long)]
        set: bool,
        /// Machine-readable: one JSON object
        #[arg(long)]
        json: bool,
    },
    /// Re-fetch an installed skill at the ref it was installed at
    Update {
        /// The skill to update; omit with `--all`
        name: Option<String>,
        /// Every skill this command installed
        #[arg(long)]
        all: bool,
        /// Machine-readable: one JSON object
        #[arg(long)]
        json: bool,
    },
}

/// `eclipse checkpoints …`: the shadow-git store the runtime snapshots into (`#897`).
#[derive(Subcommand)]
enum CheckpointsCmd {
    /// What the store holds: its size, the projects in it, and how many snapshots each has
    Status {
        /// Machine-readable: one JSON object
        #[arg(long)]
        json: bool,
    },
    /// One project's snapshots, newest first. The numbers here are what `rollback` takes
    List {
        /// The project directory; defaults to the current directory
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Machine-readable: one JSON object
        #[arg(long)]
        json: bool,
    },
    /// Put a snapshot back. The tree is snapshotted first, so a rollback can be undone; files
    /// edited by hand after the agent wrote them are kept, and nothing is deleted without --all
    Rollback {
        /// The snapshot number `list` prints (1 = newest), or a hash prefix
        n: String,
        /// The project directory; defaults to the current directory
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Overwrite hand-edits too, restoring the tree as it was
        #[arg(long)]
        all: bool,
        /// Restore only this file, relative to the project
        #[arg(long)]
        file: Option<String>,
        /// Report what a rollback would restore, overwrite and delete, and change nothing
        #[arg(long)]
        dry_run: bool,
    },
    /// Show what a snapshot would change, as a unified diff
    Diff {
        /// The snapshot number `list` prints (1 = newest), or a hash prefix
        n: String,
        /// The project directory; defaults to the current directory
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Show only this file, relative to the project
        #[arg(long)]
        file: Option<String>,
    },
    /// Drop snapshots past the caps and reclaim the space
    Prune,
}

/// `eclipse web …`: the dashboard's own verbs, as opposed to the server it runs.
#[derive(Subcommand)]
enum WebCmd {
    /// Set the dashboard's username and password. The password is hashed into `.env` and never
    /// printed, logged or written in plain text
    Passwd {
        /// The username. Kept from `.env` when omitted, and asked for when there is none
        user: Option<String>,
        /// Read the password from stdin instead of prompting (one line; for scripts and
        /// containers, where there is no terminal to turn echo off on)
        #[arg(long)]
        stdin: bool,
    },
}

#[derive(Subcommand)]
enum ScriptsCmd {
    /// Every script: name, description and path
    List {
        /// Machine-readable: one JSON object per script
        #[arg(long)]
        json: bool,
    },
    /// Run a script, with this terminal's stdio, and exit with its exit code
    Run {
        name: String,
        /// Seconds this run may take before it is stopped (capped by `[tools] shell_timeout_secs`)
        #[arg(long, value_name = "SECS")]
        timeout: Option<u64>,
        /// Arguments for the script (everything after the name, flags included)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Print a script as it is, shebang included
    Cat { name: String },
}

#[derive(Subcommand)]
enum RouteCmd {
    /// Which routes are benched, how long is left, and the last error (`#2608`)
    Health {
        /// Machine-readable: one JSON row per route
        #[arg(long)]
        json: bool,
        /// Forget one route's health — what to run once the server is fixed or the account is
        /// topped up. A route not named keeps its row.
        #[arg(long, value_name = "NAME")]
        reset: Option<String>,
    },
}

#[derive(Subcommand)]
enum ToolsCmd {
    /// Every registered tool: policy, where it came from, whether the model is offered it
    List {
        /// Machine-readable: one JSON descriptor per tool
        #[arg(long)]
        json: bool,
    },
    /// One JSON Schema document describing every tool call this configuration allows
    Schema,
}

#[derive(Subcommand)]
enum GenerationCmd {
    /// Which graph each lane would run, and whether it is a file or the copy shipped in the binary
    Templates {
        /// Write the graphs shipped in this binary into the template directory, so they can be
        /// edited; a file already there is kept
        #[arg(long)]
        export: bool,
        /// With --export: replace files that are already there
        #[arg(long, requires = "export")]
        force: bool,
        /// Write there instead of `[generation] template_dir`
        #[arg(long, value_name = "DIR")]
        dir: Option<std::path::PathBuf>,
    },
}

#[derive(Subcommand)]
enum PluginsCmd {
    /// List every plugin directory and whether it loads
    List {
        #[arg(long)]
        json: bool,
    },
    /// Copy a plugin in from a directory or a git ref, or by name from an index (`#2713`).
    /// Its tools still ask before they run
    Install {
        /// `git:github.com/user/repo@v1`, a path to the plugin directory, or a name an index
        /// knows (`pdf-tools`, or `pdf-tools@1.2.0` to pin a version)
        source: String,
        /// Which directory inside the source is the plugin. Defaults to the source itself
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Find a plugin in the indexes this install reads
    Search {
        /// A word from a plugin's name, title, description or author. Empty lists every entry
        #[arg(default_value = "")]
        query: String,
        #[arg(long)]
        json: bool,
    },
    /// The index files this install reads, and what each answered last time
    Index {
        #[command(subcommand)]
        action: PluginsIndexCmd,
    },
    /// Re-fetch an installed plugin at the ref it was installed at
    Update {
        name: Option<String>,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// Run one plugin tool outside a run, with the exact stdin envelope a real call sends
    ///
    /// Use it to check a plugin's runtime contract: prints stdout, stderr and the exit code,
    /// and exits 1 when the command did not exit 0.
    Test {
        /// The tool name, as `plugins list` shows it
        tool: String,
        /// Its arguments as JSON. Reads stdin when omitted.
        #[arg(default_value = "")]
        arguments: String,
        #[arg(long)]
        json: bool,
    },
}

/// `eclipse plugins index add|list|remove` (`#2713`): the pointer list, not a marketplace.
#[derive(Subcommand)]
enum PluginsIndexCmd {
    /// Read one index file at a URL and remember it
    Add {
        /// The URL of a plugin index JSON document
        url: String,
        #[arg(long)]
        json: bool,
    },
    /// The indexes this install reads, and what each listed last time
    List {
        #[arg(long)]
        json: bool,
    },
    /// Forget one index. Nothing already installed is touched
    Remove { url: String },
}

// `Add` carries eleven optional flags and the rest carry a name; that is a subcommand enum doing its
// job, not a hot path where a fat variant costs anything. Boxed, clap would need an `Args` impl on
// the box, which buys nothing but indirection.
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
enum McpCmd {
    /// Every server, where it is declared, and what it contributed (`#352`)
    List {
        #[arg(long)]
        json: bool,
    },
    /// Start one server and report the handshake, not the promise
    Test { name: String },
    /// Declare a server in config.toml (`#352`)
    Add {
        /// The name it is addressed by and shown under
        name: String,
        /// HTTP endpoint; implies `transport = "http"` unless `--command` is given
        #[arg(long)]
        url: Option<String>,
        /// Program to start, for a stdio server
        #[arg(long)]
        command: Option<String>,
        /// One argument for `--command`; repeatable, in order (`--arg=-y` for a leading dash)
        #[arg(long = "arg", value_name = "ARG", allow_hyphen_values = true)]
        args: Vec<String>,
        /// "stdio" (the default) or "http"
        #[arg(long)]
        transport: Option<String>,
        /// Prefix for the registered tool names, e.g. `fs_`
        #[arg(long)]
        prefix: Option<String>,
        /// "ask" (the default), "allow" or "deny" — for every tool the server offers
        #[arg(long)]
        policy: Option<String>,
        /// Name of the environment variable holding a bearer token (never the token)
        #[arg(long)]
        token_env: Option<String>,
        /// Per-call ceiling in seconds (default 30, capped at 600)
        #[arg(long)]
        timeout: Option<u64>,
        /// Variable names copied from the agent's environment; repeatable
        #[arg(long = "env", value_name = "VAR")]
        env: Vec<String>,
        /// Declare it switched off
        #[arg(long)]
        disabled: bool,
        /// Mint the credential with an OAuth flow instead of reading `--token-env` (`mcp auth`)
        #[arg(long)]
        oauth: bool,
    },
    /// Mint an OAuth credential for an entry: opens a browser, writes the file, never prints the token
    Auth {
        /// The `[[mcp]]` entry to mint a credential for
        name: String,
        /// Print the authorization URL and do not try to open a browser (a headless box)
        #[arg(long)]
        no_browser: bool,
        /// Seconds to wait for the browser to come back to the loopback redirect
        #[arg(long, default_value_t = 300)]
        timeout: u64,
    },
    /// Delete a server's entry from config.toml and its credential file
    Remove { name: String },
    /// Switch a server back on
    Enable { name: String },
    /// Switch a server off without deleting its entry
    Disable { name: String },
}

#[derive(Subcommand)]
enum ProfilesCmd {
    /// List profiles, their config overlays and their sessions
    List,
}

#[derive(Subcommand)]
/// A clap parse tree, built once and dropped. Its largest variant carries `Add`'s many flags, and
/// the difference between variants is a few dozen bytes in a value that lives for one dispatch —
/// boxing it would put every argument behind a pointer for no reader's benefit.
#[allow(clippy::large_enum_variant)]
enum CronCmd {
    /// What is scheduled, what ran, and when it fires next
    List {
        /// The same struct the dashboard renders, for a script
        #[arg(long)]
        json: bool,
    },
    /// One tick: run the jobs that are due (this is what the timer invokes)
    Run {
        /// Run this job whether or not it is due
        name: Option<String>,
        /// Run every enabled job now, due or not
        #[arg(long)]
        force: bool,
        /// What ran, one object per job, for a script
        #[arg(long)]
        json: bool,
    },
    /// Schedule a prompt
    Add {
        #[arg(long)]
        name: String,
        /// `every 30m`, `hourly`, `daily 07:30`, `weekly mon 09:00` or `once 2026-12-09T07:30`
        #[arg(long)]
        schedule: String,
        /// What the job says. Omit it when the job is a `--script`.
        #[arg(long)]
        prompt: Option<String>,
        /// A command this job runs instead of a prompt: argv, no shell, no model, no session.
        /// Its stdout is the answer. The first argument is the program.
        #[arg(long = "script", value_name = "ARGV", num_args = 1.., allow_hyphen_values = true)]
        script: Vec<String>,
        /// Only run when this URL's body has changed since the last run. Read every tick for
        /// nothing; the first tick after the job gains a monitor always runs.
        #[arg(long = "monitor-url", value_name = "URL")]
        monitor_url: Option<String>,
        /// Only run when this command's output has changed: argv, no shell. Its stdout is compared,
        /// not delivered.
        #[arg(long = "monitor-script", value_name = "ARGV", num_args = 1.., allow_hyphen_values = true)]
        monitor_script: Vec<String>,
        /// Give this job the most recent output of another job. Repeat for several; the job has to
        /// appear above this one in the file.
        #[arg(long = "context-from", value_name = "JOB")]
        context_from: Vec<String>,
        /// Give this job its own previous output.
        #[arg(long)]
        continuity: bool,
        /// Also write the reply to this file (`~/notes/brief.md`)
        #[arg(long)]
        deliver: Option<String>,
        /// Pin the job to one route, instead of following the config's chain
        #[arg(long)]
        route: Option<String>,
        /// Start here, instead of wherever the timer starts
        #[arg(long)]
        workdir: Option<String>,
        /// Load this skill before the prompt runs; may be repeated
        #[arg(long = "skill")]
        skills: Vec<String>,
        /// Demand a shape: a path to a JSON schema, or the schema itself. The reply is checked
        /// and a job whose answer misses it counts as failed
        #[arg(long)]
        schema: Option<String>,
        /// Cap this job's turns (`#3004`); without it the job inherits `[agent] max_iterations`
        #[arg(long, value_name = "N")]
        max_iterations: Option<usize>,
        /// Resume this session between ticks instead of starting cold each time (`#3004`); a
        /// session that does not exist yet is created on the job's own lane
        #[arg(long, value_name = "SESSION")]
        session: Option<String>,
    },
    /// Remove a job, leaving every other one as it was
    Remove { name: String },
    /// Stop a job firing without forgetting it: the prompt and its history stay
    Disable { name: String },
    /// Let a disabled job fire again
    Enable { name: String },
    /// The most recent runs of a job, newest first
    Logs {
        name: String,
        #[arg(long, default_value_t = cron_cli::DEFAULT_LOGS)]
        limit: usize,
        /// The runs as the dashboard reads them: the answer, the text, and how much more there is
        #[arg(long)]
        json: bool,
    },
    /// Install and enable the systemd user timer that runs `cron run` every minute
    InstallTimer,
    /// Disable and remove that timer
    RemoveTimer,
}

#[derive(Subcommand)]
enum GatewayCmd {
    /// Run in the foreground: the same thing the service does, in this terminal
    Run,
    /// Write the user unit and enable it
    Install,
    /// Start the service and enable it: the inverse of `stop`
    Start,
    /// Restart the service without changing whether it is enabled
    Restart,
    /// Stop the service and disable the unit
    Stop,
    /// Stop, disable and remove the unit
    Uninstall,
    /// Is the service up?
    Status,
}

#[derive(Subcommand)]
enum ConfigCmd {
    /// Write a starter config file
    Init {
        #[arg(long)]
        force: bool,
    },
    /// Print the config file path
    Path,
    /// Print the effective configuration (API key redacted)
    Show,
    /// List every key this build reads, with its current and default value
    Keys {
        /// Machine-readable: one JSON object per key
        #[arg(long)]
        json: bool,
    },
    /// Change one key, in place: `config set provider.model qwen3.8-27b`
    Set {
        /// `provider.model` — `config keys` lists them
        key: String,
        /// Read as TOML when it parses (`3`, `true`, `["a"]`), as a string otherwise
        value: String,
    },
    /// Comment a key out, so the file falls back to its default
    Unset { key: String },
    /// The manual: every setting, what it does, and what it accepts
    Docs {
        /// `html` writes the page beside the config; `json` and `text` print to stdout
        #[arg(long, value_name = "FORMAT", default_value = "html", value_parser = ["html", "json", "text"])]
        format: String,
        /// Write the page somewhere else; `-` prints it to stdout
        #[arg(long, value_name = "PATH")]
        out: Option<String>,
        /// Open the page in a browser afterwards (html only)
        #[arg(long)]
        open: bool,
    },
    /// Explain one key: `eclipse config explain provider.temperature`
    Explain { key: String },
    /// Bring the file forward: add the settings a newer build reads, leave your values alone
    Migrate {
        /// Print what would change and write nothing
        #[arg(long)]
        dry_run: bool,
        /// Machine-readable: one JSON object per change
        #[arg(long)]
        json: bool,
    },
    /// Report config keys that nothing in this build reads
    Check {
        /// Exit 1 when there is something to report, for a script or a CI step
        #[arg(long)]
        strict: bool,
        /// Machine-readable: one JSON object per key, with the file and the hint
        #[arg(long)]
        json: bool,
    },
}

/// A token count as a run prints it: `?` when the server did not report one, rather than a zero
/// that reads like "it was free".
fn count_tokens(tokens: Option<u64>) -> String {
    tokens.map_or_else(|| "?".to_string(), |n| n.to_string())
}

#[derive(Subcommand)]
enum FlaresCmd {
    /// Split a task into N jobs and run them as sibling agents on their own routes
    Run {
        /// The task, in one sentence. It is split, then each part is handed to one agent
        task: Vec<String>,
        /// How many jobs to split it into (default: [flares] count)
        #[arg(long, short = 'n', value_name = "N")]
        count: Option<usize>,
        /// Print the split and dispatch nothing
        #[arg(long)]
        dry_run: bool,
        /// Allow each flare to use `write_file` and `patch` in its own isolated git worktree branch
        #[arg(long)]
        write: bool,
        /// How the answers come back: `concat` (default) or `lead` (the lead writes the merge)
        #[arg(long, value_name = "concat|lead")]
        merge: Option<String>,
    },
    /// The runs that were started: state, routes, jobs, tokens
    List {
        /// How many to show, newest first
        #[arg(long, value_name = "N", default_value = "20")]
        limit: usize,
    },
    /// One run, its answers and one line per child
    Show {
        /// The run id, as `flares list` prints it
        run: String,
    },
    /// Ask a run to stop: queued children are dropped, running ones stop at their next boundary
    Cancel {
        /// The run id
        run: String,
    },
}

#[derive(Subcommand)]
enum SessionsCmd {
    /// List sessions, newest first
    List {
        /// Include the archived ones, marked; out of the list otherwise
        #[arg(long)]
        archived: bool,
        /// Show only sessions carrying this tag (`#3016`)
        #[arg(long)]
        tag: Option<String>,
        /// Show only sessions recorded in this project (`#2994`). Defaults to the workspace this
        /// command runs in; `any` lists every project's sessions, and a row with no recorded
        /// workspace matches every project.
        #[arg(long)]
        workspace: Option<String>,
    },
    /// Print a session transcript
    Show {
        id: String,
        /// Only the last N messages, for a look before switching into it
        #[arg(long)]
        last: Option<usize>,
    },
    /// Find sessions by what was said in them (message text and tool arguments)
    Search {
        /// Words to look for; all of them must appear in the same message
        query: Vec<String>,
        /// Maximum number of hits
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Delete a session (its transcript, title and memory)
    Delete { id: String },
    /// Give a session a title, shown by `sessions list` and the dashboard
    Rename { id: String, title: String },
    /// Keep a session at the top of every listing and out of reach of every prune
    Pin { id: String },
    /// Undo `pin`
    Unpin { id: String },
    /// File a session away: out of `sessions list`, still in `sessions search`, and out of a
    /// prune's reach until `--archived` says otherwise
    Archive { id: String },
    /// Undo `archive`: back in the list, and a prune may take it again
    Unarchive { id: String },
    /// Put a tag on a session, or take one off with `--remove` (`#3016`)
    Tag {
        id: String,
        /// The tag: one word, no whitespace
        tag: String,
        /// Take the tag off instead of putting it on
        #[arg(long)]
        remove: bool,
    },
    /// Every tag any session carries, and how many sessions have it
    Tags,
    /// Delete old sessions (and their titles and memory) by age and/or count. Limits default to
    /// `sessions.retention_keep_days` / `retention_keep_count`; 0 disables a limit.
    Prune {
        /// Delete sessions whose last activity is older than N days
        #[arg(long)]
        keep_days: Option<u64>,
        /// Keep only the newest N sessions
        #[arg(long)]
        keep_count: Option<usize>,
        /// Let the policy take archived sessions too; without it they are counted and kept
        #[arg(long)]
        archived: bool,
        /// Required when more than 10 sessions would be deleted
        #[arg(long)]
        force: bool,
    },
    /// Write the full transcript (turns and tool calls) to a file
    Export {
        id: String,
        /// Output format
        #[arg(long, value_enum, default_value_t = ExportKind::Json)]
        format: ExportKind,
        /// Overwrite the file if it exists
        #[arg(long)]
        force: bool,
        /// Destination file
        path: PathBuf,
    },
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum ExportKind {
    Json,
    Markdown,
}

/// Write an export owner-only (it may contain tool output and file contents).
fn write_export(path: &std::path::Path, text: &str, force: bool) -> Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    if force {
        opts.write(true).create(true).truncate(true);
    } else {
        opts.write(true).create_new(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            anyhow::anyhow!(
                "{} already exists (use --force to overwrite)",
                path.display()
            )
        } else {
            anyhow::Error::new(e).context(format!("cannot write {}", path.display()))
        }
    })?;
    f.write_all(text.as_bytes())
        .with_context(|| format!("cannot write {}", path.display()))
}

/// The one-line report for an automatic prune, or `None` when there is nothing to say.
fn auto_prune_report(outcome: &AutoPrune, style: Style) -> Option<String> {
    match outcome {
        AutoPrune::Nothing => None,
        AutoPrune::NoLimits => Some(format!(
            "{} sessions.auto_prune is on but neither retention_keep_days nor \
             retention_keep_count is set; nothing was pruned",
            style.yellow("auto-prune:")
        )),
        AutoPrune::Pruned {
            removed,
            failed,
            pinned_kept,
        } => {
            let mut line = format!("{} removed {removed} old session(s)", style.dim("auto-prune:"));
            if *failed > 0 {
                line.push_str(&format!(" ({failed} could not be deleted)"));
            }
            if *pinned_kept > 0 {
                line.push_str(&format!("; {pinned_kept} pinned kept"));
            }
            Some(line)
        }
        AutoPrune::Skipped { would_remove } => Some(format!(
            "{} {would_remove} sessions match the retention policy, more than {PRUNE_CONFIRM_ABOVE}; \
             nothing was deleted (review with `sessions list`, then run `sessions prune --force`)",
            style.yellow("auto-prune skipped:")
        )),
    }
}

/// `#2408`: clear stale `<id>.lock` files once at a front's start, so a crashed run or a restart
/// does not leave a pile for `doctor --fix`. Best effort: a sweep failure never stops a run.
fn startup_sweep_locks(cfg: &Config) {
    if let Ok(dir) = cfg.sessions_dir(&process_env) {
        eclipse_core::session::sweep_stale_locks(&dir);
    }
}

/// Apply `[sessions] auto_prune` (off by default) before a prompt or the REPL. Reports on
/// stderr; a failure only warns, it never stops the run. `protect` is the session about to
/// be resumed, which is never deleted.
fn startup_auto_prune(cfg: &Config, protect: Option<&str>) {
    if !cfg.sessions.auto_prune {
        return;
    }
    let style = Style::for_stderr();
    let result = cfg
        .sessions_dir(&process_env)
        .map_err(anyhow::Error::from)
        .and_then(|dir| {
            SessionStore::new(dir)
                // `#1396`: a pruned session's pictures go with it, and they live under the
                // workspace — the store cannot find that root from the sessions directory.
                .with_attachments_root(cfg.attachments_dir(&process_env))
                .auto_prune(
                    cfg.sessions.retention_keep_days,
                    cfg.sessions.retention_keep_count,
                    now_ms(),
                    protect,
                )
                .map_err(anyhow::Error::from)
        });
    match result {
        Ok(outcome) => {
            if let Some(line) = auto_prune_report(&outcome, style) {
                eprintln!("{line}");
            }
        }
        Err(e) => eprintln!("{} {e:#}", style.yellow("auto-prune failed:")),
    }
}

/// `#1495`: `-s` names one session, so a store that does not hold it is an answer the CLI has
/// before it draws anything.
///
/// The blank screen this replaces was indistinguishable from an empty session: the header printed
/// the id that was typed, the transcript was empty, and nothing said the two were unrelated.
/// Worse, the first message in it minted a `native` row under that id (`append_seq`), so
/// everything said there was filed under a conversation it never belonged to. Refusing here —
/// before either front draws a frame — is what makes "opens or refuses, never creates" true on
/// both: the interactive front (TUI and REPL) and the resume path.
///
/// `#2648` (filed and wrong): this is **not** what `eclipse run -s <id>` does, on purpose. A run
/// takes an id and creates the session under it if it is new — that is how `run -s s2
/// --approvals-out` files a run the `eclipse approve <id>` command can then find, and six tests
/// (and any script that names a run up front) depend on it. Refusing there would be adding a wall
/// to the one command whose job is to start a conversation.
fn open_named_session(store: &SessionStore, cfg: &Config, session: &str) -> Result<()> {
    if store.exists(session) {
        return Ok(());
    }
    let dir = cfg
        .sessions_dir(&process_env)
        .map(|d| d.display().to_string())
        .unwrap_or_else(|_| "the sessions directory".to_string());
    // One lookup, because an id in hand is usually almost right: a tail copied off the header, a
    // remembered millisecond stamp, or the title of a conversation. Naming it is the whole fix
    // from the person's side, and it costs one query.
    let meant = match store.nearest(session) {
        Ok(Some(row)) => match row.title.filter(|t| !t.trim().is_empty()) {
            Some(title) => format!("; did you mean `{}` ({})?", row.id, sanitize(&title, false)),
            None => format!("; did you mean `{}`?", row.id),
        },
        _ => String::new(),
    };
    bail!(
        "no session `{session}` in {dir} — `eclipse sessions list` lists every one, and \
         `eclipse sessions search <a word you remember>` finds one by what was said in it{meant}"
    )
}

/// What one prompt produced.
/// One request's cost, as the runtime reported it.
struct TurnSample {
    usage: TurnUsage,
    context_tokens: usize,
    budget_tokens: usize,
}

enum PromptOutcome {
    Replied {
        session: String,
        samples: Vec<TurnSample>,
        /// Route hops made during the run; empty when the first route answered.
        hops: Vec<eclipse_core::router::Hop>,
        /// Subagents the run started, with what they cost, apart from the run's own usage.
        children: Vec<eclipse_core::tools_delegate::ChildRun>,
    },
    /// Ctrl-C stopped the run before it finished. The prompt stays in the session, so
    /// asking again (or a follow-up) continues the same conversation.
    Cancelled,
    /// The run stopped on a gate nobody answered. The calls are recorded in the session; a later
    /// process answers them with `approve` and the transcript continues from there.
    Waiting(eclipse_core::approvals::Waiting),
}

/// Whether this outcome owes the loop another look at a standing goal (#584).
///
/// Only a reply does. A cancelled turn, a deferred one and an error all belong back at the prompt,
/// where the person can type `/goal pause`; re-entering the loop re-asked `goal_continuation`
/// instead, so Ctrl-C re-fired the goal turn and a provider error spun a tight loop.
fn owes_another_go_turn(outcome: &Result<PromptOutcome>) -> bool {
    matches!(outcome, Ok(PromptOutcome::Replied { .. }))
}

/// Record what a loop tick's reply cost (`#3064`).
///
/// A tick is a turn like any other — the same samples, the same route hops, the same session — and
/// the tick arm used to discard all of it: the readout never saw a tick's tokens, and
/// `status.session` stayed on whatever the previous turn had left there. Extracted so the rule is
/// one thing a test can hold rather than a match arm it has to reach through a running REPL.
fn record_turn_stats(
    status: &mut status::Status,
    session: &str,
    samples: Vec<TurnSample>,
    hops: Vec<eclipse_core::router::Hop>,
    aux: eclipse_core::usage::UsageTotals,
) {
    status.record_hops(hops);
    for s in samples {
        status.record_with_context(s.usage, s.context_tokens, s.budget_tokens);
    }
    // `#3007`: the housekeeping spend this run has accumulated — the goal turn and the loop tick
    // go through this same helper, so all three surfaces report it the same way.
    status.adopt_aux(aux);
    status.session = Some(session.to_string());
}

/// Count a turn the reader gave up on (`#2932`, `#3064`).
///
/// The goal turn and the loop tick both cancel the same way the main turn does, and both are turns
/// the reader asked for: `totals.turns` stayed 0 without this, and the goodbye line said `no turns`
/// about a session somebody had typed in.
fn count_interrupted_turn(status: &mut status::Status) {
    status.interrupted = status.interrupted.saturating_add(1);
}

/// Whether a reply is painted as markdown.
///
/// `[cli] markdown` can turn rendering *off*; it cannot turn a terminal on, and it cannot turn
/// escape codes back on either. The renderer this gates emits ANSI SGR unconditionally
/// (`markdown::render`), so what decides whether escapes are wanted is exactly what decides
/// colour — a terminal, with `NO_COLOR` unset, or `[cli] color` saying otherwise, which is an
/// instruction. A pipe therefore gets the raw `**` and `#` however the config speaks (#1415), and
/// `NO_COLOR` keeps meaning no escapes, which is what the manual and `markdown`'s own module doc
/// both promise. Unset follows colour: the older rule, unchanged.
fn markdown_on(pref: Option<bool>, out: Style) -> bool {
    match pref {
        Some(on) => on && out.color,
        None => out.color,
    }
}

/// Cancel the current run on Ctrl-C — or on `SIGTERM` — and a second signal exits immediately
/// (a run whose tool ignores cancellation must never trap the terminal).
///
/// `#3048`: only `SIGINT` was listened for, so a `SIGTERM` killed the process outright with no
/// unwinding: `approve::Restore` never ran and the shell it returned to was left in raw mode with
/// the cursor hidden. The first `SIGTERM` now cancels the same flag `^C` does — which is what the
/// approval prompts poll — and the second leaves at once, putting the terminal back first.
fn watch_for_interrupt(cancel: Cancel) -> tokio::task::JoinHandle<()> {
    // `#432`, `#3181`: register the `SIGTERM` handler here, BEFORE `tokio::spawn`, so a `SIGTERM`
    // arriving in the gap before the spawned task is first polled is caught rather than taking the
    // default termination disposition.
    #[cfg(unix)]
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();

    tokio::spawn(async move {
        let fired = {
            let ctrl_c = tokio::signal::ctrl_c();
            tokio::pin!(ctrl_c);
            #[cfg(unix)]
            match term.as_mut() {
                Some(term) => tokio::select! {
                    r = &mut ctrl_c => r.is_ok(),
                    r = term.recv() => r.is_some(),
                },
                None => (&mut ctrl_c).await.is_ok(),
            }
            #[cfg(not(unix))]
            (&mut ctrl_c).await.is_ok()
        };
        if !fired {
            return;
        }
        cancel.cancel();

        let again = {
            let ctrl_c = tokio::signal::ctrl_c();
            tokio::pin!(ctrl_c);
            #[cfg(unix)]
            match term.as_mut() {
                Some(term) => tokio::select! {
                    r = &mut ctrl_c => r.is_ok(),
                    r = term.recv() => r.is_some(),
                },
                None => (&mut ctrl_c).await.is_ok(),
            }
            #[cfg(not(unix))]
            (&mut ctrl_c).await.is_ok()
        };
        if again {
            leave_now();
        }
    })
}

/// Leave at once, with the terminal as this process found it.
///
/// The second Ctrl-C exists because a tool can ignore cancellation, so it must not go looking for
/// a graceful path: `process::exit` is the point of it. What it may not skip is the terminal —
/// `approve`'s menu holds raw mode with the cursor hidden behind a `Drop` guard
/// (`approve::Restore`), and an exit that never unwinds leaves the shell it returns to in exactly
/// that state (#1417). These are the two writes that guard makes, made here because no guard runs
/// on this path.
fn leave_now() -> ! {
    leave_now_with(&mut std::io::stderr(), || std::process::exit(130))
}

/// `leave_now`, with the stream and the exit handed in: what a process puts back before it leaves
/// is testable this way, and no test can survive the `process::exit` itself.
fn leave_now_with<E: FnOnce() -> std::convert::Infallible>(err: &mut dyn Write, exit: E) -> ! {
    let _ = ratatui::crossterm::terminal::disable_raw_mode();
    let _ = write!(err, "{}", ratatui::crossterm::cursor::Show);
    let _ = err.flush();
    match exit() {}
}

fn moves_the_legacy_layout(command: &Option<Cmd>) -> bool {
    !matches!(
        command,
        Some(Cmd::Migrate { .. })
            | Some(Cmd::Upgrade { check: true, .. })
            | Some(Cmd::Upgrade { dry_run: true, .. })
    )
}

fn failed_task<T, E: Into<anyhow::Error>>(
    task_run: &Option<bg::TaskRun>,
    result: std::result::Result<T, E>,
) -> Result<T> {
    result.map_err(|e| {
        let e: anyhow::Error = e.into();
        if let Some(run) = task_run {
            run.tracker.finish(tasks::State::Failed, &format!("{e:#}"));
        }
        e
    })
}

fn answer_indexes(
    store: &SessionStore,
    session: &str,
    waiting: &[eclipse_core::approvals::PendingCall],
    index: &[usize],
    decision: &eclipse_core::approvals::Decision,
) -> Result<usize> {
    let mut rows = Vec::new();
    for n in index {
        if *n == 0 || *n > waiting.len() {
            bail!(
                "--index {n} does not exist: {} call(s) waiting",
                waiting.len()
            );
        }
        let row = &waiting[*n - 1];
        if !rows
            .iter()
            .any(|r: &&eclipse_core::approvals::PendingCall| (r.seq, r.ord) == (row.seq, row.ord))
        {
            rows.push(row);
        }
    }
    for row in &rows {
        store.decide_pending(
            session,
            row.seq,
            row.ord,
            decision,
            eclipse_core::approvals::DECIDED_BY_USER,
        )?;
    }
    Ok(rows.len())
}

/// Whether tools may run without asking. `--yes` is a flag you typed once; `[cli] approval =
/// "auto"` is the same decision written down, so both end up here and neither silently wins.
fn allow_all(cli_yes: bool, cfg: &Config) -> bool {
    cli_yes || cfg.cli.approval == eclipse_core::config::Approval::Auto
}

/// Who answers this run's approval gate. Three cases that were three arguments, and that share one
/// consequence: what `run_prompt` selects before it runs anything.
pub enum Gate {
    /// `--yes`, or `[cli] approval = "auto"`: the user answered in advance.
    Everything,
    /// Nobody can answer (a script, a cron job): record the calls and stop.
    Nobody,
    /// Somebody is at the terminal, and may have already allowed a tool for this session — or, for
    /// good (`#2996`), with an `Always` answer.
    Terminal(SessionAllows, AlwaysAllows),
}

/// What this run must reply with, when it must: the schema that shapes the request and the check
/// that judges the answer. They travel together because a schema nobody checks is a wish.
pub struct Shape {
    pub schema: serde_json::Value,
    pub check: Box<Validator>,
}

impl Shape {
    pub(crate) fn parse_json(schema: serde_json::Value) -> Self {
        Self {
            schema,
            // A shell caller wants a document it can hand to `jq`, not a Rust type.
            check: Box::new(|text: &str| {
                serde_json::from_str::<serde_json::Value>(text)
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            }),
        }
    }
}

/// The schema this run must satisfy: the flag wins, then `[agent] output_schema`. Either may be a
/// file path or the JSON itself, because a one-line schema in a shell command should not need a
/// file. Resolved here rather than inside the agent so a bad path fails before a request is sent.
pub(crate) fn resolve_schema(
    flag: Option<&str>,
    cfg: &Config,
) -> Result<Option<serde_json::Value>> {
    let Some(source) = flag
        .map(str::to_string)
        .or_else(|| cfg.agent.output_schema.clone())
    else {
        return Ok(None);
    };
    read_schema(&source).map(Some)
}

/// One schema from one source: the JSON itself when it starts with `{`, else a file to read. The
/// two are one function so `cron add --schema` can refuse a bad one at the moment it is typed,
/// with the same words a run would use at request time.
pub(crate) fn read_schema(source: &str) -> Result<serde_json::Value> {
    let text = if source.trim_start().starts_with('{') {
        source.to_string()
    } else {
        std::fs::read_to_string(source)
            .with_context(|| format!("could not read the schema at {source}"))?
    };
    let value: serde_json::Value = serde_json::from_str(&text)
        .with_context(|| format!("the schema is not valid JSON ({})", clip(&text, 80)))?;
    // A schema is an object; `true` is legal JSON Schema and useless as a contract, so say what
    // was probably meant instead of sending it.
    if !value.is_object() {
        bail!(
            "a JSON schema is an object, and that is a {}",
            json_kind(&value)
        );
    }
    Ok(value)
}

fn json_kind(v: &serde_json::Value) -> &'static str {
    match v {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "boolean",
        serde_json::Value::Number(_) => "number",
        serde_json::Value::String(_) => "string",
        serde_json::Value::Array(_) => "array",
        serde_json::Value::Object(_) => "object",
    }
}

/// Everything about a turn that is not the agent or the question.
///
/// Four arguments that only make sense together: who answers the gate, what shape the reply must
/// have, whether this is a new question or the last one again, and — for a background run — the
/// registry entry the turn keeps up to date.
pub struct TurnSpec<'a> {
    pub gate: Gate,
    pub shape: Option<Shape>,
    pub(crate) turn: Turn,
    pub task: Option<&'a bg::TaskRun>,
}

/// `schema` shapes the request (`response_format`) and `check` judges the reply; both come from
/// `--schema` or `[agent] output_schema`, and both are `None` for an ordinary run.
/// One prompt, printed as it arrives.
///
/// `title` says whether this process will still be here when the naming call could return. It is
/// on for the interactive loop, which is read by someone looking at a list afterwards, and off for
/// `eclipse run`, whose process usually exits before the call does: a request whose answer nobody
/// waits for is a request paid for nothing, and the session is named by its opening message either
/// way.
async fn run_prompt(
    agent: &Agent,
    cfg: &Config,
    session: Option<&str>,
    prompt: &str,
    spec: TurnSpec<'_>,
) -> Result<PromptOutcome> {
    let TurnSpec {
        gate,
        shape,
        turn,
        task,
    } = spec;
    let err_style = Style::for_stderr().with_color_pref(cfg.cli.color);
    let out_style = Style::for_stdout().with_color_pref(cfg.cli.color);
    // Markdown is on by default only where colour is: in a pipe, `#` and `*` are the
    // characters the reader wants, not italics that were silently dropped.
    let printer = EventPrinter::new(err_style)
        .with_markdown(markdown_on(cfg.cli.markdown, out_style))
        // `#1626`: `[cli] tool_display` — the REPL's own rows, on stderr.
        .with_tool_display(cfg.cli.tool_display);
    // Usage is data for the status line, not output: collect it, print nothing here.
    let samples = std::sync::Mutex::new(Vec::new());
    let sink = |e: AgentEvent| {
        // The registry row first: what the task last did is the one thing `/tasks` is read for,
        // and it should be on disk before the event reaches the screen of a process nobody has.
        if let Some(run) = task {
            run.tracker.event(&e);
        }
        match e {
            AgentEvent::TurnStats {
                usage,
                context_tokens,
                budget_tokens,
                ..
            } => {
                if let Ok(mut v) = samples.lock() {
                    v.push(TurnSample {
                        usage,
                        context_tokens,
                        budget_tokens,
                    });
                }
            }
            other => printer.handle(&other),
        }
    };
    // A background run was handed its cancel handle, so `kill` reaches the same flag `^C` does
    // in a foreground one; everything else makes its own.
    let cancel = match task {
        Some(run) => run.cancel.clone(),
        None => Cancel::new(),
    };
    let watcher = watch_for_interrupt(cancel.clone());
    // Who answers the gate is the only thing the three cases change, so it is chosen first and
    // the run is made once: otherwise every future run option would be written three times.
    let allow_everything = AllowAll;
    let defer_everything = DeferAll;
    let tty;
    let approver: &dyn Approver = match gate {
        Gate::Everything => &allow_everything,
        // Nobody is going to answer here, and denying would be a decision nobody made: record the
        // calls and stop. `--yes` still wins, because it is the user saying they answered already.
        Gate::Nobody => &defer_everything,
        Gate::Terminal(allows, always) => {
            // `#3048`: the prompt polls this flag, so a `^C` or a `SIGTERM` that reached it is
            // something the menu can see instead of a terminal held raw until a keypress.
            // `#2996`: and it carries the durable grants, so the fourth answer on the card has
            // somewhere to write.
            tty = TtyApprover::new(err_style, allows)
                .with_always(always)
                .with_cancel(cancel.clone());
            &tty
        }
    };
    let opts = RunOptions {
        output_schema: shape.as_ref().map(|s| s.schema.clone()),
        title: matches!(turn, Turn::Ask { title: true }),
        // A retry's question is already a row in the store: appending it again is the bug #224 is
        // about. `resume` builds the request from the history that holds it instead.
        resume: turn == Turn::Again,
        ..Default::default()
    };
    let check: Option<&Validator> = shape.as_ref().map(|s| &*s.check);
    let result = agent
        .run_checked(session, prompt, approver, &sink, &cancel, &opts, check)
        .await;
    watcher.abort();
    printer.finish();
    let samples = samples.into_inner().unwrap_or_default();
    match result {
        Ok(run) => Ok(PromptOutcome::Replied {
            session: run.session_id,
            samples,
            hops: run.hops,
            children: run.children,
        }),
        Err(Error::Cancelled) => Ok(PromptOutcome::Cancelled),
        Err(Error::AwaitingApproval(waiting)) => Ok(PromptOutcome::Waiting(waiting)),
        Err(e) => Err(e.into()),
    }
}

/// What this turn is: a question someone just typed, or the last one sent again (#224).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Turn {
    /// A new question: appended to the store, and the session may be named from it.
    Ask { title: bool },
    /// Already stored, from a turn that failed. `resume` keeps the store at one copy of it.
    Again,
}

/// What one line of the plain REPL asked for, when it was a slash command.
#[derive(Debug, PartialEq, Eq)]
enum ReplStep {
    Quit,
    /// Print this and prompt again.
    Say(String),
    /// `/compress`: compact from here on. The agent is the caller's, so the step is handed back
    /// rather than reached for — the same `match` stays pure and testable without a server.
    Compress,
    /// `/retry`: run the last question again. Resolved by the loop, which holds the store.
    Retry,
    /// `/loop …` (`#173`): the words, but the session id and the timer belong to the loop, and in
    /// this front the timer is a look between turns.
    Loop(String),
    /// `/goal …` (`#172`): the words, and the session whose row they change.
    Goal(String),
    /// `/resume …` (`#3009`): the words, and the store the loop already holds. The REPL's list is
    /// drawn by the loop, the same way the lane's is — `repl_command` reads no store.
    Resume(String),
    /// `/model …` (`#3009`): the words, and the agent the loop already holds — listing asks the
    /// endpoint, and a key handler must not.
    Model(String),
    /// Not run: no such command, or one that only the full-screen interface has.
    Refused(String),
}

/// `/archive list` — the sessions that are out of every listing, and where they went.
///
/// One renderer for both terminal fronts, because the sentence that says "still in `sessions
/// search`" is the whole of what archiving promises, and two copies of it would drift (`#240`).
fn archived_list(dir: &std::path::Path, style: &Style) -> Result<String, eclipse_core::Error> {
    let rows: Vec<_> = SessionStore::new(dir.to_path_buf())
        .list_with_archived()?
        .into_iter()
        .filter(|s| s.archived)
        .collect();
    if rows.is_empty() {
        return Ok("nothing is archived: every session is in the list".to_string());
    }
    let mut out = format!(
        "{} archived session(s) — out of `sessions list`, still in `sessions search`:",
        rows.len()
    );
    for s in rows {
        out.push_str(&format!(
            "\n  {}  {}  {:>3} msgs  {}",
            style.cyan(&s.id),
            style.dim(&format_utc(s.updated_ms)),
            s.messages,
            sanitize(s.label(), false)
        ));
    }
    out.push_str(
        "\n`sessions unarchive <id>` puts one back; `/archive off` puts this session back",
    );
    Ok(out)
}

/// `/restart` and `/upgrade` from a terminal front (`#1612`, `#1613`), in one place because the two
/// terminals must answer the same sentence.
///
/// Returns the answer and whether the unit was queued: a refusal still carries the cost line, so a
/// person who is told "no" also knows what the verb would have done. On *these* fronts the process
/// being replaced is not the one asking, so queueing before the answer cannot lose it — and the
/// sentence says so, because "this session is its own process" is the fact a terminal user needs.
pub(crate) fn maintenance_answer(
    place: Option<&eclipse_core::config::Where>,
    front: eclipse_core::commands::Front,
    verb: eclipse_core::maintenance::Verb,
) -> (String, bool) {
    use eclipse_core::maintenance as m;
    let home = place.and_then(|p| p.home.clone());
    let runs = match &home {
        Some(home) => m::live_runs(home, place.and_then(|p| p.sessions.clone())),
        None => Vec::new(),
    };
    let said = m::cost(verb, &runs);
    let Some(state) = home.map(|h| h.join("state")) else {
        return (
            format!(
                "{said}\nthis session has no state directory, so there is no gateway to ask from \
                 here"
            ),
            false,
        );
    };
    let bin = m::binary(&eclipse_core::config::process_env);
    let who = m::Who::new(front).facts(env!("CARGO_PKG_VERSION"), runs.len());
    match m::queue(&state, &bin, verb, &who) {
        Ok(unit) => (
            format!("{said}\nqueued as {unit}; {}", m::meaning(front, verb)),
            true,
        ),
        Err(why) => (format!("{said}\n{why}"), false),
    }
}

/// `/upgrade check`: the read half, asked of the binary that knows how.
pub(crate) fn maintenance_check() -> anyhow::Result<String> {
    let bin = eclipse_core::maintenance::binary(&eclipse_core::config::process_env);
    Ok(eclipse_core::maintenance::check(&bin)?)
}

/// `#3009`: `/resume` for the plain REPL — the lane's grammar on the store this process holds.
/// An empty argument lists the stored sessions (the ones with messages in them, newest first,
/// the same shape `sessions list` draws); `<n>` opens the row the last list printed at that
/// number; `<id>` opens the row by id. Opening un-archives it and points this session at it,
/// so the next question continues it. The answer is the whole print, and the refusal is the
/// store's own sentence, not a second copy of one.
fn resume_in_repl(
    store: &SessionStore,
    session: &mut Option<String>,
    last: &mut Vec<String>,
    arg: &str,
    out: &Style,
) -> Result<String, String> {
    let rows = store
        .list_all()
        .map_err(|e| format!("could not read the store: {e:#}"))?
        .into_iter()
        .filter(|r| r.messages > 0)
        .collect::<Vec<_>>();
    let arg = arg.trim();
    if arg.is_empty() {
        if rows.is_empty() {
            return Ok("nothing stored yet — the next message starts one".to_string());
        }
        *last = rows.iter().map(|r| r.id.clone()).collect();
        let mut text = format!("{} stored — `/resume <n>` opens one\n", rows.len());
        for (i, row) in rows.iter().enumerate() {
            let name = row
                .title
                .as_deref()
                .filter(|t| !t.trim().is_empty())
                .unwrap_or(&row.id);
            text.push_str(&format!(
                "{}. {} · {} messages · {}\n",
                i + 1,
                out.dim(name),
                row.messages,
                eclipse_core::session::ago_words(row.updated_ms)
            ));
        }
        return Ok(text.trim_end().to_string());
    }
    let id = match arg.parse::<usize>() {
        Ok(n) => match last.get(n.wrapping_sub(1)) {
            Some(id) => id.clone(),
            None => {
                return Err(format!(
                    "no session at `{n}` — `/resume` with no argument lists them"
                ))
            }
        },
        Err(_) => {
            if !store.exists(arg) {
                return Err(format!(
                    "no session `{arg}` — `/resume` with no argument lists them"
                ));
            }
            arg.to_string()
        }
    };
    store
        .set_archived(&id, false)
        .map_err(|e| format!("could not resume `{id}`: {e}"))?;
    *session = Some(id.clone());
    Ok(format!(
        "opened {id} — the next question continues it; `/new` starts another"
    ))
}

/// `#3009`: `/model` for the plain REPL — what the endpoint serves, then a pick by number or
/// name. An empty argument lists the models (keeping the list in `last` for Tab and for the
/// number that follows); `<n>` picks the row the last list printed; a name is proved by the
/// agent before it is taken, the way every other front proves it. A session already open gets
/// the pick as its pin (`#2426`); before the first turn the pick is the process default.
async fn model_in_repl(
    agent: &Agent,
    session: &Option<String>,
    last: &mut Vec<String>,
    arg: &str,
    status: &mut status::Status,
) -> Result<String, String> {
    let arg = arg.trim();
    if arg.is_empty() {
        let models = agent
            .list_models()
            .await
            .map_err(|e| format!("could not ask what the endpoint serves: {e:#}"))?;
        if models.is_empty() {
            return Ok("the endpoint lists no models".to_string());
        }
        *last = models.clone();
        let mut text = String::new();
        for (i, name) in models.iter().enumerate() {
            text.push_str(&format!("{}. {name}\n", i + 1));
        }
        text.push_str(&format!(
            "the current one is {} — `/model <n|name>` picks another",
            agent.model().unwrap_or_else(|| "(none)".to_string())
        ));
        return Ok(text.trim_end().to_string());
    }
    let name = match arg.parse::<usize>() {
        Ok(n) => match last.get(n.wrapping_sub(1)) {
            Some(name) => name.clone(),
            None => {
                return Err(format!(
                    "no model at `{n}` — `/model` with no argument lists them"
                ))
            }
        },
        Err(_) => arg.to_string(),
    };
    match session {
        Some(id) => {
            agent
                .pin_session_from("repl", id, None, Some(&name))
                .map_err(|e| format!("could not switch: {e}"))?;
        }
        None => {
            agent
                .set_model(Some(name.clone()))
                .map_err(|e| format!("could not switch: {e}"))?;
        }
    };
    // The read-out names the model the next turn will use, so it follows the pick.
    status.model = name.clone();
    Ok(match session {
        Some(_) => format!(
            "model: {name} — this session uses it from the next turn, and keeps it across a \
             restart; a new session starts on the configured default. config.toml is not touched"
        ),
        None => format!("model: {name} — the next turn uses it; config.toml is not touched"),
    })
}

/// Run `line` if it is a slash command; `None` means it is a prompt for the model.
///
/// The words come from `commands::COMMANDS`, so `/help` and Tab cannot name something this
/// does not do. The `match` stays a `match` (the handlers need the REPL's own state); the drift
/// test in this module is what holds it to the table.
/// Eight arguments, one per capability a verb might need: the session, the readout it reports
/// (`status`), how to style the answer (`out`), the switch `/yolo` flips, where this session's
/// profile is, the update badge and the spawner. A struct would be a second name for the REPL's
/// own state that each arm reaches through to touch one field.
#[allow(clippy::too_many_arguments)]
fn repl_command(
    line: &str,
    session: &mut Option<String>,
    status: &status::Status,
    out: &Style,
    yolo: &yolo::Yolo,
    place: Option<&eclipse_core::config::Where>,
    update: Option<&eclipse_core::update::Watch>,
    spawner: Option<&bg::Spawner>,
    reasoning: &mut reasoning_cli::Live,
    describe: &dyn Fn(Option<&str>) -> String,
    effort_now: &dyn Fn() -> eclipse_core::reasoning::InForce,
) -> Option<ReplStep> {
    use eclipse_core::commands::{Front, Parsed};
    use eclipse_core::maintenance::Verb as MaintenanceVerb;
    if !line.starts_with('/') {
        return None;
    }
    let (command, arg) = match eclipse_core::commands::parse(line, Front::Repl) {
        Parsed::Run(command, arg) => (command, arg),
        Parsed::Elsewhere(command) => {
            return Some(ReplStep::Refused(command.unavailable_in(Front::Repl)))
        }
        Parsed::Unknown(_) => return Some(ReplStep::Refused("unknown command; try /help".into())),
    };
    Some(match command.name {
        "/exit" => ReplStep::Quit,
        "/help" => ReplStep::Say(format!(
            "{}\ntab completes a command",
            eclipse_core::commands::help(Front::Repl)
        )),
        // `#226`: a process setting, not a file. `/yolo` toggles, `on`/`off` set, and nothing is
        // written — a mode you forgot about must not become what the next session starts with.
        "/yolo" => match yolo.apply(arg) {
            Ok(said) => ReplStep::Say(said),
            Err(why) => ReplStep::Refused(why),
        },
        "/status" => {
            // `#264`: the effort row is `Status`'s now, so `/status` and the full-screen
            // interface's own read-out cannot describe the dial differently.
            let mut detail = status.detail(out);
            // Asked again, not remembered: an `eclipse upgrade` in another terminal rewrites the
            // marker, and the next `/status` is where the badge goes away.
            if let Some(line) = update.and_then(|w| w.read()).map(|b| b.line()) {
                detail.push('\n');
                detail.push_str(&out.dim(&line));
            }
            ReplStep::Say(detail)
        }
        "/new" => {
            *session = None;
            ReplStep::Say(out.dim("new session"))
        }
        // `#3009`: the REPL has no screen to clear, and what `/clear` means here is what it
        // means for the session — the transcript the next question continues goes, exactly as
        // `/new` does. The TUI keeps its own meaning (the blocks on screen), unchanged.
        "/clear" => {
            *session = None;
            ReplStep::Say(out.dim("cleared — the next message starts a new session"))
        }
        "/resume" | "/sessions" => ReplStep::Resume(arg.to_string()),
        "/model" => ReplStep::Model(arg.to_string()),
        "/id" => ReplStep::Say(session.as_deref().unwrap_or("(none yet)").to_string()),
        "/settings" => ReplStep::Say(match place.map(|p| (p, p.config.as_deref())) {
            Some((at, Some(path))) => settings_cli::table(path, at.profile.as_deref()),
            _ => "this session was started without a config file: nothing to list".to_string(),
        }),
        // `#228`: which profile, from which file, under which home. The paths come from the one
        // struct the loader filled, not from a second derivation here.
        "/profile" => match (place, arg.trim()) {
            (None, _) => {
                ReplStep::Refused("this session was started without a config file".to_string())
            }
            (Some(place), "") => ReplStep::Say(profiles_cli::one(place)),
            (Some(place), "list") => ReplStep::Say(profiles_cli::list(place, &process_env)),
            (Some(_), name) => ReplStep::Refused(profiles_cli::refusal(name)),
        },
        // `#229`: what the long-lived process is doing. Read-only on purpose — the verbs that
        // change it would take the store this turn is writing to out from under it — and
        // `/platforms` is the same report with the platform table under it, which has no rows
        // yet. The alias cannot be told apart from the canonical name by `command.name`, and the
        // table is the only place either word is defined, so the word that was typed is read.
        "/gateway" | "/platforms" => {
            let snapshot = gateway_view::probe(&gateway_view::System, &process_env, place);
            let typed = line.split_whitespace().next().unwrap_or_default();
            let report = if typed == "/platforms" {
                gateway_view::platforms(&snapshot, place)
            } else {
                gateway_view::text(&snapshot, place)
            };
            ReplStep::Say(report.trim_end().to_string())
        }
        // `#1613`: restart the gateway this session talks to. Answered before anything moves, and
        // the sentence says what it means here — this prompt is its own process.
        "/restart" => {
            let (said, queued) = maintenance_answer(place, Front::Repl, MaintenanceVerb::Restart);
            if queued {
                ReplStep::Say(said)
            } else {
                ReplStep::Refused(said)
            }
        }
        // `#1612`: the read half takes no card and no detach — `upgrade --check` does not take the
        // session lock, so asking mid-turn is not a conflict. The apply half is queued like the
        // restart, with the one difference a person needs to hear: this interface keeps the binary
        // it was started with.
        "/upgrade" if arg.trim() == "check" => match maintenance_check() {
            Ok(said) => ReplStep::Say(said),
            Err(why) => ReplStep::Refused(format!("{why:#}")),
        },
        "/upgrade" if arg.trim().is_empty() => {
            let (said, queued) = maintenance_answer(place, Front::Repl, MaintenanceVerb::Upgrade);
            if queued {
                ReplStep::Say(said)
            } else {
                ReplStep::Refused(said)
            }
        }
        "/upgrade" => ReplStep::Refused("/upgrade takes `check`, or nothing".to_string()),
        // `#230`: the job table, and the two things you do to a job while working. Read verbs only
        // — `add` and `remove` refuse and name the CLI, because a job is a file with a schedule and a
        // tool policy, and validating that while it is typed is what `cron add` is for. The table is
        // the one `eclipse cron list` prints, from the same function.
        "/cron" => match place.and_then(|p| p.home.clone()) {
            None => ReplStep::Refused(
                "this session has no state directory, so there are no jobs to show".into(),
            ),
            Some(root) => match cron_cli::composer(place, &root, arg.trim(), out) {
                Ok(said) => ReplStep::Say(said),
                Err(why) => ReplStep::Refused(why.to_string()),
            },
        },
        // `#173`: the same parser and the same record as the interface; the difference is the
        // timer, and the line it answers with says so.
        "/loop" => ReplStep::Loop(arg.to_string()),
        "/goal" => ReplStep::Goal(arg.to_string()),
        // `#657`: the list the model keeps, read back. A read of one row in the store this process
        // already holds, so it needs no run and no model — and `--all` is the only argument, because
        // everything else about a plan is the model's to write.
        "/plan" => {
            let Some(dir) = place.and_then(|p| p.sessions.clone()) else {
                return Some(ReplStep::Refused(
                    "this session has no state directory, so there is no plan to read".into(),
                ));
            };
            let Some(id) = session.clone() else {
                return Some(ReplStep::Refused(
                    "no session is open yet: the next message opens one, and the model writes the plan"
                        .into(),
                ));
            };
            let all = match arg.trim() {
                "" => false,
                "--all" => true,
                other => {
                    return Some(ReplStep::Refused(format!(
                        "/plan takes `--all` or nothing, not `{other}`"
                    )))
                }
            };
            match SessionStore::new(dir).plan(&id) {
                Ok(Some(plan)) => ReplStep::Say(plan.render_text(all)),
                Ok(None) => ReplStep::Say(
                    "no plan in this session yet — the model writes one with the `plan` tool"
                        .into(),
                ),
                Err(why) => ReplStep::Refused(format!("{why:#}")),
            }
        }
        "/set" => {
            let Some(at) = place.filter(|p| p.config.is_some()) else {
                return Some(ReplStep::Refused(
                    "this session was started without a config file".into(),
                ));
            };
            let words: Vec<&str> = line.split_whitespace().skip(1).collect();
            match words.split_first() {
                Some((key, rest)) if !rest.is_empty() => {
                    // `#1063`: the write lands where `config set` puts it, which under a profile
                    // is the overlay that wins — not the base file every profile shares. The echo
                    // comes from the file that was written, not from the value it shadowed.
                    match settings_cli::set_one_in(at, key, &rest.join(" "), &process_env) {
                        Ok(said) => ReplStep::Say(out.dim(&said)),
                        Err(why) => ReplStep::Refused(why),
                    }
                }
                _ => ReplStep::Refused("usage: /set <key> <value>".into()),
            }
        }
        // `#227`: how much it thinks, and how much of it is drawn. The effort half reaches the
        // provider through the dial the agent holds; the display half is a screen, and this screen
        // has no block to fold — the plain REPL prints prose and nothing else.
        "/reasoning" => match reasoning.apply(arg, describe, effort_now) {
            Ok(said) => {
                let said = if reasoning_cli::is_display(arg) {
                    format!("{said}\nnote: the plain REPL draws no reasoning block; `eclipse` does")
                } else {
                    said
                };
                ReplStep::Say(said)
            }
            Err(why) => ReplStep::Refused(why),
        },
        "/compress" => ReplStep::Compress,
        // `#240`: filing the open session away. No argument archives it, `list` shows the filed
        // ones, `off` puts this one back. The store is opened for the one `UPDATE` and dropped:
        // the REPL holds no handle, and this is not a reader.
        "/archive" => {
            let Some(dir) = place.and_then(|p| p.sessions.clone()) else {
                return Some(ReplStep::Refused(
                    "this session has no state directory, so there is nothing to file".into(),
                ));
            };
            match arg.trim() {
                "list" => match archived_list(&dir, out) {
                    Ok(said) => ReplStep::Say(said),
                    Err(e) => ReplStep::Refused(e.to_string()),
                },
                "off" => match session.as_deref() {
                    None => ReplStep::Refused(
                        "no session is open yet: there is nothing to put back".into(),
                    ),
                    Some(id) => match SessionStore::new(dir).set_archived(id, false) {
                        Ok(()) => ReplStep::Say(format!(
                            "{} {id} — back in the list, and a prune may take it again",
                            out.green("unarchived")
                        )),
                        Err(e) => ReplStep::Refused(e.to_string()),
                    },
                },
                "" => match session.as_deref() {
                    None => ReplStep::Refused(
                        "no session is open yet: the next message opens one".into(),
                    ),
                    Some(id) => match SessionStore::new(dir).set_archived(id, true) {
                        Ok(()) => ReplStep::Say(format!(
                            "{} {id} — out of `sessions list`, still in `sessions search`; \
                             `/archive off` puts it back",
                            out.green("archived")
                        )),
                        Err(e) => ReplStep::Refused(e.to_string()),
                    },
                },
                other => {
                    ReplStep::Refused(format!("/archive takes `list` or `off`, not `{other}`"))
                }
            }
        }
        "/retry" => ReplStep::Retry,
        "/bg" => match spawner {
            None => ReplStep::Refused(
                "this session has no state directory, so `/bg` has nowhere to record a task".into(),
            ),
            Some(spawner) => match spawner.spawn(arg, None) {
                Ok(id) => ReplStep::Say(format!(
                    "{} {id} — `/tasks` lists it; it runs until it finishes, whatever this prompt \
                     does",
                    out.dim("background:")
                )),
                Err(why) => ReplStep::Refused(format!("{why:#}")),
            },
        },
        "/tasks" => match spawner {
            None => ReplStep::Refused(
                "this session has no state directory, so there are no tasks to list".into(),
            ),
            Some(spawner) => {
                if arg.is_empty() {
                    return Some(ReplStep::Say(spawner.registry.report()));
                }
                match bg::choose(&spawner.registry.list(), arg) {
                    None => {
                        ReplStep::Refused(format!("no task matches `{arg}`; `/tasks` lists them"))
                    }
                    // Still running: its transcript is being written and it holds the session,
                    // so adopting it here would wait on a lock for as long as the task takes.
                    Some(t) if !t.settled() => ReplStep::Refused(format!(
                        "task {} is still {} — open it when it finishes",
                        t.session,
                        t.state_now().word()
                    )),
                    Some(t) => {
                        *session = Some(t.session.clone());
                        ReplStep::Say(format!(
                            "opened {} · {} · {} — the next question continues it",
                            t.session,
                            t.state_now().word(),
                            t.prompt
                        ))
                    }
                }
            }
        },
        _ => ReplStep::Refused("unknown command; try /help".into()),
    })
}

async fn repl(
    agent: Agent,
    cfg: &Config,
    config_path: Option<std::path::PathBuf>,
    mut session: Option<String>,
    yolo: yolo::Yolo,
    history: Option<PathBuf>,
    spawner: Option<bg::Spawner>,
) -> Result<()> {
    let out = Style::for_stdout().with_color_pref(cfg.cli.color);
    // Four answers, worked out once: which profile, from which file, under which home, writing
    // sessions where. `/profile` and `/settings` read this rather than deriving a path each.
    let place = cfg.where_am_i(&process_env, config_path.as_deref());
    // One set for the whole session: "allow shell for this session" has to survive the turn
    // that answered it, or the menu is a longer way of typing `y`.
    let session_allows = SessionAllows::new();
    // `#2996`: the grants that outlive the process — "Allow always" on the card. ONE set for the
    // whole session, like the one above, so a grant answers the *next* call too and not only the
    // next run. `#2996`'s key `[tools] always_allow` landed in the 0.42.0 release commit, so the
    // set is now filled from the file: what a previous run's `Always` answer recorded is what this
    // run starts with.
    let already_allows = AlwaysAllows::from_entries(cfg.tools.always_allow.clone())
        .with_config_path_opt(place.write_target(&process_env));
    // `/reasoning show|hide|...` is a decision about this process's screen, so it has to outlive
    // the line that made it. The file's own default is what the process starts with: the key
    // outlives the process, a keypress does not.
    let mut reasoning = reasoning_cli::Live::new(
        agent.reasoning(),
        place.config.clone(),
        place.profile.clone(),
        reasoning_cli::mode_from_display(cfg.cli.reasoning_display),
    );
    let budget = resolved_budget_tokens(&agent, cfg).await;
    let mut status = build_status(&agent, cfg, budget);
    status.session = session.clone();
    // The panel and the readout are for a person at a terminal; a pipe gets only the reply.
    print!(
        "{}",
        if out.tty {
            build_panel(&agent, cfg, budget, yolo.on()).render(&out)
        } else {
            String::new()
        }
    );
    let _ = std::io::stdout().flush();
    let mut reader = repl::LineReader::detect(repl::history_path(history), cfg.cli.history_size);
    // `#3009`: the last `/resume` and `/model` listings. A number in the next argument means the
    // row it was when the list went out, and Tab completes from these, so a key handler never
    // calls the store or the endpoint.
    let mut last_resume: Vec<String> = Vec::new();
    let mut last_models: Vec<String> = Vec::new();
    // The badge, once at startup: the plain REPL has no fixed region to repaint, so a line above
    // the first prompt is the whole of the honest behaviour here. `/status` asks the same files
    // again, which is how it clears after an upgrade without restarting the session.
    let update = eclipse_core::update::Watch::for_env(&process_env, &cfg.update);
    if let Some(line) = update.as_ref().and_then(|w| w.read()).map(|b| b.line()) {
        eprintln!("{}", out.dim(&line));
    }
    let plain_prompt = format!("{} ", out.cyan("you>"));
    loop {
        // `#172`: a standing goal that owes a turn gets it here — before the next prompt, through
        // the same run entry a typed prompt takes. The judge has already run (inside the runtime),
        // so this only reads the row; a paused, cleared or finished goal reads as "nothing owed"
        // and the loop goes straight to the keyboard.
        if let Some(id) = session.clone() {
            let owed = match agent.goal_continuation(&id) {
                Ok(prompt) => prompt,
                Err(why) => {
                    eprintln!("{} could not read the goal: {why:#}", out.yellow("goal:"));
                    None
                }
            };
            if let Some(prompt) = owed {
                if let Some(goal) = agent.store().goal(&id).ok().flatten() {
                    println!("{}", out.dim(&format!("goal: {}", goal.readout())));
                }
                let gate = if yolo.on() {
                    Gate::Everything
                } else {
                    Gate::Terminal(session_allows.clone(), already_allows.clone())
                };
                let spec = TurnSpec {
                    gate,
                    shape: None,
                    turn: Turn::Ask { title: false },
                    task: None,
                };
                // Only a reply owes the loop another look at the goal. Every other outcome used to
                // `continue` too, which re-entered the loop and re-asked `goal_continuation`: a
                // cancelled goal turn re-fired the moment it was cancelled, a provider error spun a
                // tight error loop, and the keyboard was never reached — so `/goal pause` could not
                // be typed (#584).
                let outcome = run_prompt(&agent, cfg, Some(&id), &prompt, spec).await;
                // Read before the match moves it: only a reply owes the goal another turn.
                let replied = owes_another_go_turn(&outcome);
                match outcome {
                    Ok(PromptOutcome::Replied { samples, hops, .. }) => {
                        if let Some(line) = describe_hops(&hops) {
                            eprintln!("{}", out.dim(&line));
                        }
                        // `#3064`: through the same helper the loop tick uses, so the two cannot
                        // drift — this arm recorded the samples but not the hops.
                        record_turn_stats(&mut status, &id, samples, hops, agent.aux_totals());
                        true
                    }
                    Ok(PromptOutcome::Cancelled) => {
                        // `#3064`: a cancelled goal turn is still a turn the reader asked for and
                        // gave up on — the main and the loop turns count it the same way, and this
                        // one was the only arm that did not.
                        count_interrupted_turn(&mut status);
                        println!("{}", out.dim("[cancelled] — the goal keeps its turn count"));
                        false
                    }
                    Ok(PromptOutcome::Waiting(waiting)) => {
                        println!("{} {}", out.yellow("waiting:"), waiting.hint());
                        false
                    }
                    Err(e) => {
                        eprintln!("{} {e:#}", out.red("error:"));
                        false
                    }
                };
                if replied {
                    continue;
                }
            }
        }
        // `#173`: a due loop tick, taken here rather than on a timer.
        //
        // This front reads its keyboard with a blocking line editor, so nothing of this process's
        // can run *while* a person is typing — a tick that printed over a half-typed line would be
        // worse than one that waits. So the tick is taken between turns, and the line `/loop`
        // answers with says exactly that. The full-screen interface and the dashboard own an event
        // loop and tick while idle; `eclipse --plain` is the front that cannot.
        if let (Some(id), Some(root)) = (session.clone(), place.home.clone()) {
            let now = eclipse_core::session::now_ms() as i64;
            match loops_cli::due(&root, &id, now) {
                None => {}
                Some(mut state) => match agent.loop_tick_begin(&root, &mut state, now) {
                    Ok(false) => {
                        println!("{}", out.yellow("loop tick skipped: a run is in flight"));
                    }
                    Err(why) => println!("{}", out.yellow(&format!("{why:#}"))),
                    Ok(true) => {
                        println!(
                            "{}",
                            out.dim(&format!(
                                "loop tick {} · {}",
                                state.fired + 1,
                                state.interval
                            ))
                        );
                        let gate = if yolo.on() {
                            Gate::Everything
                        } else {
                            Gate::Terminal(session_allows.clone(), already_allows.clone())
                        };
                        // Not a titled turn: a tick is not the session's first message, and the
                        // name a session gets should come from the person who opened it.
                        let spec = TurnSpec {
                            gate,
                            shape: None,
                            turn: Turn::Ask { title: false },
                            task: None,
                        };
                        let prompt = state.prompt.clone();
                        let outcome = run_prompt(&agent, cfg, Some(&id), &prompt, spec).await;
                        // `#865`: what ended the turn decides how it is recorded. A cancel and a
                        // parked approval are not failures, so neither counts towards the three
                        // that end a loop.
                        //
                        // `#3064`: and it is a turn like any other, so it is counted like one —
                        // the samples and the hops went nowhere, a cancelled tick was not counted
                        // as interrupted, and the timestamp was the one read before the run
                        // instead of when it finished.
                        let tick = match outcome {
                            Ok(PromptOutcome::Replied { samples, hops, .. }) => {
                                if let Some(line) = describe_hops(&hops) {
                                    eprintln!("{}", out.dim(&line));
                                }
                                record_turn_stats(
                                    &mut status,
                                    &id,
                                    samples,
                                    hops,
                                    agent.aux_totals(),
                                );
                                loops::Tick::Ran(loops_cli::last_reply(&agent, &id))
                            }
                            Ok(PromptOutcome::Cancelled) => {
                                count_interrupted_turn(&mut status);
                                loops::Tick::Stopped("the tick was cancelled".into())
                            }
                            Ok(PromptOutcome::Waiting(_)) => loops::Tick::Stopped(
                                "the tick stopped on an unanswered approval".into(),
                            ),
                            Err(e) => loops::Tick::Failed(format!("{e:#}")),
                        };
                        let finished_at = eclipse_core::session::now_ms() as i64;
                        if let Err(why) = agent
                            .loop_tick_end(&root, &mut state, finished_at, tick)
                            .await
                        {
                            println!(
                                "{}",
                                out.yellow(&format!("could not record the loop tick: {why:#}"))
                            );
                        } else if let Some(said) = state.tick_note() {
                            println!("{}", out.dim(&said));
                        }
                    }
                },
            }
        }
        // Above the prompt, like a readout: rewritten each turn, never scrolled away mid-reply.
        // The readout is the honest place for it: `/yolo on` is a mode this session is in, and a
        // mode the next turn acts on has to be visible above the prompt that starts it.
        status.approvals = yolo.on();
        // `#657`: read once per turn, like `/yolo` and the effort — the model writes the plan
        // between two prompts, so a copy taken at startup would say "2/8" forever. A read failure
        // is not worth a line: the plan is a readout, and a missing one says nothing.
        status.plan = session
            .as_deref()
            .and_then(|id| agent.store().plan(id).ok().flatten());
        // Read once per turn, like `/yolo`: the dial is shared with the agent and `/reasoning`
        // changes it between two prompts, so a copy taken at startup would be a lie by the second
        // turn (#264).
        status.effort = Some(agent.reasoning_report());
        if out.tty {
            eprintln!("{}", status.line(&out));
        }
        let line = match reader.read("you> ", &plain_prompt)? {
            repl::Input::Line(line) => line,
            repl::Input::Interrupted => continue,
            repl::Input::Eof => {
                println!();
                break;
            }
        };
        let line = line.trim();
        if !line.is_empty() {
            reader.remember(line);
        }
        if line.is_empty() {
            continue;
        }
        // `!command` is for the person at this keyboard: it runs here, prints here, and never
        // reaches the model or the store — no user message, no tool result, no tokens.
        if let bang::Line::Bang(b) = bang::parse(line) {
            if let Some(why) = bang::refusal(bang::Surface::Repl) {
                println!("{}", out.yellow(why));
                continue;
            }
            let workspace = cfg.workspace_root(&process_env);
            let sandbox = eclipse_core::sandbox::Sandbox::new(
                &cfg.tools,
                &workspace,
                cfg.scripts_dir(&process_env).as_deref(),
            );
            let ran = {
                // `#3064`: with nothing racing it, a `Ctrl-C` at a running `!command` ended the
                // *process* — the session, its history and the turn in progress went with it. The
                // signal is turned into a flag and the flag stops the command, which is the only
                // thing the person asked to stop.
                let cancel = eclipse_core::cancel::Cancel::new();
                let stopper = {
                    let cancel = cancel.clone();
                    tokio::spawn(async move {
                        if tokio::signal::ctrl_c().await.is_ok() {
                            cancel.cancel();
                        }
                    })
                };
                let ran = bang::run_cancellable(&b.script, &workspace, &sandbox, &cancel).await;
                stopper.abort();
                ran
            };
            if !ran.output.is_empty() {
                println!("{}", ran.output);
            }
            println!("{}", out.dim(&ran.summary()));
            continue;
        }
        let place = Some(&place);
        // A slash command can replace the line with a different question: `/retry` sends the one
        // already stored. Both kinds reach the run through the call below, so how a result is
        // reported cannot drift between them.
        let mut again: Option<String> = None;
        let step = repl_command(
            line,
            &mut session,
            &status,
            &out,
            &yolo,
            place,
            update.as_ref(),
            spawner.as_ref(),
            &mut reasoning,
            &|level| agent.describe_effort(level),
            &|| agent.reasoning_report(),
        );
        // `/new` clears the session; `status` is otherwise only refreshed after a turn, so a
        // `/status` or the farewell line right after `/new` would name the session just left.
        clear_status_for_new(&mut status, &session);
        // `#3064`: and the other way round. `/tasks <id>` opens a different session, so a `/status`
        // or the farewell line right after it named the session just left — the readout saying one
        // thing while the next question went to another. Refreshed here, before the line is
        // answered.
        sync_status_session(&mut status, &session);
        match step {
            None => {}
            Some(ReplStep::Quit) => break,
            Some(ReplStep::Say(text)) => {
                println!("{text}");
                continue;
            }
            Some(ReplStep::Compress) => {
                // `#3067`: the session open in this REPL, so `/new` starts disarmed. A REPL with
                // no session yet has nothing to compact and says so.
                match session.as_deref() {
                    Some(id) => {
                        agent.compress_now(id);
                        println!(
                            "{}",
                            out.dim(&format!(
                                "compacted: from the next request on, the first turn and the \
                                 newest turns stay verbatim ({}), and everything between them is \
                                 the compiled handoff. The transcript on disk is unchanged",
                                match agent.tail_budget() {
                                    0 => "no token budget".to_string(),
                                    n => format!("at most {n} estimated tokens"),
                                }
                            ))
                        );
                    }
                    None => println!(
                        "{}",
                        out.yellow(
                            "nothing to compact yet: no session is open — send a message \
                                    first, then /compress compacts that one"
                        )
                    ),
                }
                continue;
            }
            Some(ReplStep::Retry) => match retry::target(agent.store(), session.as_deref()) {
                retry::Retry::Refused(why) => {
                    println!("{}", out.yellow(&why));
                    continue;
                }
                retry::Retry::Ask(text) => again = Some(text),
            },
            Some(ReplStep::Goal(arg)) => {
                let id = session.clone().unwrap_or_else(|| agent.store().new_id());
                let now = eclipse_core::session::now_ms() as i64;
                match eclipse_core::goals::manage(agent.store(), &id, &arg, now) {
                    Ok(said) => {
                        println!("{said}");
                        session = Some(id);
                        status.session = session.clone();
                    }
                    Err(why) => println!("{}", out.yellow(&format!("{why:#}"))),
                }
                continue;
            }
            Some(ReplStep::Loop(arg)) => {
                match place.and_then(|p| p.home.clone()) {
                    None => println!(
                        "{}",
                        out.yellow(
                            "this session has no state directory, so a loop has nowhere to record \
                             itself"
                        )
                    ),
                    Some(root) => {
                        // The session a loop sends its prompt back into. `/loop status` on a
                        // session that has none yet is not a reason to create one.
                        let id = match (session.clone(), loops_cli::starts(&arg)) {
                            (Some(id), _) => Some(id),
                            (None, true) => Some(agent.store().new_id()),
                            (None, false) => None,
                        };
                        match id {
                            None => println!(
                                "{}",
                                out.dim(
                                    "no loop in this session — start one with `/loop 2m <prompt>`"
                                )
                            ),
                            Some(id) => {
                                let now = eclipse_core::session::now_ms() as i64;
                                match loops_cli::manage(
                                    &root,
                                    &id,
                                    &arg,
                                    eclipse_core::loops::Owner::Cli,
                                    now,
                                ) {
                                    Ok(said) => {
                                        println!("{said}");
                                        // A loop started before the first turn owns the id from
                                        // now on, so that turn continues the session the loop
                                        // will tick into rather than creating a second one.
                                        session = Some(id);
                                        status.session = session.clone();
                                    }
                                    Err(why) => println!("{}", out.yellow(&format!("{why:#}"))),
                                }
                            }
                        }
                    }
                }
                continue;
            }
            Some(ReplStep::Resume(arg)) => {
                // `#3009`: the lane's grammar, on the store this process already holds —
                // `/resume` lists the stored sessions, `/resume <n|id>` opens one. A number
                // means the row it was when the list went out, so the list is kept beside the
                // prompt (in `last_resume`), not re-read when the number arrives.
                match resume_in_repl(agent.store(), &mut session, &mut last_resume, &arg, &out) {
                    Ok(said) => println!("{said}"),
                    Err(why) => println!("{}", out.yellow(&why)),
                }
                sync_status_session(&mut status, &session);
                // `#3009`: Tab now completes `/resume <prefix>` from the list just printed.
                reader.teach(&last_models, &last_resume);
                continue;
            }
            Some(ReplStep::Model(arg)) => {
                // `#3009`: `/model` lists what the endpoint serves, `/model <n|name>` picks one.
                // A number means the row it was when the list went out, so the list is kept in
                // `last_models` — Tab completes from it, and never calls the endpoint itself.
                match model_in_repl(&agent, &session, &mut last_models, &arg, &mut status).await {
                    Ok(said) => println!("{said}"),
                    Err(why) => println!("{}", out.yellow(&why)),
                }
                reader.teach(&last_models, &last_resume);
                continue;
            }
            Some(ReplStep::Refused(text)) => {
                println!("{}", out.yellow(&text));
                continue;
            }
        }
        let (prompt, turn) = match again {
            Some(text) => {
                println!("{}", out.dim("retrying the last question"));
                (text, Turn::Again)
            }
            None => (line.to_string(), Turn::Ask { title: true }),
        };
        // Fix the id up front so a failed first turn can be retried in the same session.
        let id = session
            .get_or_insert_with(|| agent.store().new_id())
            .clone();
        // The REPL has no schema: a conversation whose every answer must be JSON is not a
        // conversation. `eclipse run --schema` is the typed door.
        // Read here, not at startup: `/yolo` flips the flag between turns and the policy is
        // chosen per turn, which is the whole difference from `--yes`.
        let gate = if yolo.on() {
            Gate::Everything
        } else {
            Gate::Terminal(session_allows.clone(), already_allows.clone())
        };
        let spec = TurnSpec {
            gate,
            shape: None,
            turn,
            task: None,
        };
        match run_prompt(&agent, cfg, Some(&id), &prompt, spec).await {
            Ok(PromptOutcome::Replied {
                session: id,
                samples,
                hops,
                children,
            }) => {
                if let Some(line) = describe_hops(&hops) {
                    eprintln!("{}", out.dim(&line));
                }
                if let Some(line) = describe_children(&children) {
                    eprintln!("{}", out.dim(&line));
                }
                status.record_hops(hops);
                session = Some(id);
                for s in samples {
                    status.record_with_context(s.usage, s.context_tokens, s.budget_tokens);
                }
                // `#3007`: what this run's housekeeping spent, on the same readout the turn's own
                // numbers are drawn on.
                status.adopt_aux(agent.aux_totals());
                status.session = session.clone();
            }
            // Ctrl-C: the prompt stays in the session (it is not deleted), so the next
            // thing typed continues the same conversation.
            // `#2932`: and a cancelled turn is still a turn the reader asked for — without this
            // the goodbye line said `no turns` after a Ctrl+C mid-answer.
            Ok(PromptOutcome::Cancelled) => {
                status.interrupted = status.interrupted.saturating_add(1);
                println!("{}", out.dim("[cancelled]"));
            }
            // The REPL has a person at the terminal, so this means the interface went away
            // mid-question. Say what is on record rather than pretending the turn finished.
            Ok(PromptOutcome::Waiting(waiting)) => {
                println!("{} {}", out.yellow("waiting:"), waiting.hint());
            }
            Err(e) => eprintln!("{} {e:#}", out.red("error:")),
        }
    }
    // The REPL draws no screen of its own, so there is nothing to clear: the same one line, with
    // no escapes, so a session that ended cleanly says so instead of just going quiet.
    farewell::print(
        eclipse_core::config::ClearOnExit::Off,
        &farewell::line(&status),
    );
    Ok(())
}

/// `xdg-open` on Linux, `open` on macOS. A browser that cannot be started is reported, never
/// swallowed — `--open` is a promise that the page came up, and a silent no-op is not one.
fn open_page(path: &std::path::Path) {
    let program = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    if let Err(e) = std::process::Command::new(program).arg(path).spawn() {
        eprintln!(
            "{} could not open {} ({e})",
            Style::for_stderr().yellow("note:"),
            path.display()
        );
    }
}

/// `/new` clears the session; the status line must not outlive it.
fn clear_status_for_new(status: &mut status::Status, session: &Option<String>) {
    if session.is_none() {
        status.session = None;
    }
}

/// The readout's session is the REPL's session (`#3064`).
///
/// [`clear_status_for_new`] only ever cleared, so a slash command that *opened* a session —
/// `/tasks <id>` adopting a finished task's transcript — left `status.session` on the old id until
/// the next turn finished. `/status` and the farewell line then named a session the next question
/// would not go to.
fn sync_status_session(status: &mut status::Status, session: &Option<String>) {
    if status.session != *session {
        status.session = session.clone();
    }
}

/// Load the config for the profile this invocation selected.
fn load_config(cli: &Cli) -> Result<Config> {
    let mut cfg =
        Config::load_with_profile(cli.config.as_deref(), cli.profile.as_deref(), &process_env)?;
    // `--route`, else `ECLIPSE_ROUTE`: an unknown name stops here and lists the real ones.
    cfg.pin_route(cli.route.as_deref(), &process_env)?;
    // Set here rather than at each call site, so every command that builds a registry — `run`,
    // the interfaces, `tools list`, `context show`, `cron` — sees the same answer.
    cfg.no_mcp = cli.no_mcp;
    Ok(cfg)
}

/// Ask the endpoint what the model can hold, hand it to the agent, and return the budget that
/// follows from it.
///
/// Nothing is asked when the answer cannot change anything: an explicit
/// `provider.context_budget_tokens` or a `[context] window_tokens` already say what the rail is.
/// `compact_at = 0` does *not* skip the probe — the threshold being off does not make the window
/// unknown, and the readout draws its bar against the window, so asking is how it can show real
/// headroom instead of `no budget`. The probe is one best-effort request, capped at 2 s, and
/// never fails the startup. The dashboard calls the same method, so both front ends plan against
/// the same rail.
async fn resolved_budget_tokens(agent: &Agent, cfg: &Config) -> usize {
    agent
        .probe_advertised_window(cfg, std::time::Duration::from_secs(2))
        .await
}

/// What the banner and the status line need, read from the config this run loaded.
fn build_status(agent: &Agent, cfg: &Config, budget: usize) -> status::Status {
    let routes = agent.route_infos();
    // The selected route, which is `[provider]` unless `--route` or a fallback chain says
    // otherwise; `[provider]` itself may be empty.
    let (model, endpoint) = match routes.first() {
        Some(r) => (r.model.clone(), r.endpoint.clone()),
        None => (cfg.provider.model.clone(), cfg.provider.base_url.clone()),
    };
    let mut s = status::Status::new(
        &model,
        &endpoint_short(&endpoint),
        budget,
        cfg.workspace_root(&process_env).display().to_string(),
    );
    s.profile = cfg.profile.clone();
    s.window = agent.context_window();
    s.keep = cfg.context.protect_last_n.max(1);
    s.rail_pinned = agent.context_budget_is_configured();
    s.max_iterations = agent.max_iterations();
    s.concurrency = agent.tool_concurrency();
    s.pinned = agent.chain_source() == eclipse_core::config::ChainSource::Pinned;
    s.routes = routes;
    s.roles = agent.roles();
    // `#264`: the effort in force, read from the dial the agent holds — never from
    // `[provider] reasoning_effort`, which stops being the answer the moment `/reasoning` runs.
    s.effort = Some(agent.reasoning_report());
    // `#340`: the mode that decides instead of asking, on the same row as `/yolo`.
    s.judged = agent.approval_judge();
    s
}

/// What `context show -s` prints: the one-line summary, and the parts that make up its number.
///
/// `#2610`: the summary said *how full* the window is and nothing about *what fills it*, and the
/// three answers have completely different fixes — tool deferral for schemas, compaction for
/// history, context files for the prompt. The parts are the only place the total comes from, so
/// the breakdown cannot disagree with the summary.
struct SessionReadout {
    line: String,
    parts: Vec<WindowPart>,
}

/// One part of what a request puts in the window.
struct WindowPart {
    /// What the person would go and change.
    label: &'static str,
    tokens: usize,
    /// Where the tokens come from — "tool specs" alone is meaningless the first time.
    origin: &'static str,
}

impl SessionReadout {
    /// The total the rail is compared with, summed from the parts so a fourth part cannot be
    /// added to one side alone.
    fn estimate(&self) -> usize {
        self.parts.iter().map(|p| p.tokens).sum()
    }

    /// One line per part, with the share each holds of the total.
    fn breakdown(&self) -> Vec<String> {
        let total = self.estimate();
        self.parts
            .iter()
            .map(|p| {
                let share = if total == 0 {
                    0.0
                } else {
                    p.tokens as f64 * 100.0 / total as f64
                };
                format!(
                    "{:<13} {:>8}  ({:>5.1}%)  — {}",
                    p.label,
                    thousands(p.tokens),
                    share,
                    p.origin
                )
            })
            .collect()
    }
}

/// `41900` → `41,900`. The readout is read by a person judging a share, and a five-digit number
/// without separators is one they have to count digits on.
fn thousands(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// A session's readout from its four numbers (`#2610`): the three parts, and the summary line
/// taken from their sum.
#[allow(clippy::too_many_arguments)]
fn session_readout(
    messages: usize,
    history_tokens: usize,
    tool_spec_tokens: usize,
    system_tokens: usize,
    budget: usize,
    tail_budget: usize,
    w: &eclipse_core::context::Windows,
) -> SessionReadout {
    let parts = vec![
        WindowPart {
            label: "tool specs",
            tokens: tool_spec_tokens,
            origin: "the schemas the model is offered",
        },
        WindowPart {
            label: "history",
            tokens: history_tokens,
            origin: "the conversation so far",
        },
        WindowPart {
            label: "system prompt",
            tokens: system_tokens,
            origin: "context files, skills index, prompt blocks",
        },
    ];
    let estimate: usize = parts.iter().map(|p| p.tokens).sum();
    SessionReadout {
        line: describe_windows(messages, estimate, budget, tail_budget, w),
        parts,
    }
}

/// What the next request for `id` would keep, using the same planner the loop uses. The tool
/// definitions are charged to the budget exactly as the loop charges them, so the numbers here
/// match what the run does rather than approximating it.
fn windows_for(
    cfg: &Config,
    ctx: &context_files::Context,
    fragments: &[String],
    id: &str,
    budget: usize,
) -> Result<SessionReadout> {
    let store = eclipse_core::session::SessionStore::new(cfg.sessions_dir(&process_env)?);
    if !store.exists(id) {
        anyhow::bail!("no such session");
    }
    let history = store.load(id)?;
    let prompt = context_files::assemble(&cfg.agent.system_prompt, ctx, fragments);
    let system = eclipse_core::message::Message::system(&prompt);
    let fixed = Agent::from_config(cfg)
        .map(|a| a.tool_spec_tokens())
        .unwrap_or(0);
    // `#1315`: what the tail may spend, from the same config the request will be planned with.
    // `#2438`: the window the route in force states, which is what the agent plans against.
    let tail_budget = cfg
        .context
        .tail_budget_for(cfg.stated_window().unwrap_or(cfg.context.window_tokens));
    let w = eclipse_core::context::plan_windows(
        &system,
        &history,
        budget,
        fixed,
        cfg.context.protect_last_n.max(1),
        tail_budget,
    );
    let total: usize = history
        .iter()
        .map(eclipse_core::context::estimate_message_tokens)
        .sum();
    Ok(session_readout(
        history.len(),
        total,
        fixed,
        eclipse_core::context::estimate_message_tokens(&system),
        budget,
        tail_budget,
        &w,
    ))
}

/// The one line `context show -s` prints about a session: what the next request would keep.
///
/// `estimate` is the whole request's (history, system prompt and tool specs), the number the rail
/// is compared with. A plan that drops nothing is "everything fits" only when the estimate is under
/// the rail: over it, the planner had no boundary it could cut at, and saying so by name is the
/// point — the readout printed "everything fits" for a session 4,584 tokens past its rail
/// (`#2582`).
/// `#2686`: the one line `context show` prints about what a picture costs on this lane, and where
/// that number came from. The learned map is read off the state directory, the same file the
/// runtime writes, so the readout and the rail cannot disagree.
fn picture_price_line(
    cfg: &eclipse_core::config::Config,
    env: &dyn Fn(&str) -> Option<String>,
) -> String {
    use eclipse_core::context::{PicturePrices, PICTURE_TOKENS};
    if cfg.context.picture_tokens > 0 {
        return format!(
            "{} estimated tokens per picture, pinned by `[context] picture_tokens = {}`",
            cfg.context.picture_tokens, cfg.context.picture_tokens
        );
    }
    let key = format!(
        "{}|{}",
        cfg.provider.base_url.trim_end_matches('/'),
        cfg.provider.model
    );
    let learned = cfg
        .state_dir(env)
        .ok()
        .map(|dir| PicturePrices::load(&dir.join("picture-tokens.json")))
        .and_then(|prices| prices.learned(&key));
    match learned {
        Some(price) => format!(
            "{price} estimated tokens per picture, learned for `{key}` from this server's own \
             prompt counts (`[context] picture_tokens = 0` uses it)"
        ),
        None => format!(
            "{PICTURE_TOKENS} estimated tokens per picture — the flat cold start; nothing has \
             been learned for `{key}` yet"
        ),
    }
}

fn describe_windows(
    messages: usize,
    estimate: usize,
    budget: usize,
    tail_budget: usize,
    w: &eclipse_core::context::Windows,
) -> String {
    if !w.drops_anything() {
        if budget > 0 && estimate > budget {
            return format!(
                "{messages} message(s), ~{estimate} estimated tokens exceeds the {budget} rail, \
                 and there is no step boundary to cut"
            );
        }
        return format!(
            "{messages} message(s), ~{estimate} estimated tokens: everything fits (tail budget {})",
            match tail_budget {
                0 => "none: only the turn count bounds the tail".to_string(),
                n => format!("{n} estimated tokens"),
            }
        );
    }
    let rail = match w.rail {
        eclipse_core::context::Rail::Messages => " — planned down to `context.max_messages`",
        eclipse_core::context::Rail::Tokens | eclipse_core::context::Rail::None => "",
    };
    format!(
        "{messages} message(s){rail}; head {} verbatim, middle {} turn(s) / {} message(s) dropped, \
         tail {} verbatim ({})",
        w.head_end,
        w.dropped.turns,
        w.dropped.messages,
        messages - w.tail_start,
        // `#1315`: this is the read-out that answers "why did the tail stop" — a count of turns
        // alone cannot say, and the budget can be 0 (a stated window with the key at `0`).
        match w.tail_budget_tokens {
            0 => format!(
                "{} estimated tokens, no token budget: only the turn count bounds it",
                w.tail_tokens
            ),
            budget => format!("{} of {budget} estimated tokens", w.tail_tokens),
        }
    )
}

/// Which route the judgement pass goes to, named as the config spells it (`#2593`).
///
/// `Agent::judge_provider()` answers `[provider] judge`, else `aux`, else the provider the run
/// starts on. The readout printed `aux` alone, so `judge = "ovms"` with no `aux` was reported as
/// "the primary route" — a route the pass never uses. Naming the key as well as the route is what
/// lets a person find the line to change.
fn judge_route_label(judge: Option<&str>, aux: Option<&str>) -> String {
    match judge {
        Some(name) => format!("`[provider] judge` (`{name}`)"),
        None => match aux {
            Some(name) => format!("`[provider] aux` (`{name}`) — `judge` is unset"),
            None => "the primary route (`[provider] judge` and `aux` are unset)".to_string(),
        },
    }
}

/// `https://host:port/v1` → `host:port`: the scheme and path are noise in a one-line readout.
fn endpoint_short(url: &str) -> String {
    url.split("://")
        .last()
        .unwrap_or(url)
        .split('/')
        .next()
        .unwrap_or(url)
        .to_string()
}

fn build_panel(agent: &Agent, cfg: &Config, budget: usize, approvals: bool) -> status::Panel {
    let plugins = agent.plugins();
    let routes = agent.route_infos();
    let (model, endpoint) = match routes.first() {
        Some(r) => (r.model.clone(), r.endpoint.clone()),
        None => (cfg.provider.model.clone(), cfg.provider.base_url.clone()),
    };
    status::Panel {
        version: env!("CARGO_PKG_VERSION").to_string(),
        model,
        endpoint,
        pinned: agent.chain_source() == eclipse_core::config::ChainSource::Pinned,
        routes,
        roles: agent.roles(),
        profile: cfg.profile.clone(),
        workspace: cfg.workspace_root(&process_env).display().to_string(),
        session: None,
        budget,
        window: agent.context_window(),
        keep: cfg.context.protect_last_n.max(1),
        // `#2280`: the panel and `/status` describe one run the same way — a rail pinned in
        // `provider.context_budget_tokens` is not a compaction budget, and `compact_at` does not
        // govern it.
        rail_pinned: agent.context_budget_is_configured(),
        max_iterations: agent.max_iterations(),
        concurrency: agent.tool_concurrency(),
        stream: agent
            .selected_config()
            .map_or(cfg.provider.stream, |c| c.stream),
        approvals,
        judged: agent.approval_judge(),
        tools: agent.tool_names(),
        plugins: plugins
            .plugins
            .iter()
            .map(|p| {
                let mut parts = Vec::new();
                for (n, what) in [
                    (p.manifest.tools.len(), "tool"),
                    (p.manifest.hooks.len(), "hook"),
                    (p.manifest.prompts.len(), "prompt"),
                    (p.manifest.provider_profiles.len(), "profile"),
                ] {
                    if n > 0 {
                        parts.push(format!("{n} {what}{}", if n == 1 { "" } else { "s" }));
                    }
                }
                format!(
                    "{} {}{}",
                    p.name,
                    p.version,
                    if parts.is_empty() {
                        String::new()
                    } else {
                        format!(" ({})", parts.join(", "))
                    }
                )
            })
            .collect(),
        plugin_problems: plugins.problems.clone(),
    }
}

/// A plugin that failed to load is a warning on stderr, never a reason to stop: the agent
/// keeps working without it, and `eclipse plugins list` shows what happened.
fn warn_about_plugins(agent: &Agent) {
    let style = Style::for_stderr();
    for problem in &agent.plugins().problems {
        eprintln!("{} {problem}", style.yellow("plugin:"));
    }
}

/// What the plugins, the context and the skills had to say at startup, one line each.
///
/// `#1005`: the interface clears the screen *and the scrollback* on entry, so a warning printed to
/// stderr is a warning nobody sees — the whole `AGENT.md` layer could be missing from a run whose
/// only front end is the screen. These lines become notes instead.
fn startup_notes(agent: &Agent) -> Vec<String> {
    let mut lines: Vec<String> = agent
        .plugins()
        .problems
        .iter()
        .map(|problem| format!("plugin: {problem}"))
        .collect();
    let ctx = agent.context();
    lines.extend(ctx.notes.iter().map(|note| format!("context: {note}")));
    lines.extend(ctx.skill_notes.iter().map(|note| format!("skills: {note}")));
    lines
}

/// A skill that is broken, or an index that had to leave entries out, is a warning on stderr:
/// the agent carries on without them, and `eclipse skills list` shows the detail.
fn warn_about_skills(agent: &Agent) {
    let style = Style::for_stderr();
    let ctx = agent.context();
    // `#867`: a whole `AGENT.md`/`USER.md`/`MEMORY.md` layer dropped to fit the budget was only
    // ever reported by `context show` and the problems pane, so a run could go on with its
    // broadest instruction file silently missing.
    for note in &ctx.notes {
        eprintln!("{} {note}", style.yellow("context:"));
    }
    for note in &ctx.skill_notes {
        eprintln!("{} {note}", style.yellow("skills:"));
    }
}

/// The registry this configuration produces, plus anything that went wrong building it.
/// `eclipse tools list` and `eclipse tools schema` both print this one object, built by the
/// same function the agent uses, so neither can describe a registry that does not exist.
fn build_registry(cfg: &Config) -> (eclipse_core::tools::ToolRegistry, Vec<String>) {
    let loaded = plugins::load(&cfg.plugins_dirs(&process_env), &cfg.plugins.enabled)
        .with_scripts_dir(cfg.scripts_dir(&process_env))
        .with_mcp(plugins::McpSettings::from_config(cfg))
        .with_config_mcp(cfg);
    let workspace = cfg.workspace_root(&process_env);
    let mut problems = loaded.problems.clone();
    let registry =
        eclipse_core::runtime::registry_for(cfg, &loaded, &workspace, &process_env, &mut problems);
    (registry, problems)
}

/// `#2714`: what the whole advertised tool block costs on the wire, said for `context show`.
///
/// Built from the registry a run is built from, given the same environment, so the number is this
/// box's and not a stock install's: a plugin that adds nineteen tools moves it, and an operator
/// deciding what to defer needs their own figure.
fn tool_schemas_total(cfg: &Config) -> String {
    let (registry, _problems) = build_registry(cfg);
    let described = registry.descriptors();
    // `#2997`: the number comes from the one walk in core, so `context show` is the same figure
    // the pane's totals line and `tools list`'s BYTES column carry.
    let view = eclipse_core::tools_view::view(cfg, &described);
    let deferred = view.deferred;
    format!(
        "{} bytes across {} advertised tool(s){}",
        view.bytes,
        view.offered,
        if deferred > 0 {
            format!(", {deferred} deferred")
        } else {
            String::new()
        }
    )
}

fn print_tools(cfg: &Config, style: &Style, json: bool) {
    let (registry, problems) = build_registry(cfg);
    let described = registry.descriptors();
    for problem in &problems {
        eprintln!("{} {problem}", style.yellow("warning:"));
    }
    // `#2997`: the rows `GET /api/tools` answers with, from the one walk in
    // `eclipse_core::tools_view` — the descriptor, plus what it costs and why it is hidden. The
    // JSON is that array; every field the old descriptor carried is still here, so a reader that
    // only knows the descriptor keeps working.
    let view = eclipse_core::tools_view::view(cfg, &described);
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&view.rows).unwrap_or_else(|_| "[]".into())
        );
        return;
    }
    println!(
        "{} {}",
        style.dim("profile:"),
        style.cyan(cfg.profile_name())
    );
    // `#2714`: the advertised schemas are the largest thing in a fresh request — 7.7x the system
    // prompt on a stock install — so the listing says what each one costs. The number is the
    // schema as it goes on the wire: the name, the description and the parameters, `json!`-ed and
    // counted in bytes, so "defer this one" is a decision and not a guess.
    let costs: Vec<usize> = view.rows.iter().map(|r| r.bytes).collect();
    let advertised_bytes: usize = view.bytes;
    println!(
        "{} {} tools, {} offered to the model, {} bytes of schema advertised",
        style.dim("registry:"),
        described.len(),
        described.iter().filter(|d| d.advertised).count(),
        advertised_bytes
    );
    println!();
    // `#2277`: a name, a source label and a description are a plugin's words, so they are escaped
    // before they are measured — `cells` measures the raw bytes (an ESC counts as a column the
    // terminal never draws, a `\r` before a newline as none), and the row would then be padded
    // against something other than what the terminal shows.
    let width = described
        .iter()
        .map(|d| cells(&sanitize(&d.name, false)))
        .chain(std::iter::once(4))
        .max()
        .unwrap_or(4);
    let source_width = described
        .iter()
        .map(|d| cells(&sanitize(&d.source.label(), false)))
        .chain(std::iter::once(6))
        .max()
        .unwrap_or(6);
    // Widest cell wins, so a long source name or "no (disabled)" cannot bend the columns.
    let rows: Vec<(String, String, String, String, String, String)> = described
        .iter()
        .zip(&costs)
        .map(|(d, bytes)| {
            let offered = if d.advertised {
                "yes".to_string()
            } else if d.policy == Policy::Deny {
                "no (policy)".to_string()
            } else if d.disabled {
                "no (disabled)".to_string()
            } else {
                // Registered, callable and reachable through `tool_call`, just not described in
                // the request. Worth its own word: "no" alone reads like a mistake.
                "deferred".to_string()
            };
            (
                sanitize(&d.name, false),
                format!("{:?}", d.policy).to_lowercase(),
                sanitize(&d.source.label(), false),
                offered,
                bytes.to_string(),
                sanitize(&first_line(&d.description), false),
            )
        })
        .collect();
    let offered_width = rows
        .iter()
        .map(|r| cells(&r.3))
        .chain(std::iter::once("OFFERED".len()))
        .max()
        .unwrap_or(7);
    let bytes_width = rows
        .iter()
        .map(|r| cells(&r.4))
        .chain(std::iter::once("BYTES".len()))
        .max()
        .unwrap_or(5);
    // Padded in cells, not `char`s: a tool or source whose name is wide would otherwise shift the
    // columns after it (`#1557`).
    println!(
        "{}",
        style.dim(&format!(
            "{}  {}  {}  {}  {}  {}",
            pad("NAME", width),
            pad("POLICY", 6),
            pad("SOURCE", source_width),
            pad("OFFERED", offered_width),
            pad("BYTES", bytes_width),
            "DESCRIPTION"
        ))
    );
    for (name, policy, source, offered, bytes, description) in &rows {
        println!(
            "{}  {}  {}  {}  {}  {}",
            pad(name, width),
            pad(policy, 6),
            pad(source, source_width),
            pad(offered, offered_width),
            pad(bytes, bytes_width),
            description
        );
    }
    // The three reasons a tool is not offered are not the same fact, so the footnote names
    // whichever ones are actually present rather than averaging them into one sentence.
    let deferred = described.iter().any(|d| d.deferred);
    let withheld = described.iter().any(|d| !d.advertised && !d.deferred);
    if deferred || withheld {
        println!();
        if deferred {
            println!(
                "{}",
                style.dim(
                    "a deferred tool is not described in the request, to save its tokens: the \
                     model finds it with `tool_search`, reads it with `tool_describe` and runs \
                     it with `tool_call`, through the same policy and approval."
                )
            );
        }
        if withheld {
            println!(
                "{}",
                style.dim(
                    "a tool that is not offered is still listed: `eclipse tools schema` \
                     describes its arguments, and a call that names it is refused."
                )
            );
        }
    }
    println!();
    println!("{} {}", style.dim("shell isolation:"), {
        let sandbox = eclipse_core::sandbox::Sandbox::new(
            &cfg.tools,
            &cfg.workspace_root(&process_env),
            cfg.scripts_dir(&process_env).as_deref(),
        );
        let text = sandbox.status();
        // A mode that promised containment and cannot deliver it is the one line worth
        // colouring: it is the difference between "protected" and "believed protected".
        if sandbox.degraded() || sandbox.cgroup_degraded() || sandbox.refuses() {
            style.yellow(&text)
        } else {
            text
        }
    });
    println!();
    println!(
        "{} {}",
        style.dim("schema:"),
        style.dim("eclipse tools schema > tools.schema.json")
    );
}

/// The first line only: a description is prose, and a table wants one row.
/// One line on what a manifest carries. A plugin whose content is a server used to read
/// `0 tool(s), 0 prompt fragment(s), …` — indistinguishable from an empty one — so a part is
/// named only when it is there, and a manifest with nothing to say says `nothing` (`#352`).
fn manifest_summary(m: &plugins::Manifest) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !m.tools.is_empty() {
        parts.push(format!("{} tool(s)", m.tools.len()));
    }
    if !m.mcp.is_empty() {
        parts.push(format!("{} MCP server(s)", m.mcp.len()));
    }
    if !m.prompts.is_empty() {
        parts.push(format!("{} prompt fragment(s)", m.prompts.len()));
    }
    if !m.hooks.is_empty() {
        parts.push(format!("{} hook(s)", m.hooks.len()));
    }
    if !m.provider_profiles.is_empty() {
        parts.push(format!("{} provider profile(s)", m.provider_profiles.len()));
    }
    if parts.is_empty() {
        "nothing — a manifest with no tool, server, prompt, hook or profile".to_string()
    } else {
        parts.join(", ")
    }
}

/// `plugins list --json`: the same rows, for a script.
fn print_plugins_json(cfg: &Config, dirs: &[std::path::PathBuf], loaded: &plugins::Plugins) {
    let rows: Vec<serde_json::Value> = plugins::discover_all(dirs)
        .into_iter()
        .map(|(name, dir)| {
            let enabled = cfg.plugins.enabled.iter().any(|e| e == &name);
            match loaded.get(&name) {
                Some(p) => serde_json::json!({
                    "name": p.name,
                    "version": p.version,
                    "description": p.description,
                    "dir": p.dir,
                    "enabled": enabled,
                    "loaded": true,
                    "tools": p.manifest.tools.len(),
                    "mcp_servers": p.manifest.mcp.iter().map(|s| s.name.clone()).collect::<Vec<_>>(),
                    "prompts": p.manifest.prompts.len(),
                    "hooks": p.manifest.hooks.len(),
                    "provider_profiles": p.manifest.provider_profiles.len(),
                }),
                None => serde_json::json!({
                    "name": name,
                    "dir": dir,
                    "enabled": enabled,
                    "loaded": false,
                }),
            }
        })
        .collect();
    println!(
        "{}",
        serde_json::to_string_pretty(&rows).unwrap_or_else(|_| "[]".into())
    );
}

/// `mcp list` / `mcp test` (`#352`). One table, built from the same load the agent does, so what
/// it says a server contributes is what the registry got.
fn print_mcp(cfg: &Config, style: &Style, json: bool, only: Option<&str>) {
    let loaded = plugins::load(&cfg.plugins_dirs(&process_env), &cfg.plugins.enabled)
        .with_scripts_dir(cfg.scripts_dir(&process_env))
        .with_mcp(plugins::McpSettings::from_config(cfg))
        .with_config_mcp(cfg);
    let workspace = cfg.workspace_root(&process_env);
    let (servers, problems) = loaded.mcp_report(&workspace);
    if json {
        let rows: Vec<serde_json::Value> = servers
            .iter()
            .map(|s| {
                serde_json::json!({
                    "name": s.name,
                    "source": s.source.label(),
                    "owner": s.owner,
                    "command": s.command,
                    "policy": format!("{:?}", s.policy).to_lowercase(),
                    "prefix": s.prefix,
                    "timeout_secs": s.timeout_secs,
                    "disabled": s.disabled,
                    // `#517`: the entry as the file declares it, and the one-word answer to
                    // "does its token resolve" — the same fields the dashboard's row carries, so
                    // one row read on two surfaces is not two shapes.
                    "transport": s.transport.as_str(),
                    "program": s.program,
                    "args": s.args,
                    "url": s.url,
                    "token_env": s.token_env,
                    "token": s.token.as_str(),
                    "tools": s.tools,
                    "started": s.error.is_none() && !s.disabled,
                    "error": s.error,
                    "protocol": s.protocol,
                    "server_name": s.server_name,
                    "server_version": s.server_version,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&rows).unwrap_or_else(|_| "[]".into())
        );
        return;
    }
    for problem in &problems {
        eprintln!("{} {problem}", style.yellow("warning:"));
    }
    if let Some(name) = only {
        let Some(server) = servers.iter().find(|s| s.name == name) else {
            eprintln!(
                "{} no MCP server is called `{name}` — `eclipse mcp list` shows what is configured",
                style.red("error:")
            );
            std::process::exit(1);
        };
        print_mcp_test(server, style);
        return;
    }
    if servers.is_empty() {
        println!(
            "no MCP server is configured — add a `[[mcp]]` entry to {} or to a plugin manifest",
            style.dim("config.toml")
        );
        return;
    }
    println!(
        "{} {} server(s), {} declared in config.toml",
        style.dim("mcp:"),
        servers.len(),
        servers
            .iter()
            .filter(|s| s.source.label().starts_with("config:"))
            .count()
    );
    println!();
    // `#2277`: a server's name and command come from a plugin's manifest, and its error from the
    // server's own stderr. All three are escaped before the row is measured, so an escape sequence
    // cannot move the cursor and a `\r` cannot overwrite the columns beside it.
    let width = servers
        .iter()
        .map(|s| cells(&sanitize(&s.name, false)))
        .max()
        .unwrap_or(4)
        .max(4);
    // Padded in cells, not `char`s (`#1557`): the name is padded before it is coloured, because a
    // styled string measures its escape sequences instead of its columns.
    println!(
        "{}  {}  {}  {}",
        style.dim(&pad("NAME", width)),
        style.dim("SOURCE"),
        style.dim(&pad("TOOLS", 6)),
        style.dim("COMMAND"),
    );
    for s in &servers {
        let (tools, failed) = match (s.error.is_none(), s.disabled) {
            (true, true) => ("off".to_string(), false),
            (false, _) => ("failed".to_string(), true),
            (true, false) => (s.tools.to_string(), false),
        };
        let tools = pad(&tools, 6);
        let tools = if failed { style.red(&tools) } else { tools };
        println!(
            "{}  {}  {}  {}",
            style.cyan(&pad(&sanitize(&s.name, false), width)),
            sanitize(&s.source.label(), false),
            tools,
            sanitize(&s.command, false),
        );
        if let Some(why) = &s.error {
            println!("{} {}", style.dim("          "), sanitize(why, false));
        } else if let Some(note) = &s.token_note {
            // `#950`: an OAuth credential that is there and unusable says so in the row, with the
            // reason. `unset` alone would invite the one conclusion that is wrong — "no
            // credential" — when the file exists and is the problem.
            println!(
                "{} {note} — run `eclipse mcp auth {}` to write one this build can send",
                style.dim("          "),
                s.name
            );
        } else if s.token == eclipse_core::mcp::TokenSource::Unset {
            // `#517`: a token that does not resolve is said in the listing, not only when somebody
            // runs `test` — the row may read `off` for a disabled entry and never be tried at all.
            println!(
                "{} {} — this server cannot authenticate",
                style.dim("          "),
                token_env_text(s.token_env.as_deref())
            );
        }
    }
}

/// `mcp test <name>`: what the server answered, not what the file promised.
fn print_mcp_test(server: &plugins::McpServerState, style: &Style) {
    println!(
        "{} {} ({})",
        style.dim("server:"),
        style.cyan(&sanitize(&server.name, false)),
        sanitize(&server.source.label(), false)
    );
    println!(
        "{} {}",
        style.dim("command:"),
        sanitize(&server.command, false)
    );
    println!("{} {}", style.dim("declared by:"), server.owner);
    println!(
        "{} {:<6}",
        style.dim("policy:"),
        format!("{:?}", server.policy).to_lowercase()
    );
    // `#517`: whether a `token_env` variable resolves is a fact about this machine, so `test` says
    // it — the variable's name and where it resolves, never a value. `#950`: for an OAuth entry the
    // credential is a file, so the row says the file's word and where it is.
    if server.auth == eclipse_core::mcp::AuthMode::OAuth {
        println!(
            "{} {} at {}",
            style.dim("token:"),
            server.token.as_str(),
            server.token_path.as_deref().unwrap_or("(no path)")
        );
        if let Some(note) = &server.token_note {
            println!("{} {note}", style.dim("      "));
        }
    } else {
        match &server.token_env {
            Some(var) => println!("{} {var} → {}", style.dim("token:"), server.token.as_str()),
            None => println!("{} — the entry asks for no token", style.dim("token:")),
        }
    }
    if server.disabled {
        println!(
            "{} disabled in its entry — it contributes nothing until that is cleared",
            style.yellow("note:")
        );
    }
    match &server.error {
        Some(why) => {
            println!("{} {}", style.red("failed:"), sanitize(why, false));
            std::process::exit(1);
        }
        None => {
            println!(
                "{} protocol {}, {} tool(s)",
                style.green("ok:"),
                server.protocol.as_deref().unwrap_or("(not reported)"),
                server.tools
            );
            if let (Some(name), version) = (&server.server_name, &server.server_version) {
                // `#2277`: `server_name` and its version are what the server calls itself, so both
                // are escaped before they reach a terminal.
                println!(
                    "{} {}",
                    style.dim("identifies as:"),
                    sanitize(
                        &format!(
                            "{name}{}",
                            version
                                .as_ref()
                                .map(|v| format!(" v{v}"))
                                .unwrap_or_default()
                        ),
                        false
                    )
                );
            }
        }
    }
}

/// `mcp enable` / `mcp disable`: one line inside the entry's own block, then a read-back from disk.
fn set_mcp_disabled(cli: &Cli, style: &Style, name: &str, disable: bool) -> anyhow::Result<()> {
    let path = config_write_target(cli)?;
    let text = config_text_or_empty(&path)?;
    let edited = eclipse_core::config::mcp_set_disabled(&text, name, disable)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    config::save_config_text(&path, &edited)?;
    let after = load_config(cli)?;
    let Some(entry) = after.mcp.iter().find(|e| e.name == name) else {
        bail!("`{name}` did not read back from {}", path.display());
    };
    if entry.disabled != disable {
        bail!("`{name}` still reads `disabled = {}`", entry.disabled);
    }
    println!(
        "{} mcp:{} in {}",
        style.green(if disable { "disabled" } else { "enabled" }),
        name,
        path.display()
    );
    if disable {
        println!(
            "{} its entry is still in the file; `eclipse mcp remove {name}` would delete it",
            style.dim("note:")
        );
    }
    Ok(())
}

/// Turn `mcp add`'s flags into a `Spec`. The transport is inferred so the two common shapes are
/// one flag each — `--url` alone is an HTTP server, `--command` alone a stdio one — and anything
/// contradictory is left to `Spec::validate`, which already says which field belongs where.
#[allow(clippy::too_many_arguments)]
fn mcp_spec_from_flags(
    name: String,
    url: Option<String>,
    command: Option<String>,
    args: Vec<String>,
    transport: Option<String>,
    prefix: Option<String>,
    policy: Option<String>,
    token_env: Option<String>,
    timeout: Option<u64>,
    env: Vec<String>,
    disabled: bool,
    oauth: bool,
) -> anyhow::Result<eclipse_core::mcp::Spec> {
    let transport = match (transport.as_deref(), &url, &command) {
        (Some("http"), _, _) => eclipse_core::mcp::Transport::Http,
        (Some("stdio"), _, _) => eclipse_core::mcp::Transport::Stdio,
        (Some(other), _, _) => bail!("--transport takes `stdio` or `http`, not `{other}`"),
        (None, Some(_), None) => eclipse_core::mcp::Transport::Http,
        (None, _, _) => eclipse_core::mcp::Transport::Stdio,
    };
    let policy = match policy.as_deref() {
        None => config::Policy::Ask,
        Some("ask") => config::Policy::Ask,
        Some("allow") => config::Policy::Allow,
        Some("deny") => config::Policy::Deny,
        Some(other) => bail!("--policy takes `ask`, `allow` or `deny`, not `{other}`"),
    };
    Ok(eclipse_core::mcp::Spec {
        name,
        transport,
        command: command.unwrap_or_default(),
        args,
        env,
        cwd: eclipse_core::plugins::Cwd::default(),
        url,
        auth: if oauth {
            eclipse_core::mcp::AuthMode::OAuth
        } else {
            eclipse_core::mcp::AuthMode::Static
        },
        token_env,
        timeout_secs: timeout,
        policy,
        policies: Default::default(),
        prefix: prefix.unwrap_or_default(),
        override_builtin: false,
        disabled,
    })
}

/// `mcp auth <name>`: run the authorization-code + PKCE flow and write the credential file.
///
/// This is the verb every OAuth surface names — `start`, the refresh report, `doctor` and
/// `mcp add --oauth` — and until it existed they all pointed at a command that answered
/// "unrecognized subcommand" (`#935`). It is a verb and never a load-time step: an agent that can
/// silently obtain a grant for a mailbox is a permission nobody granted.
fn mcp_auth(cli: &Cli, style: &Style, name: &str, no_browser: bool, timeout: u64) -> Result<()> {
    let cfg = load_config(cli)?;
    let Some(entry) = cfg.mcp.iter().find(|e| e.name == name) else {
        bail!(
            "no `[[mcp]]` entry named `{name}` — `eclipse mcp list` names the ones this config has"
        );
    };
    if entry.auth != eclipse_core::mcp::AuthMode::OAuth {
        bail!(
            "`{name}` does not ask for OAuth: its credential comes from {}. Declare `auth = \"oauth\"` (or `mcp add --oauth`) first",
            token_env_text(entry.token_env.as_deref())
        );
    }
    if entry.transport != eclipse_core::mcp::Transport::Http {
        bail!("`{name}` is a stdio server, and there is no URL to mint a token for");
    }
    let Some(url) = entry
        .url
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
    else {
        bail!("`{name}` declares no `url`; an OAuth flow needs the resource it mints for");
    };
    let state = cfg.state_dir(&process_env)?;
    let path =
        eclipse_core::mcp_oauth::token_path(&state, name).map_err(|e| anyhow::anyhow!("{e}"))?;
    println!("{} {name}", style.dim("entry: "));
    println!("{} {url}", style.dim("server:"));
    println!("{} {}", style.dim("file:  "), path.display());
    let on_url = |url: &str| {
        println!("\n{}\n", style.cyan(url));
        if no_browser {
            println!(
                "{} open that URL in a browser on any machine that can reach this one",
                style.dim("note:")
            );
        } else {
            open_page(std::path::Path::new(url));
        }
    };
    let file = eclipse_core::mcp_oauth::authorize(eclipse_core::mcp_oauth::Authorize {
        url,
        name,
        token_path: &path,
        wait: std::time::Duration::from_secs(timeout.max(1)),
        on_url: &on_url,
    })
    .map_err(|e| anyhow::anyhow!("{e}"))?;
    println!(
        "{} {} (the token itself is never printed)",
        style.green("credential written to"),
        path.display()
    );
    match &file.scope {
        Some(scope) => println!("{} {scope}", style.dim("scope:  ")),
        None => println!(
            "{} the server granted no scope, which usually means everything the resource offers",
            style.dim("scope:  ")
        ),
    }
    if let Some(issuer) = &file.issuer {
        println!("{} {issuer}", style.dim("issuer: "));
    }
    println!("{} {url}", style.dim("for:    "));
    Ok(())
}

/// Remove the credential a retired `[[mcp]]` entry left behind, and the lock beside it.
///
/// `#936`: a token file keyed by a name nothing points at is a credential waiting for the next
/// entry to reuse that name.
fn delete_credential(cfg: &Config, name: &str, style: &Style) {
    let Ok(state) = cfg.state_dir(&process_env) else {
        return;
    };
    let Ok(path) = eclipse_core::mcp_oauth::token_path(&state, name) else {
        return;
    };
    match std::fs::remove_file(&path) {
        Ok(()) => println!("{} {}", style.dim("deleted"), path.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => eprintln!("could not delete {}: {e}", path.display()),
    }
    if let Some(dir) = path.parent() {
        let _ = std::fs::remove_file(dir.join(format!(".{name}.json.lock")));
    }
}

fn print_plugins(cfg: &Config, style: &Style, json: bool) {
    let dirs = cfg.plugins_dirs(&process_env);
    let loaded = plugins::load(&dirs, &cfg.plugins.enabled);
    if json {
        return print_plugins_json(cfg, &dirs, &loaded);
    }
    println!(
        "{} {}",
        style.dim("profile:"),
        style.cyan(cfg.profile_name())
    );
    for dir in &dirs {
        let mark = if dir.is_dir() { "" } else { " (missing)" };
        println!("{} {}{}", style.dim("search:"), dir.display(), mark);
    }
    let found = plugins::discover_all(&dirs);
    if found.is_empty() {
        println!("no plugins installed (a plugin is a directory with a plugin.toml)");
    }
    for (name, dir) in found {
        let on = cfg.plugins.enabled.iter().any(|e| e == &name);
        let state = if on {
            style.green("enabled")
        } else {
            style.dim("       off")
        };
        match loaded.get(&name) {
            Some(p) => {
                println!(
                    "{} {} v{} — {}",
                    state,
                    style.cyan(&p.name),
                    if p.version.is_empty() {
                        "?"
                    } else {
                        &p.version
                    },
                    sanitize(&p.description, false)
                );
                let m = &p.manifest;
                println!("          {}", manifest_summary(m));
                let tools: Vec<&str> = m.tools.iter().map(|t| t.name.as_str()).collect();
                if !tools.is_empty() {
                    println!("          tools: {}", tools.join(", "));
                }
            }
            None if on => println!("{} {} (failed to load)", style.red("broken "), name),
            None => println!(
                "{} {} {}",
                state,
                name,
                style.dim(&dir.display().to_string())
            ),
        }
    }
    // Rejections that only appear once the tools are built (collisions, bad schemas).
    for problem in &loaded.problems {
        println!("{} {problem}", style.yellow("problem:"));
    }
    // Built with the real built-in names, so a plugin that shadows `shell` without
    // `override = true` is reported here exactly as it would be at startup.
    let workspace = cfg.workspace_root(&process_env);
    let builtin = ToolRegistry::from_config_roots(
        &cfg.tools,
        eclipse_core::tools::ReadRoots::new(&workspace, cfg.read_roots(&process_env)),
        Vec::new(),
        cfg.scripts_dir(&process_env),
    )
    .names();
    let (_, problems) = loaded.tools(&workspace, cfg.tools.max_output_bytes, &builtin);
    for problem in &problems {
        println!("{} {problem}", style.yellow("problem:"));
    }
}

/// Where `setup` writes: the main config, or a named profile's overlay.
///
/// A profile's setup writes only its own file. The base config is what a person edits once
/// for the whole install; a profile is the exception, and an exception that rewrote the rule
/// would be the wrong way round.
fn setup_target(cli: &Cli) -> Result<setup::Target> {
    // The same order the loader uses: the flag, then ECLIPSE_PROFILE.
    let profile = cli
        .profile
        .clone()
        .or_else(|| process_env("ECLIPSE_PROFILE"));
    if let Some(name) = profile.filter(|p| !p.trim().is_empty()) {
        if name != "default" {
            // `#2400`: a profile name becomes a directory under `profiles/`, and `profile_dir`
            // joins it as given — so `--profile ../evil` used to create and write
            // `<home>/profiles/../evil/config.toml` before the loader refused the name. The name
            // is validated here, before anything is created, and the refusal is about the name.
            if config::validate_profile_name(&name).is_err() {
                bail!(
                    "invalid profile name `{name}`: a profile name is 1-64 characters of \
                     letters, digits, `-` and `_`"
                );
            }
            // The loader only reads a base file that exists; a missing one means defaults.
            let base = match &cli.config {
                Some(p) => Some(p.clone()),
                None => config::config_path(&process_env).filter(|p| p.exists()),
            };
            // `None` here is `HOME` unset (`profile_dir` has already been given a valid name);
            // `config_write_target` words the same failure the same way (`#2400`).
            let dir = config::profile_dir(&process_env, &name).ok_or_else(|| {
                anyhow::anyhow!("cannot find the directory for the profile `{name}`")
            })?;
            return Ok(setup::Target {
                path: dir.join("config.toml"),
                base,
                profile: Some(name),
            });
        }
    }
    Ok(setup::Target {
        path: config_target(cli)?,
        base: None,
        profile: None,
    })
}

/// `#3006`: the online probes, one function per area, so `doctor` and `doctor --repair <area>`
/// ask the same question of the same endpoint.
///
/// `doctor::check` opens no socket by design (`#2283`), so everything that reaches an endpoint is
/// built here and closes the pass. `--repair <area>` re-runs the very same probe rather than a
/// second copy of it — a repair that asked a different question could report a healthy install
/// while the run still fails.
fn probe_provider(cfg: &Config) -> eclipse_core::doctor::Finding {
    use eclipse_core::doctor::{Finding, Level};
    if let Ok(chain) = cfg.chain() {
        let route = &chain.routes[0];
        let key = route.config.api_key.clone();
        let asked = tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(eclipse_core::provider::list_models(
                &route.config.base_url,
                key.as_deref(),
                std::time::Duration::from_secs(3),
            ))
        });
        match asked {
            Ok(models) => Finding::ok(
                "provider",
                format!(
                    "{} answers: {} model(s) at {}",
                    route.config.model,
                    models.len(),
                    route.config.base_url
                ),
            ),
            Err(e) => Finding::new(
                Level::Problem,
                "provider",
                format!(
                    "{} cannot be reached: {}",
                    route.config.base_url,
                    first_line(&e.to_string())
                ),
            )
            .fix("start the server, or correct provider.base_url; `[route]` fallbacks are tried next"),
        }
    } else {
        Finding::new(
            Level::Problem,
            "provider",
            "no provider route is configured",
        )
        .fix("`eclipse setup` asks for the endpoint and the model")
    }
}

/// `#644`: an instance that moved or stopped answering is found here rather than mid-task, where
/// the model would have to explain a tool that failed. One query, the same one `setup` probes with.
fn probe_search(cfg: &Config) -> Option<eclipse_core::doctor::Finding> {
    use eclipse_core::doctor::{Finding, Level};
    if cfg.search.url.trim().is_empty() {
        return None;
    }
    let asked = tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current().block_on(eclipse_core::tools_web_search::probe(
            &cfg.search.url,
            std::time::Duration::from_secs(3),
        ))
    });
    Some(match asked {
        Ok(n) => Finding::ok(
            "search",
            format!(
                "{} answers: {} result(s) for a test query",
                cfg.search.url, n
            ),
        ),
        Err(why) => Finding::new(Level::Warn, "search", why)
            .fix("correct `[search] url`, or empty it to remove `web_search`"),
    })
}

/// `#648`: probe `[audio] transcribe` with a one-second silent clip so a down or mispointed
/// transcription endpoint is reported here rather than mid-turn.
fn probe_audio(cfg: &Config) -> Option<eclipse_core::doctor::Finding> {
    use eclipse_core::doctor::{Finding, Level};
    let route = eclipse_core::audio::AudioRoute::transcribe_from(cfg)?;
    let asked = tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current().block_on(eclipse_core::audio::probe_transcribe(
            &route.base_url,
            &route.model,
            route.api_key.as_deref(),
            std::time::Duration::from_secs(5),
        ))
    });
    Some(match asked {
        Ok(_) => Finding::ok(
            "audio",
            format!(
                "{} answers a 1s silent clip at /audio/transcriptions (route `{}`)",
                // `#1898`: the probe line is printed by `doctor`, and a base URL can carry a
                // userinfo.
                eclipse_core::config::redact_url(&route.base_url)
                    .unwrap_or_else(|| route.base_url.clone()),
                route.route_name
            ),
        ),
        Err(why) => Finding::new(Level::Warn, "audio", why).fix(
            "check `[audio] transcribe` and that the transcription server is up, or empty it to \
             disable audio input",
        ),
    })
}

/// Every row `doctor --repair <area>` reports: the local checks for that area, plus its online
/// probe when it has one (`#3006`).
///
/// The probe is what makes the repair real for a stopped endpoint: it writes nothing and says
/// whether the thing answers now. Picking a different endpoint is a person's decision, which is
/// why the finding carries a `fix` sentence and no `Repair` variant — `--fix` never touches
/// `base_url` either.
fn area_findings(cfg: &Config, area: &str) -> Vec<eclipse_core::doctor::Finding> {
    let mut rows: Vec<eclipse_core::doctor::Finding> =
        eclipse_core::doctor::check(cfg, &process_env)
            .into_iter()
            .filter(|f| f.area == area)
            .collect();
    match area {
        "provider" => rows.push(probe_provider(cfg)),
        "search" => rows.extend(probe_search(cfg)),
        "audio" => rows.extend(probe_audio(cfg)),
        // An area with no probe still gets re-checked; what it has to say is local by nature.
        _ => {}
    }
    rows
}

/// One row, in the columns the report prints: `ok`/`note`/`warn`/`problem`, the area, the detail,
/// and the fix sentence under a warning or a problem.
fn say_finding(style: &Style, f: &eclipse_core::doctor::Finding) {
    use eclipse_core::doctor::Level;
    let label = match f.level {
        Level::Ok => style.green("ok"),
        Level::Note => style.dim("note"),
        Level::Warn => style.yellow("warn"),
        Level::Problem => style.red("problem"),
    };
    println!("{label:<7} {:<11} {}", f.area, f.detail);
    if let Some(fix) = &f.fix {
        if f.level >= Level::Warn {
            println!("        {}{fix}", style.dim("fix: "));
        }
    }
}

/// The config file's text, for a command that edits one key in place.
///
/// A missing file is not created here: `config set` on an install with no config would write one
/// containing a single key, and the next run would find an empty provider. `config init` is the
/// door, and the refusal says so.
/// `eclipse doctor`: the probes in `eclipse_core::doctor`, the repairs that are safe to make, and
/// an exit code a script can use.
///
/// The config is loaded *tolerantly* here: a doctor that refuses to run on the broken config it
/// exists to diagnose is useless, so a load failure is the first finding rather than an early
/// return.
fn doctor_command(
    cli: &Cli,
    fix: bool,
    strict: bool,
    json: bool,
    offline: bool,
    enable: Option<&str>,
    repair: Option<&str>,
) -> Result<i32> {
    use eclipse_core::doctor::{Finding, Level, Repair, Tally};

    let style = Style::for_stdout();
    let path = config_target(cli)?;

    // `#3019`: the one explicit recovery for a malformed machine-written state file. It is a
    // separate arm on purpose: it never runs from `--fix`, because a guessed fix to somebody's
    // file is worse than a refusal, and it says what it moved.
    //
    // `#3006`: the same value may name a doctor *area* instead — `--repair provider` re-probes a
    // stopped endpoint rather than rewriting a file. The two sets cannot collide: a state file is
    // a dotted filename (`cron.json`), an area is a bare word (`provider`), so the state-file
    // reader is tried first and an area is what a `None` from it means. `--repair` still takes
    // one value and the output says which kind it read.
    if let Some(name) = repair {
        let cfg = load_config(cli)?;
        let dir = cfg.state_dir(&process_env)?;
        if let Some(moved) = eclipse_core::doctor::repair_state_file(&dir, name)? {
            println!(
                "{} {}",
                style.green("repaired:"),
                eclipse_core::doctor::repair_state_sentence(name, &moved)
            );
            return Ok(0);
        }
        // `--repair` is the online path by definition: `--offline` says what the *report* may
        // ask, and a repair that refused to look would be a repair that did nothing.
        if eclipse_core::doctor::is_area(name) {
            let rows = area_findings(&cfg, name);
            if rows.is_empty() {
                println!(
                    "{} nothing is wrong in `{name}` now — nothing was changed",
                    style.dim("note:")
                );
                return Ok(0);
            }
            println!(
                "{} re-checked `{name}` (a doctor area, not a state file) — nothing was written",
                style.dim("note:")
            );
            for f in &rows {
                say_finding(&style, f);
            }
            // The useful half of a repair for a stopped endpoint: the probe itself, asked again.
            // It writes nothing — picking an endpoint is a person's decision, the same line
            // `check_route_reach` holds — so a row that still refuses prints the sentence to act
            // on and the exit code stays 0: a repair that found nothing to do is not an error.
            if rows
                .iter()
                .any(|f| f.level >= eclipse_core::doctor::Level::Warn)
            {
                println!(
                    "{} the row above says what to do — `--repair` rewrites no file for it",
                    style.dim("note:")
                );
            }
            return Ok(0);
        }
        println!(
            "{} `{name}` is neither a malformed state file in {} nor one of doctor's areas \
             — nothing was changed (state files: {}; areas: {})",
            style.dim("note:"),
            dir.display(),
            eclipse_core::doctor::STATE_FILES
                .iter()
                .map(|(n, _)| *n)
                .collect::<Vec<_>>()
                .join(", "),
            eclipse_core::doctor::AREAS.join(", ")
        );
        return Ok(0);
    }

    if let Some(name) = enable {
        let text = read_config_text(&path)?;
        let cfg = eclipse_core::config::parse_text(&text)?;
        let mut enabled = cfg.plugins.enabled.clone();
        if enabled.iter().any(|p| p == name) {
            println!("{} `{name}` is already enabled", style.dim("note:"));
        } else {
            enabled.push(name.to_string());
            let edited = eclipse_core::config::set_list_in_text(&text, "plugins.enabled", &enabled)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            config::save_config_text(&path, &edited)?;
            println!("{} `{name}` in [plugins] enabled", style.green("enabled"));
        }
        return Ok(0);
    }

    let mut findings: Vec<Finding> = Vec::new();
    let loaded = load_config(cli);
    let cfg = match &loaded {
        Ok(cfg) => {
            findings.push(Finding::ok("config", format!("{} loads", path.display())));
            Some(cfg.clone())
        }
        Err(e) => {
            findings.push(
                Finding::new(
                    Level::Problem,
                    "config",
                    format!("{} does not load: {}", path.display(), first_line(&e.to_string())),
                )
                .fix("fix that line, or `eclipse config init` into a scratch directory and copy what you need"),
            );
            // `#2609`: an allowlist naming an interpreter is refused at load, so the row above is
            // "does not load" and stops there. This names the entry and what to do about it while
            // the file still refuses to open — the same verdict `config check` gives.
            let text = read_config_text(&path).unwrap_or_default();
            let bad = eclipse_core::tools_allowlist::check_config_text(&text);
            if !bad.is_empty() {
                findings.push(
                    Finding::new(
                        Level::Problem,
                        "shell",
                        format!(
                            "shell_allowlist names {}: an allow rule for a program whose flags \
                             are a command is not a restriction",
                            bad.iter()
                                .map(|b| format!("`{}` ({})", b.entry, b.refusal.why()))
                                .collect::<Vec<_>>()
                                .join(", ")
                        ),
                    )
                    .fix(
                        "remove it from [tools] shell_allowlist: until it is gone the config does \
                         not load",
                    ),
                );
            }
            None
        }
    };
    // `#1060`: the probes below are the only rows that come from the network, and they close
    // this pass. Where they begin is remembered so the re-check after a repair can keep them
    // instead of rebuilding the vector out of local state alone: that rebuild dropped them, and
    // with them the `Problem` that says the model endpoint cannot be reached, so `doctor --fix`
    // counted a healthy install and exited 0 on one that could not run a turn.
    let mut online_from = findings.len();
    if let Some(cfg) = &cfg {
        findings.extend(eclipse_core::doctor::check(cfg, &process_env));
        online_from = findings.len();
        if !offline {
            // `#2283`: the bank row is a network probe, so it lives here with the other probes —
            // `doctor::check` above promises to open no socket, and `--offline` must mean it.
            eclipse_core::doctor::check_memory_bank(cfg, &mut findings);
            findings.push(probe_provider(cfg));
            findings.extend(probe_search(cfg));
            findings.extend(probe_audio(cfg));
        }
    }

    // Apply the safe repairs, then say which ones were applied so the summary is honest about
    // what the run below was measured on.
    let mut done = 0;
    if fix {
        for finding in &findings {
            let Some(repair) = finding.repair.clone() else {
                continue;
            };
            let said_now = repair.describe();
            let applied = match repair {
                Repair::MakeDir(p) => std::fs::create_dir_all(&p)
                    .map(|()| said_now)
                    .map_err(|e| format!("{}: {e}", p.display())),
                Repair::Chmod(ref p, mode) => {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode))
                            .map(|()| said_now)
                            .map_err(|e| format!("{}: {e}", p.display()))
                    }
                    #[cfg(not(unix))]
                    {
                        Err("permissions are not a Unix concept here".to_string())
                    }
                }
                Repair::ForgetTask(ref p) => std::fs::remove_file(p)
                    .map(|()| said_now)
                    .map_err(|e| format!("{}: {e}", p.display())),
                Repair::ClearLocks(ref paths) => {
                    // The probe that found these stale was taken before the online checks
                    // (seconds ago), so a lock a run took since then is not stale any more.
                    // Removing one takes the lock itself and re-checks the inode while holding
                    // it (#1066), so a file that became live is skipped rather than unlinked
                    // beneath its holder; a failure to unlink one of many must not stop the rest.
                    let mut failure = None;
                    for p in paths {
                        if let Err(e) = eclipse_core::session::remove_stale_lock(p) {
                            failure.get_or_insert(format!("{}: {e}", p.display()));
                        }
                    }
                    match failure {
                        None => Ok(said_now),
                        Some(e) => Err(e),
                    }
                }
                Repair::ResetStateFile { ref path, .. } => {
                    // `#3019`: `--fix` must never rewrite a malformed state file — a guessed fix
                    // to somebody's file is worse than a refusal, and that is today's rule. The
                    // finding carries no `repair` for it, so this arm is unreachable; it exists
                    // so the match is exhaustive, and it refuses out loud rather than quietly.
                    Err(format!(
                        "{} is malformed and --fix will not rewrite it; run `eclipse doctor \
                         --repair {}` instead",
                        path.display(),
                        path.file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default()
                    ))
                }
                Repair::DisablePlugin(ref name) => {
                    // A broken config must not abort the rest of the repairs: the plugin it is
                    // meant to fix is one of several, and the others are still worth applying.
                    let result: Result<String, String> = (|| {
                        let text = read_config_text(&path)
                            .map_err(|e| format!("reading {}: {e}", path.display()))?;
                        let cfg =
                            eclipse_core::config::parse_text(&text).map_err(|e| e.to_string())?;
                        let remaining: Vec<String> = cfg
                            .plugins
                            .enabled
                            .iter()
                            .filter(|p| *p != name)
                            .cloned()
                            .collect();
                        let edited = eclipse_core::config::set_list_in_text(
                            &text,
                            "plugins.enabled",
                            &remaining,
                        )
                        .map_err(|e| e.to_string())?;
                        config::save_config_text(&path, &edited).map_err(|e| e.to_string())?;
                        Ok(said_now)
                    })();
                    result
                }
            };
            match applied {
                Ok(said) => {
                    done += 1;
                    if !json {
                        println!("{} {said}", style.green("fixed:"));
                    }
                }
                Err(why) => eprintln!("{} {why}", style.yellow("could not fix:")),
            }
        }
        // `#589`: this is a re-read of the state, not a decision about printing. Gating it on
        // `!json` left a machine consumer reporting the findings that had just been repaired (and
        // exiting 1), and the re-check is the pass that loads the config the online probe needs, so
        // a human lost a provider warning by having it.
        if done > 0 {
            if !json {
                println!();
            }
            if let Ok(cfg) = load_config(cli) {
                // The config and the state directory are read again; the network is not asked
                // twice, so the probe rows from the first pass are kept (`#1060`). A repaired
                // lock must not erase a dead endpoint from the sum printed below.
                let online: Vec<Finding> = findings.split_off(online_from);
                findings = vec![Finding::ok("config", format!("{} loads", path.display()))];
                findings.extend(eclipse_core::doctor::check(&cfg, &process_env));
                findings.extend(online);
            }
        }
    }

    let tally = Tally::of(&findings);
    if json {
        let rows: Vec<serde_json::Value> = findings
            .iter()
            .map(|f| {
                serde_json::json!({
                    "level": f.level.label(),
                    "area": f.area,
                    "detail": f.detail,
                    "fix": f.fix,
                    "repairable": f.repair.is_some(),
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "profile": cfg.as_ref().map(eclipse_core::config::Config::profile_name),
                "config": path.display().to_string(),
                "findings": rows,
                "problems": tally.problems,
                "warnings": tally.warnings,
            }))?
        );
    } else {
        if let Some(cfg) = &cfg {
            println!(
                "{} — profile {}, config {}",
                style.cyan("eclipse doctor"),
                cfg.profile_name(),
                path.display()
            );
        } else {
            println!("{}", style.cyan("eclipse doctor"));
        }
        for f in &findings {
            say_finding(&style, f);
        }
        println!();
        if tally.repairable > 0 && !fix {
            println!(
                "{} {} (run `eclipse doctor --fix`)",
                tally.summary(),
                style.dim(&format!("· {} repairable", tally.repairable))
            );
        } else {
            println!("{}", tally.summary());
        }
    }

    Ok(if tally.problems > 0 || (strict && tally.warnings > 0) {
        1
    } else {
        0
    })
}

fn first_line(text: &str) -> String {
    text.lines().next().unwrap_or(text).trim().to_string()
}

fn read_config_text(path: &std::path::Path) -> Result<String> {
    std::fs::read_to_string(path).with_context(|| {
        format!(
            "{} does not exist yet — run `eclipse config init` first",
            path.display()
        )
    })
}

fn config_target(cli: &Cli) -> Result<PathBuf> {
    match &cli.config {
        Some(p) => Ok(p.clone()),
        None => config::config_path(&process_env)
            .context("cannot determine config path: HOME is not set"),
    }
}

/// The file `config set` and `config unset` write.
///
/// An explicit `--config` is that file and nothing else. `--profile` writes the profile's own overlay,
/// because that is the file whose keys win for that profile: writing the shared base config while an
/// overlay pinned the same key left the effective value untouched, so `config set provider.model …`
/// printed the overlay's old value and the profile kept serving it. Which is also why the loader's
/// answer is not what gets echoed — the value read back has to come from the file that was written.
fn config_write_target(cli: &Cli) -> Result<PathBuf> {
    let base = config_target(cli)?;
    let root = config::home_root(&process_env);
    let Some(path) = config::write_target(
        root.as_deref(),
        cli.config.as_deref(),
        Some(&base),
        cli.profile.as_deref(),
    ) else {
        match cli.profile.as_deref() {
            Some(name) => bail!("cannot find the directory for the profile `{name}`"),
            None => bail!("cannot determine config path: HOME is not set"),
        }
    };
    // The first `config set` under a new profile creates the overlay, and the writer opens the
    // file rather than building the directory for it.
    if let Some(dir) = path.parent() {
        if matches!(cli.profile.as_deref(), Some(name) if name != "default") {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
    }
    Ok(path)
}

/// A settings write is proved before it is saved, and the refusal is the sentence a person reads
/// (`#1008`). The loader is the only judge that cannot go stale, so it is the one asked.
fn prove_or_refuse(load: impl FnOnce() -> Result<Config>) -> Result<Config, String> {
    load().map_err(|e| format!("that would not load, so nothing was saved: {e:#}"))
}

fn save_read_back(
    path: &Path,
    previous: &str,
    edited: &str,
    proved: Option<Config>,
    read_back: impl FnOnce() -> Result<Config>,
) -> Result<Config> {
    let existed = path.exists();
    config::save_config_text(path, edited)?;
    if let Some(cfg) = proved {
        return Ok(cfg);
    }
    read_back().inspect_err(|_| {
        if existed {
            let _ = config::save_config_text(path, previous);
        } else {
            let _ = std::fs::remove_file(path);
        }
    })
}

/// The text of `path`, or empty for a file that is not there yet — an overlay is written into
/// existence by the first `config set` that uses it.
fn config_text_or_empty(path: &std::path::Path) -> Result<String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// `eclipse config check`: the keys in the files a load reads that nothing reads.
///
/// Warning-first on purpose. A profile overlay may legitimately carry a key a given build does not
/// know yet, and refusing to start over one would be worse than the silence this replaces — but
/// silence is how a typo lives for a year, so it gets said, once, on request. `--strict` is for a
/// script that wants the exit code. Nothing here is a parse error: a config that does not load is
/// already reported by the load itself, with the file and the key.
async fn check_config(
    cfg: &Config,
    cli: &Cli,
    style: &Style,
    strict: bool,
    json: bool,
) -> Result<i32> {
    // Which profile is in force, first: the key walk below says whether the file is read, and this
    // says what it will do.
    let report = provider_report::report(cfg);
    // A route whose key is not anywhere is a warning here and in `doctor` (#642): the same
    // sentence, said before the first turn rather than as a 401 that reads as a wrong model.
    let key_warnings = eclipse_core::doctor::key_warnings(cfg, &process_env);
    if !json {
        for line in report.lines(style) {
            println!("{line}");
        }
        for warning in &key_warnings {
            println!("{} {}", style.yellow("warn:"), warning.detail);
            if let Some(fix) = &warning.fix {
                println!("  {} {fix}", style.dim("fix:"));
            }
        }
        // `#641`: `llamacpp` is the old spelling of `custom`. Both load, so this is a note about
        // the word — never a failure, because a rename that breaks every existing config is a
        // rename nobody installs twice.
        for (who, profile) in std::iter::once(("`[provider]`", cfg.provider.profile.clone())).chain(
            cfg.provider
                .route
                .iter()
                .map(|r| ("a route", r.config.profile.clone())),
        ) {
            if profile.as_deref() == Some("llamacpp") {
                println!(
                    "{} {who} names `llamacpp`, the pre-0.19.0 spelling of `custom`; both load the \
                     same wire",
                    style.dim("note:")
                );
            }
        }
        // `#244`: which standing blocks this model is actually sent, by name. A block that is not
        // in force is the one thing a reader cannot see anywhere else — the file says `auto`.
        println!(
            "{} {}",
            style.dim("prompt blocks:"),
            cfg.agent.prompt_blocks.summary(&cfg.provider.model)
        );
        // `#1322`: the file says `lines` by omission, so a person wondering why the block is loud
        // needs this line to find the key that quiets it.
        println!(
            "{} {}",
            style.dim("mcp startup:"),
            match cfg.cli.mcp_startup {
                eclipse_core::config::McpStartup::Lines =>
                    "lines (one per server as it starts, one as it settles)",
                eclipse_core::config::McpStartup::Summary =>
                    "summary (one line when the registry settles)",
                eclipse_core::config::McpStartup::Off => "off (failures only)",
            }
        );
        if !cfg.audio.transcribe.trim().is_empty() || !cfg.audio.speak.trim().is_empty() {
            let t = if cfg.audio.transcribe.trim().is_empty() {
                "(off)"
            } else {
                cfg.audio.transcribe.trim()
            };
            let s = if cfg.audio.speak.trim().is_empty() {
                "(off)"
            } else {
                cfg.audio.speak.trim()
            };
            println!(
                "{} transcribe={t}, speak={s}, max_seconds={}, allow_cloud={}",
                style.dim("audio:"),
                cfg.audio.max_seconds,
                cfg.audio.allow_cloud
            );
        }
        // `#242`: report the shell isolation mode, bubblewrap and cgroups v2 probe results out
        // loud alongside the rest of the config summary.
        let sandbox = eclipse_core::sandbox::Sandbox::new(
            &cfg.tools,
            &cfg.workspace_root(&process_env),
            cfg.scripts_dir(&process_env).as_deref(),
        );
        let iso = sandbox.status();
        println!(
            "{} {}",
            style.dim("shell isolation:"),
            if sandbox.degraded() || sandbox.cgroup_degraded() || sandbox.refuses() {
                style.yellow(&iso)
            } else {
                iso
            }
        );
        println!();
    }
    let audio_warnings = eclipse_core::audio::check_routes(cfg);
    if !json {
        for w in &audio_warnings {
            println!("{} {}", style.yellow("warning:"), w.detail);
            println!("  {} {}", style.dim("fix:"), w.fix);
        }
    }
    let base = config_target(cli)?;
    // The default profile may have an overlay too: it is a name like any other for this.
    let overlay =
        config::profile_dir(&process_env, cfg.profile_name()).map(|d| d.join("config.toml"));
    let mut files: Vec<PathBuf> = Vec::new();
    if base.exists() {
        files.push(base.clone());
    } else if cli.config.is_some() {
        bail!("no config file at {}", base.display());
    }
    if let Some(p) = overlay.filter(|p| p.exists() && *p != base) {
        files.push(p);
    }

    let mut found: Vec<(PathBuf, config::UnknownKey)> = Vec::new();
    for path in &files {
        for key in config::unknown_keys_in_file(path, cfg)? {
            found.push((path.clone(), key));
        }
    }

    // `#730`: a route declared beside `[provider] fallback` is reachable only by `--route NAME`,
    // and nothing said so. The same finding reaches the text output and `--json`, and nothing here
    // edits the chain: appending a hop is a decision about money and about where text may go.
    let unreachable = cfg.routes_outside_chain();
    // `#1639`: names `[tools] compose` asked for and did not get. Not a fatal finding — the rest of
    // the list stands and the file is never bricked over one line — but a person who wrote
    // `skill_manage` there believes a script may call it, so the sentence says why it may not.
    let compose_dropped = eclipse_core::tools_compose::Compose::resolve(&cfg.tools.compose).1;
    // `#1726`: what `setup` recorded against what the file says now. Local and instant — this is a
    // comparison, not a second probe, and an install that used `config init` has no record at all.
    let setup_drift = eclipse_core::setup_record::drift_for(cfg, &process_env);
    // `#1725`: the one connection here that is **asked** rather than compared. Everything else in
    // this report reads the file against what the build knows; whether a browser container answers
    // is not in any file, and a `[browser] url` that moved is discovered here rather than in the
    // middle of a task. `doctor` stays instant and names the address; this is where it is dialled.
    let browser = if cfg.browser.url.trim().is_empty() {
        None
    } else {
        Some(eclipse_core::tools_browser::probe(&cfg.browser).await)
    };
    // `#1899`: `--strict` counted these and exited 1 while the JSON body carried `[]`, so a script
    // got a red exit with no diagnostic at all. Both sides now name the same warnings.
    let nothing_to_report =
        found.is_empty() && compose_dropped.is_empty() && audio_warnings.is_empty();
    if json {
        let mut rows: Vec<serde_json::Value> = found
            .iter()
            .map(|(path, key)| {
                serde_json::json!({
                    "kind": "unknown-key",
                    "file": path.display().to_string(),
                    "table": key.table,
                    "row": key.row,
                    "key": key.key,
                    "hint": key.hint,
                })
            })
            .collect();
        for name in &unreachable {
            rows.push(serde_json::json!({
                "kind": "unreachable-route",
                "route": name,
                "file": null,
                "reaches": match cfg.role_key_named(name) {
                    // `#2998`: a route named after an unset role key is not reachable only by
                    // `--route` — it is one setting away from being that role's route.
                    Some(key) => format!("{key} = \"{name}\""),
                    None => format!("--route {name}"),
                },
                "detail": cfg.unreached_route_detail(name),
            }));
        }
        for dropped in &compose_dropped {
            rows.push(serde_json::json!({
                "kind": "compose-not-granted",
                "table": "tools",
                "key": "compose",
                "name": dropped.name,
                "why": dropped.why,
            }));
        }
        if let Some(aux) = cfg.aux_is_shadowed() {
            rows.push(serde_json::json!({
                "kind": "unread-key",
                "table": "provider",
                "key": "aux",
                "value": aux,
                "hint": "approver, title and judge all name a route, so nothing falls back to aux",
            }));
        }
        for drift in &setup_drift {
            rows.push(serde_json::json!({
                "kind": "setup-drift",
                "connection": drift.connection,
                "level": match drift.severity {
                    eclipse_core::setup_record::Severity::Warn => "warn",
                    eclipse_core::setup_record::Severity::Note => "note",
                },
                "detail": drift.detail,
                "fix": drift.fix,
            }));
        }
        for warning in &audio_warnings {
            rows.push(serde_json::json!({
                "kind": "audio-route",
                "key": warning.key,
                "detail": warning.detail,
                "fix": warning.fix,
            }));
        }
        if let Some(result) = &browser {
            let (reachable, detail) = match result {
                Ok(said) => (true, said.clone()),
                Err(why) => (false, why.clone()),
            };
            rows.push(serde_json::json!({
                "kind": "browser-endpoint",
                "table": "browser",
                "key": "url",
                "reachable": reachable,
                "detail": detail,
            }));
        }
        println!("{}", serde_json::Value::Array(rows));
    } else if nothing_to_report {
        let what = match files.len() {
            0 => "no config file to check".to_string(),
            1 => format!("checked {}", files[0].display()),
            n => format!("checked {n} files"),
        };
        println!("{} every key is read ({what})", style.green("ok:"));
    } else if !found.is_empty() {
        let mut last: Option<&Path> = None;
        for (path, key) in &found {
            if last != Some(path.as_path()) {
                println!("{}", style.dim(&path.display().to_string()));
                last = Some(path);
            }
            match &key.hint {
                Some(table) if table.is_empty() => println!(
                    "  {} {key} — this key is read at the top level",
                    style.yellow("unknown:")
                ),
                Some(table) => println!(
                    "  {} {key} — nothing reads it here; `{}` is read under [{table}]",
                    style.yellow("unknown:"),
                    key.key
                ),
                None => println!("  {} {key} — nothing reads it", style.yellow("unknown:")),
            }
        }
        println!(
            "{} {} key(s) nothing reads in {} file(s). Not fatal: fix the spelling, or remove the line",
            style.dim("note:"),
            found.len(),
            files.len()
        );
    }
    if !json {
        // `#1639`: a `[tools] compose` name that was not granted. The file is not broken and the
        // rest of the list stands, so this is a note, not a failure — but it is the one place the
        // sentence explaining why lives, and the tool that runs the next script is the one that
        // would have been granted.
        for dropped in &compose_dropped {
            println!(
                "{} `tools.compose` names `{}`, which this build does not grant: {} — the name is \
                 ignored and the rest of the list stands",
                style.yellow("note:"),
                dropped.name,
                dropped.why
            );
        }
        for name in &unreachable {
            println!(
                "{} {}",
                style.dim("note:"),
                cfg.unreached_route_detail(name)
            );
        }
        // `#799`: a key that changes nothing. `aux` is the fallback for the three jobs that can
        // name a route of their own, so with all three set it is never read.
        if let Some(aux) = cfg.aux_is_shadowed() {
            println!(
                "{} `[provider] aux = \"{aux}\"` is not read: `approver`, `title` and `judge` \
                 each name a route, so nothing falls back to it",
                style.dim("note:")
            );
        }
        // `#1726`: the record `setup` wrote against the file as it is now. Said here, before the
        // first turn rather than as a failure in the middle of one.
        for drift in &setup_drift {
            let label = match drift.severity {
                eclipse_core::setup_record::Severity::Warn => style.yellow("warn:"),
                eclipse_core::setup_record::Severity::Note => style.dim("note:"),
            };
            println!("{label} {}", drift.detail);
            if let Some(fix) = &drift.fix {
                println!("  {} {fix}", style.dim("fix:"));
            }
        }
        // `#1725`: the browser, answered rather than described. A container that is down is a
        // `warn`, not a failure — the rest of the config stands — but `--strict` counts it, because
        // a script that asked for a strict check asked about this too.
        if let Some(result) = &browser {
            match result {
                Ok(said) => println!("{} browser: {said} answers", style.dim("ok:")),
                Err(why) => {
                    println!("{} browser: {why}", style.yellow("warn:"));
                    println!(
                        "  {} point `[browser] url` at a container that speaks one of the two \
                         protocols this build drives — a Chrome-family DevTools port, or a \
                         camoufox container's HTTP API — or empty it to remove the five browser \
                         tools",
                        style.dim("fix:")
                    );
                }
            }
        }
    }

    Ok(
        // `config check --strict` fails on any of these: a key nothing reads, a cloud route
        // with no token (`#642`), an audio route that cannot work (`#648`), or a browser endpoint
        // that does not answer (`#1725`).
        if strict
            && !(found.is_empty()
                && key_warnings.is_empty()
                && audio_warnings.is_empty()
                && !matches!(browser, Some(Err(_))))
        {
            1
        } else {
            0
        },
    )
}

/// The session `--continue` should reopen: the most recently touched one **in this workspace**.
///
/// A subagent's session is never it: the child of the last run is newer than the conversation
/// that started it, and continuing it would put the user inside a job they never typed.
///
/// `#2994`: since the store records the project a session ran in, this is scoped to it — the
/// column exists so that `-c` in project A reopens A's newest session instead of yesterday's in
/// project B. **A row with no recorded workspace matches every workspace** (`SessionInfo::
/// in_workspace`): one written before the column existed, and one with no project of its own, so
/// nothing disappears from `-c` after the upgrade. The filter runs first and the newest match
/// wins, which is the simpler of the two rules the issue offers.
fn newest_session(cfg: &Config) -> Result<String> {
    let store = SessionStore::new(cfg.sessions_dir(&process_env)?);
    let workspace = cfg.workspace_root(&process_env).display().to_string();
    let mut sessions = store.list()?;
    // A subagent is a child of a conversation, and an `api` session is a headless call: neither is
    // something a person typed, so `--continue` must not open one. Without the second filter a
    // script polling `/v1` would silently become "most recently used".
    sessions.retain(|s| {
        s.subagent().is_none()
            && !s.is_flare()
            && !s.is_bot()
            && s.origin != SessionStore::API_ORIGIN
            && s.in_workspace(&workspace)
    });
    if sessions.is_empty() {
        anyhow::bail!(
            "no sessions to continue in {workspace} yet — send a message first, or drop --continue"
        );
    }
    sessions.sort_by_key(|s| std::cmp::Reverse(s.updated_ms));
    Ok(sessions.remove(0).id)
}

/// `eclipse upgrade [--check|--dry-run]`: find the install record and hand over to
/// [`upgrade::run`]. A config that does not parse must not stop the tool that fixes installs,
/// so it only widens where runs are looked for, and is ignored when it fails.
fn run_upgrade(cli: &Cli, opts: upgrade::Opts) -> Result<upgrade::Verdict> {
    use eclipse_core::update::InstallMarker;
    let marker = InstallMarker::path(&process_env)
        .context("cannot find the install record: HOME is not set")?;
    // The *root*, not the state directory: a profile's sessions are
    // `<root>/profiles/<name>/state/sessions`, so the scan starts one level up (`#376`).
    let root = config::home_root(&process_env)
        .context("cannot find the home directory: HOME is not set")?;
    let config = load_config(cli).ok();
    let configured = config
        .as_ref()
        .and_then(|c| c.sessions_dir(&process_env).ok());
    let setup = upgrade::Setup {
        marker,
        session_dirs: upgrade::session_dirs(&root, configured),
        update: config.map(|c| c.update).unwrap_or_default(),
    };
    let (mut out, mut err) = (std::io::stdout(), std::io::stderr());
    let verdict = upgrade::run(
        &opts,
        &setup,
        &upgrade::SystemRunner,
        &mut upgrade::Term {
            out: &mut out,
            err: &mut err,
            style: Style::for_stdout(),
            err_style: Style::for_stderr(),
        },
    );
    let _ = out.flush();
    verdict
}

/// The update check for a front door: the notice, which is said once per answer, and the
/// refresh that may still be in flight. The badge is not here — it is the same comparison read
/// again from the same cache, by whichever surface has a line to keep it on.
fn start_update(cfg: &Config) -> eclipse_core::update::Check {
    eclipse_core::update::Check::start(&process_env, &cfg.update)
}

async fn real_main() -> Result<()> {
    let mut cli = Cli::parse();
    let style = Style::for_stdout();
    // Before anything reads a path: an install from before `~/.eclipse` has its config somewhere
    // this binary will not look. Silent when there is nothing to move, which is every ordinary
    // run — and skipped for `migrate`, which prints its own plan.
    if moves_the_legacy_layout(&cli.command) {
        let moved = eclipse_core::migrate::run(&|k: &str| std::env::var(k).ok());
        if !moved.is_empty() {
            eprintln!(
                "{} moved an older install into {}",
                style.cyan("eclipse:"),
                eclipse_core::config::home_root(&|k: &str| std::env::var(k).ok())
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "~/.eclipse".into())
            );
            for line in moved {
                eprintln!("{line}");
            }
            eprintln!(
                "{}",
                style.dim(
                    "  nothing was changed beyond that; `eclipse migrate --dry-run` shows the list"
                )
            );
        }
    }
    // Resolved once, here, so `run`, the REPL and the interface all see the same id and none of
    // them has to know what "most recent" means.
    if cli.continue_session && cli.session.is_none() {
        cli.session = Some(newest_session(&load_config(&cli)?)?);
    }
    let cli = cli;
    match &cli.command {
        Some(Cmd::Upgrade {
            check,
            dry_run,
            no_restart,
            wait_for_idle,
        }) => {
            let opts = upgrade::Opts {
                check: *check,
                dry_run: *dry_run,
                no_restart: *no_restart,
                wait_for_idle: *wait_for_idle,
            };
            match run_upgrade(&cli, opts) {
                Ok(upgrade::Verdict::Behind) => std::process::exit(1),
                Ok(_) => {}
                // A cron job has to tell "behind" from "could not find out".
                Err(e) if *check => {
                    eprintln!("{} {e:#}", Style::for_stderr().red("error:"));
                    std::process::exit(2);
                }
                Err(e) => return Err(e),
            }
        }
        Some(Cmd::Migrate { dry_run }) => {
            let env = |k: &str| std::env::var(k).ok();
            let root = eclipse_core::config::home_root(&env)
                .unwrap_or_else(|| std::path::PathBuf::from("~/.eclipse"));
            let plan = eclipse_core::migrate::plan(&env);
            let header = |head: &str| println!("{} {head}", style.cyan("eclipse:"));
            if plan.absent {
                let old = eclipse_core::migrate::legacy(&env);
                header(&format!(
                    "nothing to migrate: no older install at {} or {}",
                    old.as_ref()
                        .map(|l| l.config.display().to_string())
                        .unwrap_or_default(),
                    old.as_ref()
                        .map(|l| l.state.display().to_string())
                        .unwrap_or_default()
                ));
                return Ok(());
            }
            if plan.steps.is_empty() {
                header(&format!("already in one directory: {}", root.display()));
                return Ok(());
            }
            // A plan whose every step is skipped is still worth printing: "kept, because the
            // destination exists" is the answer to "what happened to my old config".
            let moving = !plan.is_empty();
            if *dry_run {
                header(if moving {
                    "would move:"
                } else {
                    "nothing to move; these are already in place:"
                });
                for line in plan.report(&root) {
                    println!("{line}");
                }
                println!(
                    "{}",
                    style.dim(if moving {
                        "  nothing has been changed; run `eclipse migrate` to do it"
                    } else {
                        "  nothing has been changed, and nothing needs to be"
                    })
                );
                return Ok(());
            }
            // `run` is silent when nothing moves (#787), which is right for the automatic pass and
            // wrong for this verb: a person who asked to migrate deserves the lines that say why
            // their file stayed where it is.
            if !moving {
                header(&format!("already in one directory: {}", root.display()));
                for line in plan.report(&root) {
                    println!("{line}");
                }
                println!(
                    "{}",
                    style.dim("  nothing has been changed, and nothing needs to be")
                );
                return Ok(());
            }
            header(&format!("moving into {}:", root.display()));
            for line in eclipse_core::migrate::run(&env) {
                println!("{line}");
            }
        }

        Some(Cmd::Plugins { action }) => match action {
            PluginsCmd::List { json } => {
                let cfg = load_config(&cli)?;
                let style = Style::for_stdout().with_color_pref(cfg.cli.color);
                print_plugins(&cfg, &style, *json);
            }
            // `#1199`: the same two commands, because a plugin is a directory too. Installing one
            // is not trusting it: `plugins.trust` is what decides that, and a copy does not write
            // there.
            PluginsCmd::Install { source, name, json } => {
                let cfg = load_config(&cli)?;
                let style = Style::for_stdout().with_color_pref(cfg.cli.color);
                plugins_cli::install(&cfg, &style, source.clone(), name.as_deref(), *json)?;
            }
            PluginsCmd::Search { query, json } => {
                let cfg = load_config(&cli)?;
                let style = Style::for_stdout().with_color_pref(cfg.cli.color);
                plugins_cli::search(&cfg, &style, query, *json)?;
            }
            PluginsCmd::Index { action } => {
                let cfg = load_config(&cli)?;
                let style = Style::for_stdout().with_color_pref(cfg.cli.color);
                match action {
                    PluginsIndexCmd::Add { url, json } => {
                        plugins_cli::index_add(&cfg, &style, url.clone(), *json).await?
                    }
                    PluginsIndexCmd::List { json } => plugins_cli::index_list(&cfg, &style, *json)?,
                    PluginsIndexCmd::Remove { url } => {
                        plugins_cli::index_remove(&cfg, &style, url)?
                    }
                }
            }
            PluginsCmd::Update { name, all, json } => {
                let cfg = load_config(&cli)?;
                let style = Style::for_stdout().with_color_pref(cfg.cli.color);
                plugins_cli::update(&cfg, &style, name.as_deref(), *all, *json)?;
            }
            PluginsCmd::Test {
                tool,
                arguments,
                json,
            } => {
                let cfg = load_config(&cli)?;
                let style = Style::for_stdout().with_color_pref(cfg.cli.color);
                let code = plugins_cli::test(&cfg, &style, tool, arguments, *json).await?;
                if code != 0 {
                    std::process::exit(code);
                }
            }
        },
        Some(Cmd::Mcp { action }) => {
            let cfg = load_config(&cli)?;
            let style = Style::for_stdout().with_color_pref(cfg.cli.color);
            match action {
                McpCmd::List { json } => print_mcp(&cfg, &style, *json, None),
                McpCmd::Test { name } => print_mcp(&cfg, &style, false, Some(name)),
                McpCmd::Add {
                    name,
                    url,
                    command,
                    args,
                    transport,
                    prefix,
                    policy,
                    token_env,
                    timeout,
                    env,
                    disabled,
                    oauth,
                } => {
                    let spec = mcp_spec_from_flags(
                        name.clone(),
                        url.clone(),
                        command.clone(),
                        args.clone(),
                        transport.clone(),
                        prefix.clone(),
                        policy.clone(),
                        token_env.clone(),
                        *timeout,
                        env.clone(),
                        *disabled,
                        *oauth,
                    )?;
                    if spec.auth == eclipse_core::mcp::AuthMode::OAuth {
                        // Said before the file is edited: the entry is written either way, and the
                        // verb that mints the credential is the next thing the person needs.
                        println!(
                            "{} `--oauth` writes `auth = \"oauth\"`; finish with `eclipse mcp auth {}` — the flow opens a browser and cannot run by itself",
                            style.dim("note:"),
                            spec.name
                        );
                    }
                    let path = config_write_target(&cli)?;
                    let text = config_text_or_empty(&path)?;
                    let edited = eclipse_core::config::mcp_add(&text, &spec)
                        .map_err(|e| anyhow::anyhow!("{e}"))?;
                    config::save_config_text(&path, &edited)?;
                    // Read back from disk, like `config set`: the proof is that a fresh load agrees.
                    let after = load_config(&cli)?;
                    match after.mcp.iter().find(|e| e.name == spec.name) {
                        Some(entry) => println!(
                            "{} mcp:{} ({}) in {}",
                            style.green("added"),
                            entry.name,
                            entry.transport.as_str(),
                            path.display()
                        ),
                        None => bail!(
                            "the entry did not read back from {}; check the file",
                            path.display()
                        ),
                    }
                    if spec.disabled {
                        println!(
                            "{} it is declared `disabled`, so it contributes nothing until `eclipse mcp enable {}`",
                            style.dim("note:"),
                            spec.name
                        );
                    }
                }
                McpCmd::Auth {
                    name,
                    no_browser,
                    timeout,
                } => mcp_auth(&cli, &style, name, *no_browser, *timeout)?,
                McpCmd::Remove { name } => {
                    let path = config_write_target(&cli)?;
                    let text = config_text_or_empty(&path)?;
                    let edited = eclipse_core::config::mcp_remove(&text, name)
                        .map_err(|e| anyhow::anyhow!("{e}"))?;
                    config::save_config_text(&path, &edited)?;
                    let after = load_config(&cli)?;
                    if after.mcp.iter().any(|e| &e.name == name) {
                        bail!("`{name}` still loads; nothing was removed cleanly, check the file");
                    }
                    println!(
                        "{} mcp:{} from {}",
                        style.green("removed"),
                        name,
                        path.display()
                    );
                    // `#936`: a retired entry leaves no credential behind. A token file nothing
                    // points at is a credential waiting for a name to be reused.
                    delete_credential(&after, name, &style);
                }
                McpCmd::Enable { name } => set_mcp_disabled(&cli, &style, name, false)?,
                McpCmd::Disable { name } => set_mcp_disabled(&cli, &style, name, true)?,
            }
        }
        Some(Cmd::Web { action }) => {
            let style = Style::for_stdout()
                .with_color_pref(load_config(&cli).map(|c| c.cli.color).unwrap_or_default());
            match action {
                WebCmd::Passwd { user, stdin } => {
                    let lines = web_cmd::passwd(
                        &web_cmd::Request {
                            user: user.clone(),
                            stdin: *stdin,
                        },
                        &eclipse_core::config::process_env,
                        &style,
                    )?;
                    for line in lines {
                        println!("{line}");
                    }
                }
            }
            return Ok(());
        }
        Some(Cmd::Route { action }) => match action {
            RouteCmd::Health { json, reset } => {
                let cfg = load_config(&cli)?;
                let style = Style::for_stdout().with_color_pref(cfg.cli.color);
                let store = SessionStore::new(cfg.sessions_dir(&process_env)?);
                // `#2608`: the operator reset. A route whose server is fixed, or whose account
                // was topped up, must be reachable again without deleting a database row by hand.
                if let Some(name) = reset.as_deref() {
                    let cleared = store.reset_route_health(name)?;
                    println!(
                        "{} {}",
                        style.dim(if cleared { "cleared:" } else { "nothing:" }),
                        if cleared {
                            format!("route `{name}` is trusted again")
                        } else {
                            format!("route `{name}` had no health row")
                        }
                    );
                    return Ok(());
                }
                // Every route the chain names, plus any route with a row that is no longer in it:
                // a route removed from the config with a bench still on record is a fact worth
                // showing rather than a row that disappears.
                let rows = store.route_healths()?;
                let now = eclipse_core::route_health::now_ms();
                let mut known: Vec<String> = Agent::from_config(&cfg)?
                    .route_infos()
                    .into_iter()
                    .map(|r| r.name)
                    .collect();
                for row in &rows {
                    if !known.contains(&row.route) {
                        known.push(row.route.clone());
                    }
                }
                if *json {
                    let out: Vec<serde_json::Value> = known
                        .iter()
                        .map(|name| {
                            let h = rows
                                .iter()
                                .find(|r| &r.route == name)
                                .cloned()
                                .unwrap_or_else(|| eclipse_core::route_health::Health {
                                    route: name.clone(),
                                    ..eclipse_core::route_health::Health::default()
                                });
                            serde_json::json!({
                                "route": h.route,
                                "open": h.is_open(now),
                                "terminal": h.terminal,
                                "remaining_secs": h.remaining_secs(now),
                                "fails": h.fails,
                                "trips": h.trips,
                                "last_error": h.last_error,
                                "last_at_ms": h.last_at_ms,
                            })
                        })
                        .collect();
                    println!("{}", serde_json::Value::Array(out));
                } else if known.is_empty() {
                    println!("{} no routes are configured", style.dim("note:"));
                } else {
                    for name in &known {
                        let h = rows
                            .iter()
                            .find(|r| &r.route == name)
                            .cloned()
                            .unwrap_or_else(|| eclipse_core::route_health::Health {
                                route: name.clone(),
                                ..eclipse_core::route_health::Health::default()
                            });
                        let line = eclipse_core::route_health::describe_row(&h, now);
                        if h.is_open(now) {
                            println!("{} {line}", style.yellow("benched:"));
                        } else {
                            println!("{} {line}", style.dim("ok:"));
                        }
                    }
                }
            }
        },
        Some(Cmd::Models) => {
            let cfg = load_config(&cli)?;
            let agent = Agent::from_config(&cfg)?;
            let style = Style::for_stdout().with_color_pref(cfg.cli.color);
            // The selected route, so the list is of the server a run would talk to: the pinned
            // route, else the first of the chain, else `[provider]`.
            let selected = agent.route_infos().into_iter().next();
            let base_url = selected
                .as_ref()
                .map(|r| r.endpoint.clone())
                .unwrap_or_else(|| cfg.provider.base_url.clone());
            let current = cli.model.clone().unwrap_or_else(|| {
                selected
                    .as_ref()
                    .map(|r| r.model.clone())
                    .unwrap_or_else(|| cfg.provider.model.clone())
            });
            if let Some(r) = selected.as_ref().filter(|r| r.name != "default") {
                println!("{} {}", style.dim("route:"), style.cyan(&r.name));
            }
            match agent.list_models().await {
                Ok(models) if models.is_empty() => {
                    println!(
                        "{} answered, but named no models. Set the route's `model` by hand.",
                        style.dim(&base_url)
                    );
                }
                Ok(models) => {
                    println!("{} {}", style.dim("endpoint:"), style.cyan(&base_url));
                    for (i, m) in models.iter().enumerate() {
                        let mark = if *m == current {
                            style.green("*")
                        } else {
                            " ".to_string()
                        };
                        println!("{mark} {}) {m}", i + 1);
                    }
                    println!();
                    println!(
                        "{}",
                        style.dim("`*` is what this configuration uses. `eclipse --model NAME` picks another for one run; /model does the same inside the interface.")
                    );
                }
                Err(e) => {
                    // A server that will not answer is a different problem from one that
                    // answers with nothing, and the message says which. `main` prints the one
                    // `error:` line, so this arm says only the endpoint, once.
                    return Err(anyhow::anyhow!("could not list models at {base_url}: {e}"));
                }
            }
        }
        Some(Cmd::Tools { action }) => match action {
            ToolsCmd::List { json } => {
                let cfg = load_config(&cli)?;
                print_tools(&cfg, &style, *json);
            }
            ToolsCmd::Schema => {
                let cfg = load_config(&cli)?;
                let (registry, problems) = build_registry(&cfg);
                for problem in &problems {
                    eprintln!("{} {problem}", style.yellow("warning:"));
                }
                let mut document = registry.schema_document();
                // The profile decides what the request carries; a schema that described only the
                // tools would leave out the half of the request the model does not see.
                if let Some(obj) = document.as_object_mut() {
                    obj.insert(
                        "provider".to_string(),
                        provider_report::report(&cfg).as_json(),
                    );
                }
                println!("{}", serde_json::to_string_pretty(&document)?);
            }
        },
        Some(Cmd::Skills { action }) => {
            let cfg = load_config(&cli)?;
            match action {
                SkillsCmd::List { json } => skills_cli::list(&cfg, &style, *json)?,
                SkillsCmd::View { name } => skills_cli::view(&cfg, &style, name)?,
                SkillsCmd::Validate => skills_cli::validate(&cfg, &style)?,
                SkillsCmd::Install {
                    source,
                    name,
                    set,
                    json,
                } => {
                    skills_cli::install(&cfg, &style, source.clone(), name.as_deref(), *set, *json)?
                }
                SkillsCmd::Update { name, all, json } => {
                    skills_cli::update(&cfg, &style, name.as_deref(), *all, *json)?
                }
            }
        }
        Some(Cmd::Checkpoints { action }) => {
            let cfg = load_config(&cli)?;
            let style = Style::for_stdout().with_color_pref(cfg.cli.color);
            match action.as_ref() {
                None => checkpoints_cli::status(&cfg, &style, false)?,
                Some(CheckpointsCmd::Status { json }) => {
                    checkpoints_cli::status(&cfg, &style, *json)?
                }
                Some(CheckpointsCmd::List { dir, json }) => {
                    checkpoints_cli::list(&cfg, &style, dir.clone(), *json)?
                }
                Some(CheckpointsCmd::Rollback {
                    n,
                    dir,
                    all,
                    file,
                    dry_run,
                }) => checkpoints_cli::rollback(
                    &cfg,
                    &style,
                    n,
                    dir.clone(),
                    *all,
                    file.clone(),
                    *dry_run,
                )?,
                Some(CheckpointsCmd::Diff { n, dir, file }) => {
                    checkpoints_cli::diff(&cfg, &style, n, dir.clone(), file.clone())?
                }
                Some(CheckpointsCmd::Prune) => checkpoints_cli::prune(&cfg, &style)?,
            }
        }
        Some(Cmd::ToolCall { name, arguments }) => {
            // Deliberately before the config is loaded: this command runs inside a child process
            // whose only job is to hand one call to the run that started it, and it must work
            // even when the child's HOME or config differs from the parent's.
            let arguments = if arguments.is_empty() {
                use std::io::Read;
                let mut buf = String::new();
                let _ = std::io::stdin().read_to_string(&mut buf);
                // `{"path": …}` on stdin, or nothing at all.
                if buf.trim().is_empty() {
                    String::new()
                } else {
                    buf
                }
            } else {
                arguments.clone()
            };
            let (text, code) = eclipse_core::tools_bridge::call_over_bridge(name, &arguments).await;
            if code == 0 {
                println!("{text}");
            } else {
                eprintln!("{text}");
            }
            if code != 0 {
                std::process::exit(code);
            }
        }
        Some(Cmd::Verify {
            path,
            detect_only,
            save,
            json,
            phase,
            timeout,
            ready_timeout,
        }) => {
            let cfg = load_config(&cli)?;
            let style = Style::for_stdout().with_color_pref(cfg.cli.color);
            let code = verify_cli::run(
                &style,
                path.as_deref(),
                &verify_cli::Args {
                    detect_only: *detect_only,
                    save: *save,
                    json: *json,
                    phases: phase.clone(),
                    timeout_secs: *timeout,
                    ready_timeout_secs: *ready_timeout,
                },
            )?;
            if code != 0 {
                std::process::exit(code);
            }
        }
        Some(Cmd::Scripts { action }) => {
            let cfg = load_config(&cli)?;
            match action {
                ScriptsCmd::List { json } => scripts_cli::list(&cfg, &style, *json)?,
                ScriptsCmd::Run {
                    name,
                    args,
                    timeout,
                } => {
                    let code = scripts_cli::run(&cfg, name, args, *timeout)?;
                    if code != 0 {
                        std::process::exit(code);
                    }
                }
                ScriptsCmd::Cat { name } => scripts_cli::cat(&cfg, name)?,
            }
        }
        Some(Cmd::Cron { action }) => {
            let cfg = load_config(&cli)?;
            let root = config::home_root(&process_env).ok_or_else(|| {
                anyhow::anyhow!("cannot find the Eclipse home directory: HOME is not set")
            })?;
            match action {
                CronCmd::List { json } => cron_cli::list(&cfg, &root, *json, &style)?,
                CronCmd::Run { name, force, json } => {
                    let code =
                        cron_cli::run(&cfg, &root, name.as_deref(), *force, *json, &style).await?;
                    if code != 0 {
                        std::process::exit(code);
                    }
                }
                CronCmd::Add {
                    name,
                    schedule,
                    prompt,
                    script,
                    monitor_url,
                    monitor_script,
                    context_from,
                    continuity,
                    deliver,
                    route,
                    workdir,
                    skills,
                    schema,
                    max_iterations,
                    session,
                } => cron_cli::add(
                    &root,
                    name,
                    schedule,
                    prompt.as_deref(),
                    script.clone(),
                    match (monitor_url, monitor_script.is_empty()) {
                        (Some(url), true) => Some(eclipse_core::cron::Monitor::Url(url.clone())),
                        (None, false) => Some(eclipse_core::cron::Monitor::Script(monitor_script.clone())),
                        (None, true) => None,
                        (Some(_), false) => {
                            return Err(anyhow::anyhow!(
                                "a job has one monitor: `--monitor-url` or `--monitor-script`, not both"
                            ))
                        }
                    },
                    context_from.clone(),
                    *continuity,
                    deliver.as_deref(),
                    route.as_deref(),
                    workdir.as_deref(),
                    skills.clone(),
                    schema.as_deref(),
                    *max_iterations,
                    session.as_deref(),
                    &style,
                )?,
                CronCmd::Remove { name } => cron_cli::remove(&root, name, &style)?,
                CronCmd::Enable { name } => cron_cli::toggle(&root, name, true, &style)?,
                CronCmd::Disable { name } => cron_cli::toggle(&root, name, false, &style)?,
                CronCmd::Logs { name, limit, json } => {
                    cron_cli::logs(&root, name, *limit, *json, &style)?
                }
                CronCmd::InstallTimer => cron_cli::install_timer(&style)?,
                CronCmd::RemoveTimer => cron_cli::remove_timer(&style)?,
            }
        }
        Some(Cmd::Gateway { action }) => match action {
            GatewayCmd::Run => gateway_cli::run(cli.profile.as_deref(), cli.config.as_deref())?,
            GatewayCmd::Install => {
                gateway_cli::install(&style, cli.profile.as_deref(), cli.config.as_deref())?
            }
            GatewayCmd::Start => gateway_cli::start(&style)?,
            GatewayCmd::Restart => gateway_cli::restart(&style)?,
            GatewayCmd::Stop => gateway_cli::stop(&style)?,
            GatewayCmd::Uninstall => gateway_cli::uninstall(&style)?,
            GatewayCmd::Status => gateway_cli::status(&style)?,
        },
        Some(Cmd::Generation { action }) => match action {
            GenerationCmd::Templates { export, force, dir } => {
                let cfg = load_config(&cli)?;
                let target = dir
                    .clone()
                    .unwrap_or_else(|| cfg.generation_template_dir(&process_env));
                if *export {
                    for line in
                        generation_cli::export(&target, *force).map_err(anyhow::Error::msg)?
                    {
                        println!("{line}");
                    }
                    println!(
                        "{} the shipped graphs are now in {}: edit one and it wins",
                        style.dim("eclipse:"),
                        target.display()
                    );
                } else {
                    println!(
                        "{}",
                        generation_cli::listing(&cfg, &process_env, dir.as_deref())
                    );
                }
            }
        },
        Some(Cmd::Profiles { action }) => match action {
            ProfilesCmd::List => {
                let cfg = load_config(&cli)?;
                let place = cfg.where_am_i(&process_env, config_target(&cli).ok().as_deref());
                println!("{}", profiles_cli::list(&place, &process_env));
            }
        },
        Some(Cmd::Setup) => {
            let target = setup_target(&cli)?;
            match setup::run(&target, true).await? {
                setup::Outcome::Wrote(done) => {
                    println!();
                    if done.dashboard {
                        println!(
                            "  Ready. `eclipse` opens the interface; `eclipse-web` serves the dashboard."
                        );
                    } else {
                        println!("  Ready. `eclipse` opens the interface.");
                    }
                    if !Style::for_stdout().tty {
                        println!("  (run it from a terminal to get the full-screen interface)");
                    }
                }
                setup::Outcome::Cancelled => bail!("setup cancelled; nothing was written"),
            }
        }
        Some(Cmd::Doctor {
            fix,
            strict,
            json,
            offline,
            enable,
            repair,
        }) => {
            let code = doctor_command(
                &cli,
                *fix,
                *strict,
                *json,
                *offline,
                enable.as_deref(),
                repair.as_deref(),
            )?;
            if code != 0 {
                std::process::exit(code);
            }
        }
        Some(Cmd::Config { action }) => match action {
            ConfigCmd::Init { force } => {
                let path = config_target(&cli)?;
                // The whole directory first, so that the layout is what you see rather than
                // something described in a document. Best effort: a config that cannot create a
                // sibling directory still writes the config.
                if let Some(root) = path.parent() {
                    let _ = config::ensure_layout(root);
                    // Seed the three context files too (AGENT.md, USER.md, MEMORY.md): the
                    // layout is not finished until the agent knows who it is talking to.
                    let memory_dir = root.join("memory");
                    match config::seed_context_files(&memory_dir) {
                        Ok(created) => {
                            for p in &created {
                                println!("{} {}", style.green("wrote"), p.display());
                            }
                        }
                        Err(e) => eprintln!("could not seed the context files ({e}); the layout is otherwise untouched"),
                    }
                }
                let report = config::write_starter_config(&path, *force, &process_env)?;
                println!("{} {}", style.green("wrote"), report.config.display());
                if report.dotenv_written {
                    println!(
                        "{} {} (mode 0600; the dashboard token lives there, never here)",
                        style.green("wrote"),
                        report.dotenv.display()
                    );
                } else {
                    println!(
                        "{} {} was left alone: it holds your secrets",
                        style.dim("kept"),
                        report.dotenv.display()
                    );
                }
                // The manual, beside the config: a file with no prose in it is only friendly if
                // the prose is written for you. Best effort — a manual that cannot be written must
                // not fail the install that just worked.
                match config::Config::load_with(Some(&report.config), &process_env)
                    .ok()
                    .map(|cfg| {
                        docs_cli::write_page(&report.config, &cfg, env!("CARGO_PKG_VERSION"))
                    }) {
                    Some(Ok(page)) => println!("{} {}", style.green("wrote"), page.display()),
                    _ => eprintln!(
                        "could not write the manual beside {}; `eclipse config docs` writes it",
                        report.config.display()
                    ),
                }
                println!(
                    "Edit {} to set provider.base_url and provider.model; put keys in the \
                     .env and refer to them as ${{NAME}}.",
                    report.config.display()
                );
            }
            ConfigCmd::Path => println!("{}", config_target(&cli)?.display()),
            ConfigCmd::Docs { format, out, open } => {
                let cfg = load_config(&cli)?;
                let version = env!("CARGO_PKG_VERSION");
                let config_path = config_target(&cli)?;
                if format != "html" {
                    // `--out` is honored for every format, not only the html default: a flag that
                    // parses and is ignored is a lie about the outcome.
                    let text = if format == "json" {
                        docs_cli::json(&cfg)
                    } else {
                        docs_cli::text(&cfg)
                    };
                    match out.as_deref() {
                        None | Some("-") => print!("{text}"),
                        Some(target) => {
                            let path = std::path::PathBuf::from(target);
                            if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
                                std::fs::create_dir_all(dir)
                                    .with_context(|| format!("creating {}", dir.display()))?;
                            }
                            std::fs::write(&path, &text)
                                .with_context(|| format!("writing {}", path.display()))?;
                            println!("{} {}", style.green("wrote"), path.display());
                        }
                    }
                    if *open {
                        eprintln!(
                            "{} `--open` only applies to `--format html`",
                            style.yellow("note:")
                        );
                    }
                    return Ok(());
                }
                let page = if let Some(target) = out.as_deref().filter(|t| *t != "-") {
                    let path = std::path::PathBuf::from(target);
                    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
                        std::fs::create_dir_all(dir)
                            .with_context(|| format!("creating {}", dir.display()))?;
                    }
                    std::fs::write(&path, docs_cli::html(&cfg, version))
                        .with_context(|| format!("writing {}", path.display()))?;
                    path
                } else if out.as_deref() == Some("-") {
                    print!("{}", docs_cli::html(&cfg, version));
                    std::path::PathBuf::new()
                } else {
                    docs_cli::write_page(&config_path, &cfg, version).with_context(|| {
                        format!("writing the manual beside {}", config_path.display())
                    })?
                };
                if !page.as_os_str().is_empty() {
                    println!("{} {}", style.green("wrote"), page.display());
                    // Only the default destination is twinned: `--out <path>` wrote exactly
                    // the file that was asked for, and claiming a second one would be a lie.
                    if out.is_none() {
                        println!(
                            "{} {}",
                            style.green("wrote"),
                            docs_cli::text_path(&config_path).display()
                        );
                    }
                    println!(
                        "{}",
                        style.dim(
                            "the html is for a person, the .txt for an agent; `--format json` for a program, `--format text` for a pipe"
                        )
                    );
                    if *open {
                        open_page(&page);
                    }
                }
            }
            ConfigCmd::Explain { key } => {
                let cfg = load_config(&cli)?;
                match docs_cli::explain(&cfg, key) {
                    Ok(text) => print!("{text}"),
                    Err(message) => bail!("{message}"),
                }
            }
            ConfigCmd::Migrate { dry_run, json } => {
                let path = config_target(&cli)?;
                // An overlay is a replacement list, not a complete config: writing every key into
                // it would pin the base's defaults in the one file that exists to not do that. The
                // target is normally the base file (`config_target` ignores `--profile`), so this
                // only fires for `--config …/profiles/<name>/config.toml`.
                if path
                    .parent()
                    .and_then(|dir| dir.parent())
                    .and_then(|dir| dir.file_name())
                    .is_some_and(|name| name == "profiles")
                {
                    bail!(
                        "{} is a profile overlay, and a migration only ever writes a complete \
                         config. The base file is the one to migrate: `eclipse config migrate` \
                         without `--profile`",
                        path.display()
                    );
                }
                let ours = std::fs::read_to_string(&path).with_context(|| {
                    format!(
                        "reading {} — there is no config to migrate yet; `eclipse config init` \
                         writes one",
                        path.display()
                    )
                })?;
                let baseline = std::fs::read_to_string(config::baseline_path(&path)).ok();
                let theirs = config::starter_config()?;
                let plan = config::migration_plan(&ours, baseline.as_deref(), &theirs)
                    .map_err(|e| anyhow::anyhow!(e))?;
                if *json {
                    print!("{}", migration_json(&plan));
                } else {
                    println!(
                        "{}: config_version {} -> {}",
                        path.display(),
                        plan.from,
                        plan.to
                    );
                    if plan.baseline_missing {
                        println!(
                            "{}",
                            style.dim(
                                "no baseline was kept for this file, so only additions were \
                                 decided; a value you changed stays whatever it is"
                            )
                        );
                    }
                    for change in plan.notable() {
                        println!("  {change}");
                    }
                    if plan.kept() > 0 {
                        println!(
                            "  {}",
                            style.dim(&format!(
                                "{} other key(s) left as they are (a value you set stays yours)",
                                plan.kept()
                            ))
                        );
                    }
                    if plan.notable().is_empty() && plan.from == plan.to {
                        println!("{}", style.green("already current: nothing to do"));
                    }
                }
                if *dry_run {
                    if !*json {
                        println!("{}", style.dim("dry run: nothing was written"));
                    }
                } else if plan.text != ours {
                    let backup = path.with_extension("toml.bak");
                    std::fs::copy(&path, &backup)
                        .with_context(|| format!("writing {}", backup.display()))?;
                    // `#408`: a migration truncated the config before writing the merged one, so a
                    // crash in between left a file that loads as defaults. (The `.bak` above is the
                    // second net; this is the one that means it is rarely needed.)
                    eclipse_core::atomic::write_file_atomically(&path, &plan.text)
                        .with_context(|| format!("writing {}", path.display()))?;
                    // The file that was just written *is* the current template, with edits: record
                    // it as the baseline so the next migration can tell the two apart.
                    let _ = config::migrate::write_baseline(&path);
                    if !json {
                        println!(
                            "{} wrote {} ({} kept as {})",
                            style.green("migrated:"),
                            path.display(),
                            style.dim("backup"),
                            backup.display()
                        );
                    }
                }
            }
            ConfigCmd::Check { strict, json } => {
                // `#2609`: an allowlist naming an interpreter is refused at load, so `?` here
                // would print the load error and stop — no finding, no fix line. The entry is
                // named and given a fix instead, which is what an install that already carries
                // such a list needs to read.
                let cfg = match load_config(&cli) {
                    Ok(cfg) => cfg,
                    Err(e) => {
                        let path = config_target(&cli)?;
                        let text = read_config_text(&path).unwrap_or_default();
                        let bad = eclipse_core::tools_allowlist::check_config_text(&text);
                        if bad.is_empty() {
                            return Err(e);
                        }
                        if *json {
                            let rows: Vec<serde_json::Value> = bad
                                .iter()
                                .map(|b| {
                                    serde_json::json!({
                                        "kind": "shell-allowlist-refusal",
                                        "table": "tools",
                                        "key": "shell_allowlist",
                                        "entry": b.entry,
                                        "program": b.program,
                                        "why": b.refusal.why(),
                                        "fix": "remove the entry from [tools] shell_allowlist; until it is gone the config does not load",
                                    })
                                })
                                .collect();
                            println!("{}", serde_json::Value::Array(rows));
                        } else {
                            for b in &bad {
                                println!("{} {}", style.yellow("warn:"), b.message());
                            }
                            println!(
                                "  {} remove the entry from [tools] shell_allowlist; until it is \
                                 gone the config does not load",
                                style.dim("fix:")
                            );
                        }
                        // `#2649`: a shell_allowlist refusal is not a warning with a strict flag —
                        // the config does not load at all, so no command can run. Exit 1 the way
                        // every other `load_config` failure does.
                        std::process::exit(1);
                    }
                };
                let code = check_config(&cfg, &cli, &style, *strict, *json).await?;
                if code != 0 {
                    std::process::exit(code);
                }
            }
            ConfigCmd::Show => {
                let cfg = load_config(&cli)?;
                println!("# profile: {}", cfg.profile_name());
                if cfg.dotenv.files.is_empty() {
                    println!(
                        "# .env: none (create one with `eclipse config init`; secrets belong \
                         there, not here)"
                    );
                } else {
                    for f in &cfg.dotenv.files {
                        println!("# .env: {}", f.display());
                    }
                }
                // A config with no usable provider still shows; the chain is extra, not required.
                if let Ok(chain) = cfg.chain() {
                    use eclipse_core::config::ChainSource;
                    let how = match chain.source {
                        ChainSource::Default => "default route only",
                        ChainSource::Fallback => "fallback chain",
                        ChainSource::Pinned => "pinned, no fallback",
                    };
                    let names: Vec<&str> = chain.routes.iter().map(|r| r.name.as_str()).collect();
                    println!("# routes: {} ({how})", names.join(" \u{2192} "));
                    for r in &chain.routes {
                        println!("#   {}: {} @ {}", r.name, r.config.model, r.config.base_url);
                    }
                    // The routes in effect, not the keys as written: under a pin the config's
                    // `aux` is not what runs, and a header that repeated it would be a lie.
                    let effective = |role: Option<&eclipse_core::config::NamedRoute>| match role {
                        Some(r) if chain.source == ChainSource::Pinned => {
                            format!("{} (pinned)", r.name)
                        }
                        Some(r) => r.name.clone(),
                        None => "(not set)".to_string(),
                    };
                    println!("# aux: {}", effective(chain.aux.as_ref()));
                    println!("# delegate: {}", effective(chain.delegate.as_ref()));
                    if !cfg.audio.transcribe.trim().is_empty() {
                        println!("# audio.transcribe: {}", cfg.audio.transcribe.trim());
                    }
                    if !cfg.audio.speak.trim().is_empty() {
                        println!("# audio.speak: {}", cfg.audio.speak.trim());
                    }
                    println!("# roles:");
                    for role in chain.roles() {
                        println!("#   {role}");
                    }
                }
                for line in eclipse_core::hooks::describe(&cfg.hooks) {
                    println!("{line}");
                }
                print!("{}", cfg.to_toml_redacted()?);
            }
            ConfigCmd::Keys { json } => {
                let cfg = load_config(&cli)?;
                let settings = cfg.settings();
                if *json {
                    let rows: Vec<serde_json::Value> = settings
                        .iter()
                        .map(|s| {
                            serde_json::json!({
                                "key": s.path(),
                                "section": s.section,
                                // A secret's *value* never leaves this process; that it is set,
                                // and what it is called, is not a secret.
                                "value": if s.secret { serde_json::Value::Null } else { serde_json::json!(s.rendered()) },
                                "default": s.default.as_ref().map(std::string::ToString::to_string),
                                "is_default": s.is_default(),
                                "secret": s.secret,
                                "applies": s.applies.as_str(),
                            })
                        })
                        .collect();
                    println!("{}", serde_json::to_string_pretty(&rows)?);
                } else {
                    for s in settings {
                        println!("{s}");
                    }
                }
            }
            ConfigCmd::Set { key, value } => {
                let path = config_write_target(&cli)?;
                let text = config_text_or_empty(&path)?;
                // TOML first, string second: `config set provider.model qwen3.8-27b` has to do
                // what it says, and `config set web.port 9000` has to be a number.
                let typed = eclipse_core::config::parse_value(value);
                let edited = eclipse_core::config::set_in_text(&text, key, &typed)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                // The same rule `/set` follows (`settings_cli::set_one`, `#596`): the file is not
                // replaced until a copy of it has loaded, because a `config set` that breaks the
                // config leaves nothing to run `config set` with.
                //
                // The loader takes the text, so a profile overlay is proved as base-plus-overlay
                // instead of being saved and checked afterwards (`#1008`).
                // The loader takes the text, so a profile overlay is proved as base-plus-overlay
                // instead of being saved and checked afterwards (`#1008`). An explicit `--config`
                // is that file and nothing else (`#1044`), so there is no base beneath it: the
                // edited text *is* the configuration, and proving the unedited file as the base
                // let every key the edit removed survive into the proof.
                let writes_overlay = cli.config.is_none()
                    && matches!(cli.profile.as_deref(), Some(name) if name != "default");
                let proved = Some(
                    prove_or_refuse(|| {
                        let (base, base_text, overlay) = if writes_overlay {
                            let base = config_target(&cli)?;
                            let text = config_text_or_empty(&base)?;
                            (Some(base), text, Some(edited.clone()))
                        } else {
                            (Some(path.clone()), edited.clone(), None)
                        };
                        let mut cfg = Config::load_with_text(
                            base.as_deref(),
                            cli.profile.as_deref(),
                            &base_text,
                            overlay.as_deref(),
                            &process_env,
                        )?;
                        // One rule on both arms (`#1045`): a `--route` (or `ECLIPSE_ROUTE`) this
                        // file cannot satisfy is a refusal, not a saved file. The overlay arm
                        // returned `Ok(cfg)` and saved the unresolvable pin.
                        cfg.pin_route(cli.route.as_deref(), &process_env)?;
                        Ok(cfg)
                    })
                    .map_err(|e| anyhow::anyhow!("{e}"))?,
                );
                let after = save_read_back(&path, &text, &edited, proved, || load_config(&cli))?;
                println!(
                    "{} {} = {} in {}",
                    style.green("set"),
                    key,
                    after
                        .setting(key)
                        .map_or_else(|| "(?)".into(), |s| s.rendered()),
                    path.display()
                );
                if after.setting(key).map(|s| s.applies) == Some(config::Applies::RestartProcess) {
                    println!(
                        "{} this key is read when the dashboard starts; restart eclipse-web to use it",
                        style.dim("note:")
                    );
                }
            }
            ConfigCmd::Unset { key } => {
                let path = config_write_target(&cli)?;
                let text = config_text_or_empty(&path)?;
                let edited = eclipse_core::config::unset_in_text(&text, key)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                // Proved before it is written, like `set` above and for the same reason: commenting
                // a line out can still leave a file the loader refuses.
                // The loader takes the text, so a profile overlay is proved as base-plus-overlay
                // instead of being saved and checked afterwards (`#1008`). An explicit `--config`
                // is that file and nothing else (`#1044`), so there is no base beneath it: the
                // edited text *is* the configuration, and proving the unedited file as the base
                // let every key the edit removed survive into the proof.
                let writes_overlay = cli.config.is_none()
                    && matches!(cli.profile.as_deref(), Some(name) if name != "default");
                let proved = Some(
                    prove_or_refuse(|| {
                        let (base, base_text, overlay) = if writes_overlay {
                            let base = config_target(&cli)?;
                            let text = config_text_or_empty(&base)?;
                            (Some(base), text, Some(edited.clone()))
                        } else {
                            (Some(path.clone()), edited.clone(), None)
                        };
                        let mut cfg = Config::load_with_text(
                            base.as_deref(),
                            cli.profile.as_deref(),
                            &base_text,
                            overlay.as_deref(),
                            &process_env,
                        )?;
                        // One rule on both arms (`#1045`): a `--route` (or `ECLIPSE_ROUTE`) this
                        // file cannot satisfy is a refusal, not a saved file. The overlay arm
                        // returned `Ok(cfg)` and saved the unresolvable pin.
                        cfg.pin_route(cli.route.as_deref(), &process_env)?;
                        Ok(cfg)
                    })
                    .map_err(|e| anyhow::anyhow!("{e}"))?,
                );
                let after = save_read_back(&path, &text, &edited, proved, || load_config(&cli))?;
                match after.setting(key) {
                    // `now the default` when the key has one this build stands behind, rather than
                    // `(not set)`: after `#276` an absent `provider.reasoning_effort` reads as
                    // `medium`, and a message quoting the empty file would be the one surface
                    // still calling that "nothing".
                    Some(s) => {
                        let now = match (s.value.is_none(), s.rendered_default()) {
                            (true, Some(default)) => format!("now the default: {default}"),
                            _ => format!("now {}", s.rendered()),
                        };
                        println!(
                            "{} {} ({now}), commented out in {}",
                            style.green("unset"),
                            key,
                            path.display()
                        );
                    }
                    None => println!("{} {} in {}", style.green("unset"), key, path.display()),
                }
            }
        },
        Some(Cmd::Compact { action }) => {
            let cfg = load_config(&cli)?;
            match action {
                CompactCmd::Verify {
                    session,
                    chars,
                    determinism,
                    json,
                } => compact_cli::verify(&cfg, session, *chars, *determinism, *json)?,
                CompactCmd::Compare {
                    session,
                    chars,
                    json,
                } => compact_cli::compare(&cfg, session, *chars, *json)?,
            }
        }
        Some(Cmd::Context { action }) => match action {
            ContextCmd::Handoff {
                session,
                chars,
                json,
            } => {
                let cfg = load_config(&cli)?;
                // What a request for this session would actually drop, using the same planner
                // the loop uses. With nothing over the budget, the whole thing is compiled —
                // which is the honest answer to "what would a handoff say".
                let window = compact_cli::window(&cfg, session, *chars)?;
                let dropped = &window.rows[window.dropped.clone()];
                let budget = window.budget;
                let handoff = eclipse_core::compact::compile(
                    dropped,
                    &eclipse_core::compact::Options {
                        // `#657`: the plan block is part of the document, so the harness that
                        // prints what a request would say has to render it too.
                        plan: window.plan.as_ref(),
                        ..eclipse_core::compact::Options::new(session, budget)
                    },
                );
                if *json {
                    println!(
                        "{json}",
                        json = serde_json::json!({
                            "session": session,
                            "messages_in_window": dropped.len(),
                            "messages_dropped": if window.drops { dropped.len() } else { 0 },
                            "handoff_chars": handoff.len(),
                            "budget_chars": budget,
                            "handoff": handoff,
                        })
                    );
                } else {
                    println!(
                        "# {} message(s) compiled to {} chars (budget {budget})",
                        dropped.len(),
                        handoff.len()
                    );
                    println!("{handoff}");
                }
            }
            ContextCmd::Show => {
                let cfg = load_config(&cli)?;
                let loaded = plugins::load(&cfg.plugins_dirs(&process_env), &cfg.plugins.enabled)
                    .with_mcp(plugins::McpSettings::from_config(&cfg))
                    .with_config_mcp(&cfg);
                let ctx = context_files::for_config(&cfg, &process_env, &loaded);
                println!("# profile: {}", cfg.profile_name());
                // `#244`: the blocks below are not files and have no budget of their own, so the
                // header says what put them there — otherwise `auto` looks like an accidental prompt.
                println!(
                    "# prompt blocks: {}",
                    cfg.agent.prompt_blocks.summary(&cfg.provider.model)
                );
                println!(
                    "# budget: {} chars across files, {} per file",
                    cfg.agent.context_files_budget_chars, cfg.agent.context_file_max_chars
                );
                println!(
                    "# skills index budget: {} chars",
                    cfg.skills.index_budget_chars
                );
                // What a request over the window does.
                // `#2438`: the window the route in force states (`provider.window_tokens`), else
                // `[context] window_tokens` for `[provider]` itself. Where nobody stated one for
                // this route the endpoint is asked — `context show` used to say "unknown" for a
                // model whose `/api/show` publishes 1,048,576, which was the bug this fixes.
                let stated = cfg.stated_window();
                let (window, source) = match stated {
                    Some(w) => (w, None),
                    None => match cfg.route_in_force() {
                        Some(route) => {
                            let model = cli.model.clone().unwrap_or_else(|| route.model.clone());
                            let seen = eclipse_core::provider::advertised_model(
                                &route.base_url,
                                route.api_key.as_deref(),
                                &model,
                                std::time::Duration::from_secs(2),
                            )
                            .await;
                            (
                                seen.window.unwrap_or(0),
                                Some((model, seen.window.is_some())),
                            )
                        }
                        None => (0, None),
                    },
                };
                let budget = if cfg.provider.context_budget_tokens > 0 {
                    cfg.provider.context_budget_tokens
                } else {
                    // `#2582`: the same rail the loop plans against — the reply the route is asked
                    // for comes out of the window before `compact_at` takes its share.
                    let reply = match cfg.route_in_force() {
                        Some(route) => route.max_tokens,
                        None => cfg.provider.max_tokens,
                    }
                    .map_or(0, |n| n as usize);
                    cfg.context.budget_reserving(window, reply)
                };
                // `#1304`: name what is in force, not what was typed. With a rail pinned,
                // `compact_at` is not the threshold and the window is not the axis — the two lines
                // said the opposite, and a person reading them concluded the tripwire had failed.
                // `#2438`: and say **where the number came from** — a stated window and one the
                // endpoint published are both "the window", and only one of them is a promise.
                let pinned = cfg.provider.context_budget_tokens;
                let origin = match (&source, stated) {
                    (_, Some(_)) => format!(
                        "stated for route `{}`",
                        cfg.route_pin.as_deref().unwrap_or("default")
                    ),
                    (Some((model, true)), None) => {
                        format!("advertised by the endpoint for `{model}`")
                    }
                    _ => "endpoint advertised none".to_string(),
                };
                println!(
                    "# window: {}",
                    match (window, cfg.context.compact_at > 0.0, pinned) {
                        (0, false, 0) => "compaction off (context.compact_at = 0)".to_string(),
                        (0, true, 0) => "unknown; set [context] window_tokens, or run a prompt to \
                                      ask the endpoint"
                            .to_string(),
                        (0, _, rail) => format!(
                            "unknown; `provider.context_budget_tokens = {rail}` times compaction \
                             and no percentage can be drawn from a window nobody stated"
                        ),
                        (w, _, 0) => format!(
                            "{w} ({origin}; {})",
                            if cfg.context.compact_at > 0.0 {
                                format!("compact_at {}", cfg.context.compact_at)
                            } else {
                                "compaction off".to_string()
                            }
                        ),
                        (w, _, _) => format!(
                            "{w} ({origin}; provider.context_budget_tokens is the rail \
                             — a mark on this window, not its axis)"
                        ),
                    }
                );
                // `#1315`: the budget can end the tail before the turn count does, so the line
                // names both — otherwise a short tail reads as a bug in the count.
                let tail_budget = cfg.context.tail_budget_for(window);
                // `#2688`: a count ceiling is a second rail on the same request, so a person
                // reading this line has to see it before it bites — a hard ceiling that fires
                // silently is the same class of surprise as a 413.
                if cfg.context.max_messages > 0 {
                    println!(
                        "# messages: at most {} per request (`context.max_messages`)",
                        cfg.context.max_messages
                    );
                }
                println!(
                    "# budget: {} (protect_last_n {} turns, {} verbatim at the tail)",
                    match (budget, pinned) {
                        (0, _) => "none: a request is never shortened".to_string(),
                        (b, 0) => format!("{b} estimated tokens"),
                        (b, _) if window > 0 => format!(
                            "{b} estimated tokens from provider.context_budget_tokens — compacts \
                             at {:.0}% of the window; context.compact_at {} is not in force",
                            b as f64 / window as f64 * 100.0,
                            cfg.context.compact_at
                        ),
                        (b, _) => format!(
                            "{b} estimated tokens from provider.context_budget_tokens; \
                             context.compact_at {} is not in force",
                            cfg.context.compact_at
                        ),
                    },
                    cfg.context.protect_last_n.max(1),
                    match tail_budget {
                        0 => "no token budget".to_string(),
                        n => format!("at most {n} tokens"),
                    }
                );
                // `#2594`: the handoff's own budget, beside the rail it is paid out of — the
                // judgement section is a quarter of it (`compile`, compact.rs), and the runtime
                // caps it at a quarter of the rail so a handoff cannot compete with the protected
                // tail for the same window.
                let handoff = match budget {
                    0 => cfg.context.handoff_chars,
                    b => cfg.context.handoff_chars.min(b).max(200),
                };
                println!(
                    "# handoff: {handoff} chars at most, of which the judgement section may spend \
                     {} — `[context] handoff_chars = {}`",
                    handoff / 4,
                    cfg.context.handoff_chars
                );
                // `#2686`: what one picture costs this lane — the pin, the learned price for the
                // `endpoint|model` in force, or the flat cold start. A number a person cannot read
                // is a number nobody checks, and the flat 900 is precisely the claim a llama.cpp
                // lane with an mmproj projector falsifies.
                println!("# picture: {}", picture_price_line(&cfg, &process_env));
                // `#2714`: the tool schemas are the largest thing in a fresh request — larger than
                // the whole system prompt — so the total is named here beside the other budgets.
                // What each tool costs is a column of `tools list`; this is the number a person
                // deciding whether to defer anything is actually weighing.
                println!("# tool schemas: {}", tool_schemas_total(&cfg));
                // `#2593`: the pass goes where `[provider] judge` names, else `aux`, else the
                // route the run starts on — this line named `aux` and told a config with
                // `judge = "ovms"` and no `aux` that the call went to the primary route.
                println!(
                    "# judgement: {}",
                    match cfg.context.judge {
                        false => "off: the compiled handoff is the whole note, no provider request"
                            .to_string(),
                        true => format!(
                            "on: one bounded call per dropped range to {}, {}s timeout, \
                             accepted only if every name in it appears in the digest",
                            judge_route_label(
                                cfg.provider.judge.as_deref(),
                                cfg.provider.aux.as_deref(),
                            ),
                            cfg.context.judge_timeout_secs
                        ),
                    }
                );
                // With a session named (`-s <id>`), what the next request would keep.
                if let Some(id) = cli.session.as_deref() {
                    match windows_for(&cfg, &ctx, &loaded.prompts(), id, budget) {
                        Ok(readout) => {
                            println!("# session {id}: {}", readout.line);
                            // `#2610`: how full is not the question that costs turns — which
                            // part is full is, because each has a different fix.
                            for part in readout.breakdown() {
                                println!("#   {part}");
                            }
                        }
                        Err(why) => println!("# session {id}: {why}"),
                    }
                }
                if ctx.is_empty() {
                    println!("  (no context files or skills: nothing to inject)");
                }
                let mut seen = 0usize;
                for layer in ctx.layers() {
                    seen += 1;
                    let cut = if layer.truncated() {
                        format!(", truncated from {}", layer.original_chars)
                    } else {
                        String::new()
                    };
                    println!(
                        "{seen}. {} — {} chars, {} bytes{cut} — {}",
                        layer.name,
                        layer.chars,
                        layer.body.len(),
                        layer.path.display()
                    );
                }
                if let Some(index) = &ctx.skills {
                    println!(
                        "{}. skills index — {} chars, {} bytes — {} skill(s)",
                        seen + 1,
                        index.chars,
                        index.body.len(),
                        index.names.len()
                    );
                }
                println!("# total: {} chars in {} file(s)", ctx.total_chars(), seen);
                for note in ctx.notes.iter().chain(&ctx.skill_notes) {
                    println!("# {note}");
                }
                println!();
                // `#867`: the run passes the plugins' fragments, so "what gets injected" has to
                // pass them too — it never showed an enabled plugin's prompt text.
                println!(
                    "{}",
                    context_files::assemble(&cfg.agent.system_prompt, &ctx, &loaded.prompts())
                );
            }
        },
        Some(Cmd::Memory { action }) => {
            let cfg = load_config(&cli)?;
            let dir = cfg.memory_dir(&process_env).ok_or_else(|| {
                anyhow::anyhow!("cannot determine the memory directory: HOME is not set")
            })?;
            let path = dir.join(&cfg.user.memory_file);
            let memory = eclipse_core::memory::Memory::new(&path, cfg.user.memory_budget_chars);
            match action {
                MemoryCmd::List => {
                    let entries = memory.read()?;
                    let shown = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                    if entries.is_empty() {
                        println!(
                            "{}: empty (budget {} chars)",
                            shown.display(),
                            memory.budget()
                        );
                    } else {
                        println!(
                            "{}: {} entries, {} of {} chars",
                            shown.display(),
                            entries.len(),
                            memory.size()?,
                            memory.budget()
                        );
                        for (i, entry) in entries.iter().enumerate() {
                            println!("{}. {entry}", i + 1);
                        }
                    }
                }
                MemoryCmd::Edit => {
                    let editor = std::env::var("EDITOR")
                        .or_else(|_| std::env::var("VISUAL"))
                        .unwrap_or_else(|_| "vi".into());
                    if !path.exists() {
                        std::fs::write(&path, "")
                            .with_context(|| format!("creating {}", path.display()))?;
                    }
                    let status = std::process::Command::new(&editor).arg(&path).status();
                    match status {
                        Ok(s) if s.success() => {}
                        Ok(s) => bail!("{editor} exited with {s}"),
                        Err(e) => bail!("could not run {editor}: {e}"),
                    }
                    let size = memory.size()?;
                    if memory.budget() > 0 && size > memory.budget() {
                        eprintln!(
                            "note: {} is {size} chars, over its {} char budget; the agent sees \
                             it anyway, but the memory tool will refuse to add more",
                            path.display(),
                            memory.budget()
                        );
                    }
                }
                MemoryCmd::Prune => {
                    let entries = memory.read()?;
                    let budget = memory.budget();
                    if budget == 0 {
                        println!("no budget set (user.memory_budget_chars = 0): nothing to prune");
                    } else {
                        // Newest last: keep from the end until the budget is spent, so what
                        // goes is the oldest — a memory written last is the one in use.
                        let mut kept: Vec<String> = Vec::new();
                        let mut used = 0usize;
                        for entry in entries.iter().rev() {
                            let cost = entry.chars().count() + 2;
                            if used + cost > budget && !kept.is_empty() {
                                break;
                            }
                            used += cost;
                            kept.push(entry.clone());
                        }
                        kept.reverse();
                        let dropped = entries.len() - kept.len();
                        if dropped == 0 {
                            println!(
                                "{} fits its {budget} char budget: nothing to prune",
                                path.display()
                            );
                        } else {
                            memory.replace(kept.clone())?;
                            println!(
                                "pruned {dropped} {}; {} left, {used} of {budget} chars",
                                // `#3060`: `1 entr(y/ies)` was the last `(y/ies)` suffix left.
                                if dropped == 1 { "entry" } else { "entries" },
                                kept.len()
                            );
                            for entry in &entries[..dropped] {
                                println!("  - {}", entry.lines().next().unwrap_or(""));
                            }
                        }
                    }
                }
            }
        }
        Some(Cmd::Flares { action }) => {
            let cfg = load_config(&cli)?;
            let store = SessionStore::new(cfg.sessions_dir(&process_env)?);
            match action {
                FlaresCmd::Run {
                    task,
                    count,
                    dry_run,
                    write,
                    merge,
                } => {
                    let text = task.join(" ");
                    if text.trim().is_empty() {
                        bail!("a flare run needs a task to split");
                    }
                    let merge = match merge.as_deref() {
                        None => "concat".to_string(),
                        Some(m) => match eclipse_core::flares::Merge::parse(m) {
                            Some(parsed) => match parsed {
                                eclipse_core::flares::Merge::Concat => "concat".to_string(),
                                eclipse_core::flares::Merge::Lead => "lead".to_string(),
                            },
                            None => bail!("`--merge` is `concat` or `lead`, not `{m}`"),
                        },
                    };
                    let n = count.unwrap_or(cfg.flares.count).max(1);
                    // The split is one ordinary turn on the main route. `--dry-run` asks for the
                    // split and nothing else, so the ledger gains no run: the run is what the
                    // model's `flares` call starts, and a dry run makes no call.
                    let prompt = match (*dry_run, *write) {
                        (true, false) => format!(
                            "Split this task into exactly {n} disjoint jobs for independent \
                             read-only agents. Each job must stand alone: it is given to an agent \
                             that sees nothing else. Print the split as a numbered list of {} \
                             one-paragraph jobs and do not call any tool.\n\nTask: {text}",
                            n
                        ),
                        (true, true) => format!(
                            "Split this task into exactly {n} disjoint write-capable jobs for \
                             independent agents, each in its own isolated git worktree branch. \
                             Disjoint means no two agents edit the same file. Each job must stand \
                             alone: it is given to an agent that sees nothing else. Print the \
                             split as a numbered list of {} one-paragraph jobs and do not call \
                             any tool.\n\nTask: {text}",
                            n
                        ),
                        (false, false) => format!(
                            "This is a flare run. Split the task below into exactly {n} disjoint \
                             jobs that can be read in parallel — disjoint means no two agents read \
                             the same thing and no job depends on another's answer — then call the \
                             `flares` tool with them (merge = \"{merge}\") and report what came \
                             back. Name every job; never pass a count.\n\nTask: {text}"
                        ),
                        (false, true) => format!(
                            "This is a write-capable flare run. Split the task below into exactly \
                             {n} disjoint jobs whose edits touch disjoint files — no two agents \
                             may edit the same file — then call the `flares` tool with \
                             write = true and merge = \"{merge}\" so each agent runs in its own \
                             isolated git worktree branch and the disjoint branches merge back \
                             once at the end. Name every job; never pass a count.\n\nTask: {text}"
                        ),
                    };
                    let agent = Agent::from_config(&cfg)?;
                    if let Some(model) = cli.model.clone() {
                        agent.set_model(Some(model))?;
                    }
                    warn_about_plugins(&agent);
                    warn_about_skills(&agent);
                    // A dry run prunes nothing: `startup_auto_prune` deletes stored sessions, and
                    // "dispatch nothing" is what `--dry-run` says it does (#592).
                    if !*dry_run {
                        // The session the run was told to use is protected from the sweep, which is
                        // what every other front already passes here; `None` left `flares run -s
                        // <id>` able to prune the very conversation it was about to write to
                        // (`#1554`).
                        startup_sweep_locks(&cfg);
                        startup_auto_prune(&cfg, cli.session.as_deref());
                    }
                    // "Call no tool" in the prompt is a request, not a rule — a model that decided
                    // to write a file anyway was fully tooled. A dry run gets a gate that cannot be
                    // talked past, so such a call waits instead of happening (#592).
                    let gate = if *dry_run {
                        Gate::Nobody
                    } else if allow_all(cli.yes, &cfg) {
                        Gate::Everything
                    } else {
                        Gate::Terminal(
                            SessionAllows::new(),
                            AlwaysAllows::from_entries(cfg.tools.always_allow.clone())
                                .with_config_path_opt(
                                    cfg.where_am_i(&process_env, cli.config.as_deref())
                                        .write_target(&process_env),
                                ),
                        )
                    };
                    run_prompt(
                        &agent,
                        &cfg,
                        cli.session.as_deref(),
                        &prompt,
                        TurnSpec {
                            gate,
                            shape: None,
                            turn: Turn::Ask { title: false },
                            task: None,
                        },
                    )
                    .await?;
                }
                FlaresCmd::List { limit } => {
                    let runs = store.flare_runs(*limit)?;
                    if runs.is_empty() {
                        println!("no flare runs yet — `eclipse flares run \"…\"` starts one");
                    }
                    for run in runs {
                        let state = match run.state.as_str() {
                            "done" => style.green(&run.state),
                            "failed" | "cancelled" => style.amber(&run.state),
                            _ => style.dim(&run.state),
                        };
                        let age = eclipse_core::session::ago_words(run.started_ms);
                        let cost = format!(
                            "{} iteration{}, {} prompt / {} completion tokens",
                            run.iterations,
                            if run.iterations == 1 { "" } else { "s" },
                            count_tokens(run.prompt_tokens),
                            count_tokens(run.completion_tokens),
                        );
                        // A run still going says so in words, because its numbers are so far a
                        // partial sum and reading them as the total would be wrong.
                        let open = if run.finished() { "" } else { "  (running)" };
                        println!(
                            "{}  {}  {}  {} job{} on {}  {cost}{open}",
                            run.id,
                            state,
                            age,
                            run.jobs,
                            if run.jobs == 1 { "" } else { "s" },
                            run.routes.join(", "),
                        );
                    }
                }
                FlaresCmd::Show { run } => {
                    let Some((row, jobs)) = store.flare_run(run)? else {
                        bail!("no flare run `{run}`");
                    };
                    println!("{}  {}", row.id, row.state);
                    println!("task: {}", row.task);
                    println!("routes: {}", row.routes.join(", "));
                    if let Some(parent) = &row.parent {
                        println!("led from: {parent}");
                    }
                    println!(
                        "cost: {} iteration{}, {} prompt / {} completion tokens",
                        row.iterations,
                        if row.iterations == 1 { "" } else { "s" },
                        count_tokens(row.prompt_tokens),
                        count_tokens(row.completion_tokens),
                    );
                    for job in jobs {
                        println!(
                            "  {}. {} on {} \u{b7} {}{}",
                            job.n,
                            job.state,
                            job.route,
                            job.session_id.as_deref().unwrap_or("-"),
                            match (&job.why, job.iterations) {
                                (Some(why), _) => format!(" \u{b7} {why}"),
                                (None, 0) => String::new(),
                                (None, n) => format!(
                                    " \u{b7} {n} iteration{}, {} prompt / {} completion tokens",
                                    if n == 1 { "" } else { "s" },
                                    count_tokens(job.prompt_tokens),
                                    count_tokens(job.completion_tokens),
                                ),
                            }
                        );
                    }
                    println!();
                    println!(
                        "`eclipse sessions show <id>` opens a flare's transcript; \
                         `eclipse flares cancel {}` asks the run to stop",
                        row.id
                    );
                }
                FlaresCmd::Cancel { run } => match store.cancel_flare_run(run)? {
                    CancelRun::Requested => println!(
                        "cancelled {run}: queued flares are dropped, running ones stop at their \
                         next boundary"
                    ),
                    // `#1216`: a finished run is not a missing one.
                    CancelRun::Settled => bail!(
                        "flare run {run:?} has already finished — `eclipse flares list` says how \
                         it ended"
                    ),
                    CancelRun::Unknown => bail!("no flare run `{run}`"),
                },
            }
        }
        Some(Cmd::Sessions { action }) => {
            let cfg = load_config(&cli)?;
            let store = SessionStore::new(cfg.sessions_dir(&process_env)?)
                // `#1396`: `delete` and `prune` take a session's pictures with them, and the
                // store has to be told where those live.
                .with_attachments_root(cfg.attachments_dir(&process_env));
            match action {
                SessionsCmd::List {
                    archived,
                    tag,
                    workspace,
                } => {
                    // `--archived` is the same listing with the filed-away rows back in it, marked:
                    // a second method would be a second ordering rule (`#240`). `#1494`: a lane's
                    // conversation is one of these rows, badged rather than filtered out.
                    let list = if *archived {
                        store.list_all_with_archived()?
                    } else {
                        store.list_all()?
                    };
                    // `#2994`: the project filter. Only an explicit `--workspace` filters: the bare
                    // listing has always shown every session in the store, and a listing that
                    // quietly hid another project's rows would be a listing that lies about what
                    // is on disk. `--workspace <path>` asks for one project's history, and a row
                    // with no recorded workspace matches every one of them.
                    let want = match workspace.as_deref() {
                        Some("any") | None => None,
                        Some(other) => Some(other.to_string()),
                    };
                    let list: Vec<_> = match want.as_deref() {
                        Some(w) => list.into_iter().filter(|s| s.in_workspace(w)).collect(),
                        None => list,
                    };
                    // `#3016`: `--tag` filters the same listing rather than asking the store for a
                    // second one — the order stays the one ordering rule, and a tag nobody carries
                    // names itself as empty rather than printing a listing nobody asked for.
                    let tags = store.all_session_tags().unwrap_or_default();
                    let list: Vec<_> = match tag.as_deref() {
                        Some(want) => list
                            .into_iter()
                            .filter(|s| {
                                tags.get(&s.id).is_some_and(|t| t.iter().any(|t| t == want))
                            })
                            .collect(),
                        None => list,
                    };
                    if list.is_empty() {
                        match (tag.as_deref(), &want) {
                            (Some(want), _) => {
                                println!("no sessions tagged `{want}` in {}", store.dir().display())
                            }
                            (None, Some(w)) => println!(
                                "no sessions in workspace `{w}` in {}",
                                store.dir().display()
                            ),
                            (None, None) => println!("no sessions in {}", store.dir().display()),
                        }
                    }
                    for s in list {
                        // A child is listed, and says whose it is: it is not a conversation. Neither
                        // is a lane's row a person's own, and it says so in the same bracket
                        // (`#1494`) — the badge the dashboard and the picker draw.
                        let origin = if let Some(o) = s.subagent() {
                            format!(
                                "{} ",
                                style.amber(&format!(
                                    "[subagent of {} \u{b7} {}]",
                                    o.parent, o.route
                                ))
                            )
                        } else if let Some(name) = s.bot() {
                            format!("{} ", style.amber(&format!("[bot \u{b7} {name}]")))
                        } else {
                            String::new()
                        };
                        // Pinned sessions come first and say so, so the order is explained
                        // rather than looking like a bug in the timestamps.
                        let pin = if s.pinned {
                            style.amber("\u{2605} ")
                        } else {
                            "  ".to_string()
                        };
                        // And an archived row says so in a word rather than a mark: `\u{2298}` is
                        // how the transcript marks a declined tool call, and one glyph is not two
                        // meanings on one surface. It is here only because `--archived` asked for
                        // it, and the next `sessions list` will not have it.
                        let archive = if s.archived {
                            style.dim("archived  ")
                        } else {
                            String::new()
                        };
                        // `#2701`: how the newest turn ended, when it is news — the same word the
                        // dashboard's sidebar and the app's rail draw. An answered turn prints
                        // nothing, so a listing of healthy sessions reads exactly as before.
                        let verdict = match s.verdict.as_ref() {
                            Some(v) if v.kind.is_news() => {
                                format!("{} ", style.amber(&format!("[{}]", v.kind.as_str())))
                            }
                            _ => String::new(),
                        };
                        // `#3016`: the tags come last, where a row already carries badges, and only
                        // when there are some — a listing of untagged sessions is the listing it
                        // always was.
                        let tagged = match tags.get(&s.id) {
                            Some(names) if !names.is_empty() => format!(
                                "  {}",
                                style.dim(
                                    &names
                                        .iter()
                                        .map(|t| format!("#{t}"))
                                        .collect::<Vec<_>>()
                                        .join(" ")
                                )
                            ),
                            _ => String::new(),
                        };
                        // `#2994`: the project the session ran in, drawn as its last path segment —
                        // a whole root is longer than a rail row can carry, and the tail is the
                        // part that names it. Absent for a row with no recorded workspace (`-`
                        // would read as "none", which is not what NULL means: it means *every*).
                        let workspace = match s.workspace.as_deref() {
                            Some(w) => {
                                let tail = w.trim_end_matches('/').rsplit('/').next().unwrap_or(w);
                                format!("  {}", style.dim(&format!("[{tail}]")))
                            }
                            None => String::new(),
                        };
                        println!(
                            "{pin}{}  {}  {:>3} msgs  {archive}{verdict}{origin}{}{workspace}{tagged}",
                            style.cyan(&s.id),
                            style.dim(&format_utc(s.updated_ms)),
                            s.messages,
                            sanitize(s.label(), false)
                        );
                    }
                }
                SessionsCmd::Tag { id, tag, remove } => {
                    if *remove {
                        // `#3016`: taking off a tag the session does not carry is not an error —
                        // "not there" after "take it off" is what was asked for — but the message
                        // says which of the two happened, because a silent success reads as a
                        // failed write.
                        let gone = store.remove_tag(id, tag)?;
                        if gone {
                            println!("{} `{}` from {id}", style.green("removed"), tag);
                        } else {
                            println!("{id} does not carry `{tag}`");
                        }
                    } else {
                        store.add_tag(id, tag)?;
                        println!("{} `{}` on {id}", style.green("tagged"), tag.trim());
                    }
                }
                SessionsCmd::Tags => {
                    let names = store.all_tag_names()?;
                    if names.is_empty() {
                        println!("no session is tagged");
                    }
                    let counts = store.all_session_tags().unwrap_or_default();
                    for name in names {
                        let n = counts
                            .values()
                            .filter(|tags| tags.iter().any(|t| t == &name))
                            .count();
                        println!(
                            "{}  {}",
                            style.cyan(&name),
                            style.dim(&format!("{n} session{}", if n == 1 { "" } else { "s" }))
                        );
                    }
                }
                SessionsCmd::Delete { id } => {
                    store.delete(id)?;
                    // `#499`: the pictures kept for it go too — an original nobody can reach from a
                    // session that no longer exists is just disk.
                    if let Some(dir) = cfg.attachments_dir(&process_env) {
                        let _ = eclipse_core::attachments::Store::new(
                            dir,
                            cfg.attachments.max_total_bytes,
                        )
                        .forget(id);
                    }
                    println!("{} session {id}", style.green("deleted"));
                }
                SessionsCmd::Prune {
                    keep_days,
                    keep_count,
                    archived,
                    force,
                } => {
                    let days = keep_days.unwrap_or(cfg.sessions.retention_keep_days);
                    let count = keep_count.unwrap_or(cfg.sessions.retention_keep_count);
                    if days == 0 && count == 0 {
                        bail!(
                            "nothing to prune: pass --keep-days and/or --keep-count, or set \
                             sessions.retention_keep_days / retention_keep_count in the config"
                        );
                    }
                    let plan = store.prune_candidates(days, count, now_ms(), *archived)?;
                    if plan.candidates.len() > PRUNE_CONFIRM_ABOVE && !*force {
                        bail!(
                            "{} sessions would be deleted; nothing was removed \
                             (re-run with --force to confirm)",
                            plan.candidates.len()
                        );
                    }
                    let mut removed = 0;
                    for id in &plan.candidates {
                        match store.delete(id) {
                            Ok(()) => removed += 1,
                            Err(e) => eprintln!("{} {id}: {e}", style.yellow("skipped")),
                        }
                    }
                    println!(
                        "{} {removed} {}",
                        style.green("pruned"),
                        if removed == 1 { "session" } else { "sessions" }
                    );
                    if plan.pinned_kept > 0 {
                        println!(
                            "{} pinned {} out of reach (unpin to let a prune take one)",
                            plan.pinned_kept,
                            if plan.pinned_kept == 1 {
                                "session was"
                            } else {
                                "sessions were"
                            }
                        );
                    }
                    // Archived rows are kept by default, and the sentence names the flag that
                    // would have taken them — a count with no way to act on it is noise (`#240`).
                    if plan.archived_kept > 0 {
                        println!(
                            "{} archived {} left alone (pass --archived to let a prune \
                             take them)",
                            plan.archived_kept,
                            if plan.archived_kept == 1 {
                                "session was"
                            } else {
                                "sessions were"
                            }
                        );
                    }
                }
                SessionsCmd::Rename { id, title } => {
                    store.rename(id, title)?;
                    println!("{} session {id}", style.green("renamed"));
                }
                SessionsCmd::Pin { id } => {
                    store.set_pinned(id, true)?;
                    println!(
                        "{} session {id} (first in every listing, and no prune will take it)",
                        style.green("pinned")
                    );
                }
                SessionsCmd::Unpin { id } => {
                    store.set_pinned(id, false)?;
                    println!("{} session {id}", style.green("unpinned"));
                }
                SessionsCmd::Archive { id } => {
                    store.set_archived(id, true)?;
                    println!(
                        "{} session {id} (out of `sessions list`, still in `sessions search`)",
                        style.green("archived")
                    );
                }
                SessionsCmd::Unarchive { id } => {
                    store.set_archived(id, false)?;
                    println!(
                        "{} session {id} (back in the list, and a prune may take it again)",
                        style.green("unarchived")
                    );
                }
                SessionsCmd::Export {
                    id,
                    format,
                    force,
                    path,
                } => {
                    let kind = match format {
                        ExportKind::Json => ExportFormat::Json,
                        ExportKind::Markdown => ExportFormat::Markdown,
                    };
                    let text = store.export(id, kind)?;
                    write_export(path, &text, *force)?;
                    println!("{} {}", style.green("exported to"), path.display());
                }
                SessionsCmd::Search { query, limit } => {
                    let q = query.join(" ");
                    let hits = store.search(&q, *limit)?;
                    if hits.is_empty() {
                        println!("no session mentions `{q}`");
                    }
                    for hit in hits {
                        println!(
                            "{}  {}  {:>9}  {}",
                            style.cyan(&hit.session_id),
                            style.dim(&format_utc(hit.at_ms)),
                            hit.role,
                            sanitize(&hit.snippet, false)
                        );
                    }
                }
                SessionsCmd::Show { id, last } => {
                    let mut messages = store.load(id)?;
                    // `--last` is for the moment before switching into a session: enough to
                    // recognise it, not a transcript to read in a terminal.
                    if let Some(n) = last {
                        let keep = (*n).max(1);
                        if messages.len() > keep {
                            let skipped = messages.len() - keep;
                            messages = messages.split_off(skipped);
                            eprintln!(
                                "{}",
                                style.dim(&format!(
                                    "…{skipped} earlier messages not shown (--last {keep})"
                                ))
                            );
                        }
                    }
                    for m in messages {
                        let who = match m.role {
                            Role::User => style.cyan("user"),
                            Role::Assistant => style.green("assistant"),
                            Role::Tool => style.yellow("tool"),
                            Role::System => style.dim("system"),
                        };
                        for c in &m.tool_calls {
                            println!(
                                "{who}: [call {}({})]",
                                sanitize(&c.function.name, false),
                                sanitize(&c.function.arguments, false)
                            );
                        }
                        if let Some(t) = &m.content {
                            println!("{who}: {}", sanitize(t, true));
                        }
                    }
                    match store.memory(id) {
                        Ok(None) => {}
                        Ok(Some(m)) if m.validate().is_ok() => {
                            if let Some(h) = m.usable_handoff() {
                                let model = match &h.judgement {
                                    Some(j) => format!(
                                        ", plus {} judgement bullet(s) from {}",
                                        j.text.lines().count(),
                                        sanitize(&j.model, false)
                                    ),
                                    None => String::new(),
                                };
                                println!(
                                    "\n{}",
                                    style.dim(&format!(
                                        "compiled handoff (deterministic compile; stands in for \
                                         {} turn(s), {} message(s); built by compact {}{model}; \
                                         saved {}):",
                                        h.covered_turns,
                                        h.covered_messages,
                                        h.version,
                                        format_utc(h.generated_at_ms)
                                    ))
                                );
                                println!("{}", sanitize(&h.text, true));
                            }
                        }
                        Ok(Some(_)) | Err(_) => eprintln!(
                            "{} memory file for session {id} is invalid and is ignored",
                            style.yellow("warning:")
                        ),
                    }
                }
            }
        }
        Some(Cmd::Notices { ack, json }) => {
            let cfg = load_config(&cli)?;
            let store = SessionStore::new(cfg.sessions_dir(&process_env)?);
            // `--ack` is a write and answers with the feed as it now stands, so one command both
            // reads and acknowledges; `--json` keeps the same rule the other verbs follow.
            match ack.as_deref() {
                Some("all") => {
                    store.ack_all_notices()?;
                }
                Some(id) => {
                    // A miss is a stale view, not a failure: the feed below says what is there.
                    if !store.ack_notice(id)? {
                        eprintln!("{} {}", style.yellow("warning:"), NOTICES_MISS);
                    }
                }
                None => {}
            }
            let feed = store.notices()?;
            if *json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "unread": eclipse_core::notice::unread(&feed),
                        "notices": feed,
                    }))?
                );
            } else if feed.is_empty() {
                println!("{}", style.dim("no notices"));
            } else {
                // One row per notice: severity, when, the headline, and where it points. Unread
                // rows say so — that is the whole reason for reading a feed of this kind in a
                // terminal.
                for notice in &feed {
                    let mark = match notice.severity {
                        eclipse_core::notice::Severity::Bad => style.red("bad "),
                        eclipse_core::notice::Severity::Warn => style.amber("warn"),
                        eclipse_core::notice::Severity::Info => style.dim("info"),
                    };
                    let unread = if notice.wants_attention() {
                        style.amber(" \u{25cf} ")
                    } else {
                        "   ".to_string()
                    };
                    let place = notice
                        .link
                        .as_ref()
                        .map(|l| {
                            format!(
                                "  {} {}",
                                style.dim(l.kind_str()),
                                sanitize(l.target(), false)
                            )
                        })
                        .unwrap_or_default();
                    println!(
                        "{mark} {}{unread}{}{}",
                        style.dim(&format_utc(notice.at_ms)),
                        sanitize(&notice.headline(), false),
                        place,
                    );
                    if !notice.body.is_empty() {
                        println!(
                            "{}",
                            style.dim(&format!("       {}", sanitize(&notice.body, false)))
                        );
                    }
                }
                let unread = eclipse_core::notice::unread(&feed);
                if unread > 0 {
                    println!(
                        "{} {unread} unread — `eclipse notices --ack all` clears them",
                        style.dim("·")
                    );
                }
            }
        }
        Some(Cmd::Approve {
            session,
            all,
            index,
            deny,
            list,
            no_resume,
        }) => {
            let cfg = load_config(&cli)?;
            let store = SessionStore::new(cfg.sessions_dir(&process_env)?);
            if !store.exists(session) {
                bail!("no session `{session}`");
            }
            let waiting = eclipse_core::approvals::waiting(&store, session)?;
            let asked = *all || !index.is_empty();
            let out = Style::for_stdout().with_color_pref(cfg.cli.color);
            // `--list`, or a bare `approve <session>`, is the question "what is waiting?" and
            // changes nothing: resolving calls by accident is the one failure mode this command
            // must not have.
            if *list || !asked {
                if waiting.is_empty() {
                    println!("{}", out.dim(&format!("nothing is waiting in {session}")));
                }
                for (n, row) in waiting.iter().enumerate() {
                    // Both fields come from the model's own arguments, so they are escaped the same
                    // way the approval prompt escapes them (`#588`): a `\r`, an ANSI sequence or a
                    // newline in a summary could otherwise make row 2 read as part of row 1, or a
                    // dangerous call as a harmless one, in the listing someone reads just before
                    // typing `--all`.
                    println!(
                        "{:>2}. {}  {}",
                        n + 1,
                        out.bold(&sanitize(&row.call.tool, false)),
                        sanitize(&row.call.summary, false)
                    );
                }
                return Ok(());
            }
            let decision = match deny {
                Some(reason) => eclipse_core::approvals::Decision::Deny(reason.clone()),
                None => eclipse_core::approvals::Decision::Allow,
            };
            let answered = if *all {
                eclipse_core::approvals::answer_all(&store, session, &decision)?
            } else {
                // Every index is checked before any is written, so `--index 1,9` cannot leave the
                // first one approved and the run in a state nobody asked for.
                answer_indexes(&store, session, &waiting, index, &decision)?
            };
            // Resuming when nothing was waiting would ask the model a question nobody asked: the
            // transcript is already answered, so there is no turn to continue. Say the one thing
            // that is true rather than "answered 0 call(s)" and a second line about nothing.
            if answered == 0 {
                println!("{}", out.dim("nothing was waiting"));
                return Ok(());
            }
            println!(
                "{} {answered} call(s) {}",
                out.dim("answered:"),
                match decision {
                    eclipse_core::approvals::Decision::Allow => "approved",
                    _ => "denied",
                }
            );
            if *no_resume {
                return Ok(());
            }
            // Pick the run back up from the stored transcript: the calls just answered are
            // dispatched for real, their results join the transcript, and the model continues.
            let agent = Agent::from_config(&cfg)?;
            if let Some(model) = cli.model.clone() {
                agent.set_model(Some(model))?;
            }
            let err_style = Style::for_stderr().with_color_pref(cfg.cli.color);
            // Markdown is for a person reading; `eclipse approve … | …` was getting ANSI escapes on
            // stdout because this printer was built from stderr's style (#591). The markdown
            // decision is still stdout's, but the printer's own rows go to stderr, so their styling
            // keys off stderr — the same split `run_prompt` makes (`#2070`).
            let printer = EventPrinter::new(err_style)
                .with_markdown(markdown_on(cfg.cli.markdown, out))
                .with_tool_display(cfg.cli.tool_display);
            let sink = |e: AgentEvent| printer.handle(&e);
            let cancel = Cancel::new();
            let watcher = watch_for_interrupt(cancel.clone());
            // A resumed turn can hit a gate of its own. `--yes` (or `approval = "auto"`) answered
            // every gate in advance, and this was the one place that still blocked on one; without
            // it, a person at a terminal is asked as usual (#591).
            let approver: Box<dyn Approver> = if allow_all(cli.yes, &cfg) {
                Box::new(AllowAll)
            } else {
                Box::new(
                    TtyApprover::new(err_style, SessionAllows::new())
                        .with_always(
                            AlwaysAllows::from_entries(cfg.tools.always_allow.clone())
                                .with_config_path_opt(
                                    cfg.where_am_i(&process_env, cli.config.as_deref())
                                        .write_target(&process_env),
                                ),
                        )
                        .with_cancel(cancel.clone()),
                )
            };
            let opts = eclipse_core::runtime::RunOptions {
                resume: true,
                ..Default::default()
            };
            let result = agent
                .run_cancellable_with(Some(session), "", approver.as_ref(), &sink, &cancel, &opts)
                .await;
            watcher.abort();
            printer.finish();
            match result {
                Ok(_) => {}
                Err(Error::Cancelled) => {
                    eprintln!("{}", err_style.dim("[cancelled]"));
                    std::process::exit(130);
                }
                // Still waiting: either a call nobody answered, or one the resumed turn asked
                // afresh. The hint names the command, which is this one.
                Err(Error::AwaitingApproval(more)) => {
                    eprintln!("{}", err_style.yellow(&more.hint()));
                    std::process::exit(3);
                }
                Err(e) => return Err(e.into()),
            }
        }
        Some(Cmd::Run {
            prompt,
            session,
            max_iterations,
            timeout,
            cassette,
            replay_cassette,
            approvals_out,
            schema,
            task,
        }) => {
            let text = if prompt.len() == 1 && prompt[0] == "-" {
                let mut s = String::new();
                std::io::stdin().read_to_string(&mut s)?;
                s
            } else {
                prompt.join(" ")
            };
            if text.trim().is_empty() {
                bail!("empty prompt");
            }
            // `eclipse run` has nobody at the keyboard, so a `!command` here would be "run what
            // the caller typed" — remote execution with a friendlier name. Refused, not quietly
            // demoted to a prompt: the person who typed it meant a command, and the answer has to
            // tell them why it did not happen.
            if let bang::Line::Bang(_) = bang::parse(&text) {
                bail!(
                    "{}",
                    bang::refusal(bang::Surface::Run).expect("a run has no keyboard")
                );
            }
            // `/bg` is a composer's verb: it returns to a prompt, and it writes into a registry
            // this process does not keep. Sending it to the model as prose would be a silent
            // "no", which is the one answer nobody can act on.
            if eclipse_core::tasks::bg_prompt(&text).is_some() {
                bail!("{}", eclipse_core::tasks::bg_refusal("`eclipse run`"));
            }
            if *max_iterations == Some(0) {
                bail!("--max-iterations must be at least 1: a run allowed no request is not a run");
            }
            let cfg = load_config(&cli)?;
            // `--yes` is one way to say "approvals are automatic"; `[cli] approval = "auto"` is the
            // same decision written down. Either one made this flag do nothing at all — no gate, so
            // nothing waits, so no file and exit 0, where the flag's own help says exit 3. A clap
            // `conflicts_with` would only catch the flag, and (a global arg against a subcommand
            // one) does not bind anyway, so the pair is refused here, where both spellings meet.
            if approvals_out.is_some() && allow_all(cli.yes, &cfg) {
                bail!(
                    "--approvals-out records the calls that wait for an answer, and nothing waits \
                     while approvals are automatic ([cli] approval = \"auto\", or --yes). Use \
                     `[cli] approval = \"ask\"` for the run that parks, or drop the flag"
                );
            }
            let update_check = start_update(&cfg);
            if let Some(line) = update_check.notice.as_deref() {
                eprintln!(
                    "{}",
                    Style::for_stderr().with_color_pref(cfg.cli.color).dim(line)
                );
            }
            let state = cfg.state_dir(&process_env)?;
            // A background run's wiring: the registry entry it keeps up to date, and the handle a
            // signal cancels the turn with. The id came from `/bg`, which printed it before this
            // process existed.
            let task_run = match task.as_deref() {
                Some(id) => Some(bg::TaskRun::begin(&state, id, &text)?),
                None => None,
            };
            let agent = failed_task(&task_run, Agent::from_config(&cfg))?;
            let agent = match (cassette.as_deref(), replay_cassette.as_deref()) {
                (Some(name), _) => {
                    let path = state.join("cassettes").join(format!("{name}.json"));
                    agent.with_cassette_recording(name, path)
                }
                (None, Some(name)) => {
                    let path = state.join("cassettes").join(format!("{name}.json"));
                    failed_task(&task_run, agent.with_cassette_replay(path))?
                }
                (None, None) => agent,
            };
            // The flag is applied to the agent, not passed around beside it, so the panel and
            // `/status` report the budget the run actually used.
            let agent = match *max_iterations {
                Some(n) => agent.with_max_iterations(n),
                None => agent,
            };
            // `#3015`: the same shape for the turn's wall clock — on the agent, so `RunOptions`
            // falls back to it and the readout and the loop cannot disagree. 0 is no limit, which
            // is also the shipped default, so `--timeout 0` turns off whatever the config sets.
            let agent = match *timeout {
                Some(seconds) => agent.with_turn_timeout(std::time::Duration::from_secs(seconds)),
                None => agent,
            };
            if let Some(model) = cli.model.clone() {
                failed_task(&task_run, agent.set_model(Some(model)))?;
            }
            // `run` has its own `-s`; the global one (`--continue` resolves into it) applies when
            // the subcommand did not name a session. Without this, `-c run "…"` quietly started a
            // new session instead of continuing the last one.
            let session = session.clone().or_else(|| cli.session.clone());
            warn_about_plugins(&agent);
            warn_about_skills(&agent);
            startup_sweep_locks(&cfg);
            startup_auto_prune(&cfg, session.as_deref());
            let started = std::time::Instant::now();
            let shape = failed_task(&task_run, resolve_schema(schema.as_deref(), &cfg))?
                .map(Shape::parse_json);
            let gate = if allow_all(cli.yes, &cfg) {
                Gate::Everything
            } else if approvals_out.is_some() || task_run.is_some() {
                // Nobody is at the keyboard of a background run: record the calls and stop, the
                // way a script does, rather than wait on a terminal that is not there.
                Gate::Nobody
            } else {
                // `#869`: a pipe is a keyboard for this purpose — `eclipse run <<< 's'` has to
                // answer the prompt, and that is what a script drives
                // (`the_plain_prompt_still_answers_on_a_pipe`). What was wrong is the two ends:
                // EOF is already answered as undecided rather than "declined", and a pipe that
                // never closes is a wait with no ceiling — which wants a timeout, not a demotion.
                Gate::Terminal(
                    SessionAllows::new(),
                    AlwaysAllows::from_entries(cfg.tools.always_allow.clone())
                        .with_config_path_opt(
                            cfg.where_am_i(&process_env, cli.config.as_deref())
                                .write_target(&process_env),
                        ),
                )
            };
            let prompt_result = run_prompt(
                &agent,
                &cfg,
                session.as_deref(),
                &text,
                TurnSpec {
                    gate,
                    shape,
                    turn: Turn::Ask { title: false },
                    task: task_run.as_ref(),
                },
            )
            .await;
            // `run_prompt` speaks `anyhow` (its own errors and the core's both), so the one core
            // error with a status of its own is dug back out here.
            let prompt_result = match prompt_result {
                Ok(outcome) => Ok(outcome),
                Err(e) => match e.downcast::<Error>() {
                    Ok(core) => Err(core),
                    Err(e) => return failed_task(&task_run, Err(e)),
                },
            };
            let outcome = match prompt_result {
                Ok(outcome) => outcome,
                // The shape was asked for twice and not given. Its own status, because a script
                // distinguishing "the model failed" from "the model answered prose" is the whole
                // point of asking for a shape.
                Err(Error::Unparsed { error, reply }) => {
                    if let Some(run) = &task_run {
                        run.tracker.finish(
                            tasks::State::Failed,
                            &format!("the reply did not match the schema: {error}"),
                        );
                    }
                    eprintln!(
                        "{}",
                        style.yellow(&format!("the reply did not match the schema: {error}"))
                    );
                    eprintln!("{}", style.dim(&format!("it said: {}", clip(&reply, 400))));
                    std::process::exit(4);
                }
                // Anything else is a run that failed before it could report: the entry has to say
                // so, because the process is about to stop being the thing that would.
                Err(e) => {
                    if let Some(run) = &task_run {
                        run.tracker.finish(tasks::State::Failed, &format!("{e:#}"));
                    }
                    return Err(e.into());
                }
            };
            // How it ended, written before the exit statuses below: a task that says `running`
            // for the rest of the day because its process exited on the next line is exactly the
            // stale entry `/tasks` exists to avoid.
            if let Some(run) = &task_run {
                match &outcome {
                    PromptOutcome::Replied { .. } => run.tracker.finish(tasks::State::Done, ""),
                    PromptOutcome::Cancelled => run
                        .tracker
                        .finish(tasks::State::Stopped, "stopped by a signal"),
                    PromptOutcome::Waiting(waiting) => run.tracker.finish(
                        tasks::State::Waiting,
                        &format!(
                            "waiting for an approval: `eclipse approve {}`",
                            waiting.session
                        ),
                    ),
                }
            }
            match outcome {
                PromptOutcome::Cancelled => {
                    eprintln!("{}", style.dim("[cancelled]"));
                    std::process::exit(130);
                }
                // Somebody has to answer, and this run is not that somebody. Write the waiting set
                // where the caller asked for it, say the one command that resolves it, and exit
                // with a status a script can branch on.
                PromptOutcome::Waiting(waiting) => {
                    let store = SessionStore::new(cfg.sessions_dir(&process_env)?);
                    if let Some(path) = approvals_out {
                        let rows = store.pending_calls(&waiting.session)?;
                        let body = serde_json::to_string_pretty(&rows).map_err(|e| {
                            anyhow::anyhow!("could not encode the waiting set: {e}")
                        })?;
                        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                            std::fs::create_dir_all(parent)?;
                        }
                        std::fs::write(path, body + "\n")?;
                        eprintln!(
                            "{}",
                            style.dim(&format!("waiting set written to {}", path.display()))
                        );
                    }
                    eprintln!("{}", style.yellow(&waiting.hint()));
                    std::process::exit(3);
                }
                PromptOutcome::Replied {
                    samples,
                    hops,
                    children,
                    ..
                } => {
                    // Not TTY-gated: it is a fact about where the answer came from, and it
                    // goes to stderr so the reply on stdout stays pipeable. Silent when
                    // nothing hopped.
                    if let Some(line) = describe_hops(&hops) {
                        eprintln!("{}", style.dim(&line));
                    }
                    // What the children cost is stated on its own line, never added to the
                    // run's own usage below.
                    if let Some(line) = describe_children(&children) {
                        eprintln!("{}", style.dim(&line));
                    }
                    // One-shot stays pipeable: the readout is stderr, and only on a TTY. Colour is
                    // `[cli] color`, not `NO_COLOR`: the line itself is a fact about the run, so
                    // `NO_COLOR` must silence its colour without taking the line away (#1969).
                    let err = Style::for_stderr().with_color_pref(cfg.cli.color);
                    if !samples.is_empty() && err.tty {
                        let budget = resolved_budget_tokens(&agent, &cfg).await;
                        let mut st = build_status(&agent, &cfg, budget);
                        // Time the whole invocation, not the moment after it.
                        st.started = started;
                        for s in samples {
                            st.record_with_context(s.usage, s.context_tokens, s.budget_tokens);
                        }
                        eprintln!("{}", st.line(&err));
                    }
                }
            };
            // Save the cassette only on a completed run: a half-recorded cassette would read
            // as a real one, which is worse than no cassette.
            if let Some((recorder, name, path)) = agent.take_cassette_recording() {
                recorder.save(&path, &name)?;
                eprintln!(
                    "{}",
                    style.dim(&format!("cassette saved: {}", path.display()))
                );
            }
            update_check.finish().await;
        }
        None => {
            let mut cfg = load_config(&cli)?;
            if cfg.require_provider().is_err() {
                // This is the front door. A first install should not be told to go and edit
                // TOML: offer the wizard, then fall through into the interface. With nobody
                // on stdin the question reads EOF and this bails below instead of hanging.
                println!("\n  eclipse is installed, but no model server is configured yet.");
                match setup::confirm("Set it up now?", true)? {
                    Some(true) => match setup::run(&setup_target(&cli)?, false).await? {
                        setup::Outcome::Wrote(_) => cfg = load_config(&cli)?,
                        setup::Outcome::Cancelled => {
                            bail!("setup cancelled; nothing was written")
                        }
                    },
                    _ => bail!("nothing configured yet; run `eclipse setup` when you are ready"),
                }
            }
            // `#1495`: before either front draws — a first frame and a first prompt both say
            // "this session is open" to the person reading them — and before the retention policy
            // runs, because a command that is going to be refused should delete nothing.
            //
            // `#1553`: here, and not after `tui::boot_banner` and `Agent::from_config_progress`,
            // which is where it used to sit. A refusal that arrives after the screen has been
            // cleared and the MCP servers started is a refusal on a screen the person can no longer
            // read, for a session that was never going to open.
            if let Some(id) = cli.session.as_deref() {
                let store = SessionStore::new(cfg.sessions_dir(&process_env)?);
                open_named_session(&store, &cfg, id)?;
            }
            // Decided before the agent is built because the hooks need to know where their
            // reports go: stderr for the REPL, a note on the screen for the full-screen UI.
            let tui_ok =
                !cli.plain && std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
            let hook_notes: std::sync::Arc<std::sync::Mutex<Vec<String>>> = Default::default();
            // `#1251`: the pane is printed before the registry is built, and every MCP server names
            // itself as it starts. The servers still start concurrently — this is what makes the
            // wait visible instead of a blank terminal.
            //
            // `#2901`: and the terminal goes quiet first. The banner is drawn while this process is
            // still an ordinary program, so the tty echoes whatever is typed in that window onto
            // the banner and holds the line in canonical mode; the interface then reads the whole
            // line, `\n` included, as a raw-mode keystroke — a `Ctrl+J` rather than the `Enter` it
            // was. The prompt stayed typed, unsent and stranded above the banner. The guard is held
            // until the interface takes the terminal over, so nothing typed at the banner is lost
            // either: raw mode reads the same bytes back, and `Enter` is still `Enter`.
            let quiet = tui_ok.then(crate::term::StartupQuiet::new);
            if tui_ok {
                tui::boot_banner(&cfg, &process_env);
            }
            // `#1322`: which of those lines this process draws. The tally is what `summary` prints
            // instead of them, so the sink counts as it goes rather than parsing its own text back.
            let startup = cfg.cli.mcp_startup;
            let clock = std::time::Instant::now();
            // `Arc`, not a plain counter: the sink is a `'static` trait object, so what it counts in
            // has to outlive this scope on its own.
            let servers = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let tools = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let agent = if tui_ok {
                use eclipse_core::config::McpStartup;
                use eclipse_core::plugins::Note;
                use std::sync::atomic::Ordering;
                let sink = std::sync::Arc::clone(&hook_notes);
                let counted_servers = std::sync::Arc::clone(&servers);
                let counted_tools = std::sync::Arc::clone(&tools);
                let progress = eclipse_core::plugins::Progress::to(std::sync::Arc::new(
                    move |note: Note<'_>| {
                        match note {
                            // A failure is said in every mode, `off` included: a quiet flag must not
                            // turn a server that never started into one that started quietly.
                            Note::Failure(text) => println!("  {text}"),
                            Note::Starting(name) if startup == McpStartup::Lines => {
                                println!("  starting mcp `{name}`");
                            }
                            Note::Settled(name, count) => {
                                counted_servers.fetch_add(1, Ordering::Relaxed);
                                counted_tools.fetch_add(count, Ordering::Relaxed);
                                if startup == McpStartup::Lines {
                                    println!(
                                        "  mcp `{name}`: {count} {}",
                                        if count == 1 { "tool" } else { "tools" }
                                    );
                                }
                            }
                            _ => {}
                        }
                    },
                ));
                let built = Agent::from_config_progress(
                    &cfg,
                    &process_env,
                    eclipse_core::hooks::Reporting::to(std::sync::Arc::new(move |line: &str| {
                        if let Ok(mut notes) = sink.lock() {
                            notes.push(line.to_string());
                        }
                    })),
                    progress,
                );
                if startup == McpStartup::Summary {
                    let servers = servers.load(std::sync::atomic::Ordering::Relaxed);
                    if servers > 0 {
                        // `#3060`: `1 servers` and `1 tools` read as a typo, and the space
                        // before `s` made the duration a different shape from every other one
                        // (`2.3s`).
                        let tools = tools.load(std::sync::atomic::Ordering::Relaxed);
                        println!(
                            "  mcp: {servers} {}, {tools} {} in {:.1}s",
                            if servers == 1 { "server" } else { "servers" },
                            if tools == 1 { "tool" } else { "tools" },
                            clock.elapsed().as_secs_f64()
                        );
                    }
                }
                built?
            } else {
                Agent::from_config(&cfg)?
            };
            if let Some(model) = cli.model.clone() {
                // Fail here, at the door, rather than on the first prompt.
                agent.set_model(Some(model))?;
            }
            if tui_ok {
                // On the screen, after `Terminal::enter` — never on stderr, which it clears.
                if let Ok(mut sink) = hook_notes.lock() {
                    sink.extend(startup_notes(&agent));
                }
            } else {
                warn_about_plugins(&agent);
                warn_about_skills(&agent);
            }
            // The retention policy runs after the session check above, because a command that is
            // going to be refused should delete nothing.
            startup_sweep_locks(&cfg);
            startup_auto_prune(&cfg, cli.session.as_deref());
            let history = cfg.state_dir(&process_env).ok();
            // One switch for both front ends and for the spawner. What it starts as is what
            // `--yes` and `[cli] approval = "auto"` already decided; `/yolo` is the only thing
            // that changes it afterwards, and nothing writes it down.
            let yolo = yolo::Yolo::new(allow_all(cli.yes, &cfg));
            // The registry and the spawner come from the same state directory, so a `/bg` typed
            // here is the one `/tasks` and `doctor` read. `None` when there is no state directory:
            // both verbs then refuse in one sentence instead of writing somewhere unexpected.
            let spawner = cfg.state_dir(&process_env).ok().and_then(|state| {
                cfg.sessions_dir(&process_env)
                    .ok()
                    .map(|sessions| bg::Spawner {
                        exe: bg::this_binary(),
                        config: config_target(&cli).ok(),
                        profile: cfg.profile.clone(),
                        route: cli.route.clone(),
                        model: cli.model.clone(),
                        no_mcp: cli.no_mcp,
                        // The same switch, not a copy of its value: a `/bg` typed after
                        // `/yolo on` inherits auto, and one typed after `/yolo off` does not.
                        yes: yolo.clone(),
                        registry: tasks::Registry::new(state),
                        sessions,
                    })
            });
            // The full-screen interface needs both ends of a terminal; a pipe, a script or
            // `--plain` gets the REPL, which is also what every test drives.
            let update_check = start_update(&cfg);
            if tui_ok {
                let budget = resolved_budget_tokens(&agent, &cfg).await;
                let mut status = build_status(&agent, &cfg, budget);
                status.session = cli.session.clone();
                let handle = tokio::runtime::Handle::current();
                // `#1268`: the agent already holds this registry. Building a second one here
                // ran `plugins::load` again, and a fresh `Plugins` owns a fresh server cache, so
                // every `[[mcp]]` entry was started a second time and kept running beside the
                // first for the whole session. Both registries come from `registry_for` with this
                // config, so the pane lists exactly what `eclipse tools list` lists.
                let registry = agent.tools();
                let mut by_source: std::collections::BTreeMap<String, Vec<String>> =
                    std::collections::BTreeMap::new();
                for d in registry.descriptors().into_iter().filter(|d| d.advertised) {
                    by_source.entry(d.source.label()).or_default().push(d.name);
                }
                let (_, skills_found) = skills_cli::discover(&cfg, agent.plugins());
                // Resuming means the screen starts where the conversation stopped, so the
                // transcript is read here, once, rather than by the interface on a blank frame.
                // `#1495`: a named session has already been proved to exist at boot, so a miss
                // here is not a case any more — the screen never opens on an unknown id.
                let history = match cli.session.as_deref() {
                    Some(id) => {
                        let records = agent.store().load_records(id)?;
                        // `#2709`: what each call changed, as recorded when the call happened.
                        let changes = agent.store().tool_changes(id).unwrap_or_default();
                        // `#1611`: the store, so a resumed write row draws its diff.
                        Some(tui::app::blocks_from(
                            &records,
                            agent.tools().checkpoints().map(|c| c.as_ref()),
                            Some(&changes),
                        ))
                    }
                    None => None,
                };
                let model = status.model.clone();
                // Read once: `/settings` names it, `/set` writes it, and `/profile` reports the
                // same file — three verbs, one answer.
                let read_from = config_target(&cli).ok();
                let setup = tui::Setup {
                    status,
                    // `/reasoning`: the dial the agent's providers read, and what the route offers
                    // as data — this interface never sees the agent, on purpose. The fifth entry is
                    // the display the file names, so a `/reasoning` that never touched the display
                    // draws what the file says.
                    reasoning: Some((
                        agent.reasoning(),
                        agent.reasoning_control(),
                        read_from.clone(),
                        cfg.profile.clone(),
                        reasoning_cli::mode_from_display(cfg.cli.reasoning_display),
                    )),
                    groups: by_source.into_iter().collect(),
                    skills: skills_found.by_source(),
                    history,
                    model,
                    workspace: cfg.workspace_root(&process_env).display().to_string(),
                    profile: cfg.profile.clone(),
                    session: cli.session.clone(),
                    yolo: yolo.clone(),
                    // `/settings` reads this file and `/set` writes it, so it has to be the file
                    // this process actually read, not the default one.
                    config_path: read_from.clone(),
                    // The same four answers the plain REPL gets, from the same call, so the two
                    // front ends cannot describe one profile differently.
                    place: Some(cfg.where_am_i(&process_env, read_from.as_deref())),
                    update: eclipse_core::update::Watch::for_env(&process_env, &cfg.update),
                    clear_on_exit: cfg.cli.clear_on_exit,
                    // `#1626`: how much of a call the transcript draws, from the file.
                    tool_display: cfg.cli.tool_display,
                    hook_notes,
                    spawner: spawner.clone(),
                    // `#2996`: the durable grants, so an `Always` answer from a previous run
                    // answers this one without a card.
                    always_allow: cfg.tools.always_allow.clone(),
                    // The same sandbox the model's `shell` gets: a bang command is the human's,
                    // but `[tools] shell_isolate` is about the machine, not about who typed it.
                    sandbox: {
                        let root = cfg.workspace_root(&process_env);
                        eclipse_core::sandbox::Sandbox::new(
                            &cfg.tools,
                            &root,
                            cfg.scripts_dir(&process_env).as_deref(),
                        )
                    },
                };
                // `#2901`: the guard goes just here, so the tty is back to its own attributes
                // before `ratatui` saves what it finds and takes raw mode — a guard that outlived
                // that would write pre-raw attributes over the terminal the interface is drawing on.
                drop(quiet);
                tokio::task::block_in_place(|| tui::run(handle, agent, setup))?;
            } else {
                repl(
                    agent,
                    &cfg,
                    config_target(&cli).ok(),
                    cli.session.clone(),
                    yolo,
                    history,
                    spawner,
                )
                .await?;
            }
            update_check.finish().await;
        }
    }
    Ok(())
}

#[tokio::main]
async fn main() {
    // RUST_LOG drives the subscriber. `#2425` audit: an absent filter used to mean total silence,
    // so `eclipse config set` — the very command that changed ollama-cloud's model with no trace —
    // logged nothing even though the runtime had learned to log it. The default now keeps the
    // records `#2425` asks for (a config write, a session pin / route pick) and still keeps
    // everything else at `warn`, so an ordinary CLI run stays quiet. An explicit `RUST_LOG` wins.
    let default_filter = "warn,eclipse_core::config=info,eclipse_core::runtime=info";
    let _tracing_guard = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default_filter)),
        )
        .with_ansi(false)
        .with_writer(tracelog::Sink)
        .try_init()
        .ok();
    // Rust ignores SIGPIPE, so `eclipse sessions list | head` used to die with a panic about
    // a broken pipe. A CLI that is piped should exit quietly, the way every other one does.
    #[cfg(unix)]
    // SAFETY: setting a signal disposition to the default handler is always sound.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    if let Err(e) = real_main().await {
        eprintln!("{} {e:#}", Style::for_stderr().red("error:"));
        std::process::exit(1);
    }
}

/// One JSON object per change, for a script: `{"kind","key","from","to"}`.
fn migration_json(plan: &config::Plan) -> String {
    let changes: Vec<serde_json::Value> = plan
        .changes
        .iter()
        .map(|change| {
            let (kind, key, from, to) = match change {
                config::Change::Added { key, value } => {
                    ("added", key, Option::<String>::None, Some(value.clone()))
                }
                config::Change::Commented { key } => ("commented", key, None, None),
                config::Change::DefaultMoved { key, from, to } => {
                    ("default_moved", key, Some(from.clone()), Some(to.clone()))
                }
                config::Change::Renamed { from, to, value } => {
                    ("renamed", to, Some(from.clone()), Some(value.clone()))
                }
                config::Change::Kept { key } => ("kept", key, None, None),
            };
            serde_json::json!({
                "kind": kind,
                "key": key,
                "from": from,
                "to": to,
            })
        })
        .collect();
    let document = serde_json::json!({
        "from": plan.from,
        "to": plan.to,
        "baseline_missing": plan.baseline_missing,
        "changes": changes,
    });
    serde_json::to_string_pretty(&document).unwrap_or_else(|_| "{}".to_string()) + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    /// `#2582`: `context show -s` printed "everything fits" for a session ~4,500 tokens past its
    /// rail, because it asked only whether the plan dropped something. A plan that cannot cut says
    /// so and names the overage; a session under the rail, or with the rail off, still fits.
    #[test]
    fn the_session_readout_never_says_everything_fits_above_the_rail() {
        let nothing = eclipse_core::context::Windows::default();
        let over = describe_windows(297, 233_960, 229_376, 81_920, &nothing);
        assert!(
            over.contains("~233960 estimated tokens exceeds the 229376 rail")
                && over.contains("no step boundary to cut"),
            "{over}"
        );
        assert!(!over.contains("everything fits"), "{over}");

        let fits = describe_windows(12, 9_000, 229_376, 81_920, &nothing);
        assert!(fits.contains("everything fits"), "{fits}");
        assert!(
            fits.contains("81920"),
            "the tail budget is still named: {fits}"
        );
        let at_the_rail = describe_windows(12, 229_376, 229_376, 0, &nothing);
        assert!(at_the_rail.contains("everything fits"), "{at_the_rail}");
        let off = describe_windows(12, 900_000, 0, 0, &nothing);
        assert!(
            off.contains("everything fits"),
            "no rail, no overage: {off}"
        );
    }

    /// `#2593`: the readout named `[provider] aux` while the pass goes to `[provider] judge`, so a
    /// config with `judge = "ovms"` and no `aux` was told its judgement call went to the primary
    /// route. The label follows `Agent::judge_provider()`: judge, else aux, else the route the run
    /// starts on.
    #[test]
    fn the_judgement_readout_names_the_route_the_pass_uses() {
        let named = judge_route_label(Some("ovms"), None);
        assert!(
            named.contains("[provider] judge") && named.contains("ovms"),
            "the named judge route is the one reported: {named}"
        );
        assert!(
            !named.contains("primary route"),
            "the primary route is not where the pass goes: {named}"
        );

        // `aux` is the fallback, and the line says why it is the answer.
        let fallback = judge_route_label(None, Some("cheap"));
        assert!(
            fallback.contains("[provider] aux") && fallback.contains("cheap"),
            "{fallback}"
        );

        // Neither set: the primary route, said plainly.
        let primary = judge_route_label(None, None);
        assert!(primary.starts_with("the primary route"), "{primary}");

        // And judge wins over aux, as `judge_provider()` does.
        let both = judge_route_label(Some("ovms"), Some("cheap"));
        assert!(
            both.contains("ovms") && !both.contains("cheap"),
            "`judge` beats `aux`: {both}"
        );
    }

    /// `#2610`: `context show -s` said how full the window is and nothing about what fills it, so
    /// a person with a full window guessed "compact" — which does nothing for a window held by
    /// tool schemas. The breakdown names the three parts with a share each, and the summary's
    /// number is the sum of exactly those parts: a fourth component added to one side alone is
    /// what this test refuses.
    #[test]
    fn the_session_readout_names_the_parts_that_make_up_its_number() {
        let nothing = eclipse_core::context::Windows::default();
        // All three non-zero, which is the fixture the assertion needs: with a part at zero the
        // sum could be right while a part was dropped from the list.
        let history = 71_200;
        let specs = 41_900;
        let system = 5_300;
        let readout = session_readout(412, history, specs, system, 229_376, 81_920, &nothing);

        // The summary's number is the parts, added: no second arithmetic, no second opinion.
        let sum = history + specs + system;
        assert_eq!(readout.estimate(), sum);
        assert!(
            readout.line.contains(&format!("~{sum} estimated tokens")),
            "the summary names the parts' own sum: {}",
            readout.line
        );

        let lines = readout.breakdown();
        assert_eq!(lines.len(), 3, "one line per part: {lines:?}");
        assert!(
            lines[0].contains("tool specs")
                && lines[0].contains("41,900")
                && lines[0].contains("the schemas the model is offered"),
            "the schema line is labelled with what to go change: {}",
            lines[0]
        );
        assert!(
            lines[1].contains("history") && lines[1].contains("71,200"),
            "{}",
            lines[1]
        );
        assert!(
            lines[2].contains("system prompt")
                && lines[2].contains("5,300")
                && lines[2].contains("context files"),
            "{}",
            lines[2]
        );
        // A share per line, and the shares add back up to the whole.
        let shares: Vec<f64> = lines
            .iter()
            .map(|l| {
                let at = l.find('(').expect("a share in parentheses");
                l[at + 1..l[at..].find('%').unwrap() + at]
                    .trim()
                    .parse::<f64>()
                    .expect("a number before the %")
            })
            .collect();
        let total: f64 = shares.iter().sum();
        assert!(
            (total - 100.0).abs() < 0.2,
            "the shares add up to the whole: {shares:?} = {total}"
        );

        // And an empty session still reads out, with no division by zero.
        let empty = session_readout(0, 0, 0, 0, 229_376, 0, &nothing);
        assert_eq!(empty.estimate(), 0);
        assert!(
            empty.breakdown().iter().all(|l| l.contains("(  0.0%)")),
            "{:?}",
            empty.breakdown()
        );
    }

    /// `#2610`: a five-digit number is one the reader has to count digits on. The grouping is
    /// the readout's own, and the boundaries are where it goes wrong.
    #[test]
    fn a_readout_number_is_grouped_by_thousands() {
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(1_000), "1,000");
        assert_eq!(thousands(41_900), "41,900");
        assert_eq!(thousands(118_400), "118,400");
        assert_eq!(thousands(1_234_567), "1,234,567");
    }

    /// The readout for a one-prompt session comes from the real planner: a marathon over the rail
    /// reports the drop it would make, in the same words a turn-level drop uses.
    #[test]
    fn the_session_readout_reports_a_step_level_drop_for_a_one_prompt_session() {
        use eclipse_core::message::{FunctionCall, Message, ToolCall};
        let mut history = vec![Message::user("fix the build")];
        for i in 0..20 {
            history.push(Message::assistant_tool_calls(
                None,
                vec![ToolCall {
                    id: format!("c{i}"),
                    kind: "function".into(),
                    function: FunctionCall {
                        name: "shell".into(),
                        arguments: "{}".into(),
                    },
                }],
            ));
            history.push(Message::tool_result(format!("c{i}"), "r".repeat(400)));
        }
        let system = Message::system("sys");
        let estimate: usize = history
            .iter()
            .chain(std::iter::once(&system))
            .map(eclipse_core::context::estimate_message_tokens)
            .sum();
        let rail = estimate / 2;
        let w = eclipse_core::context::plan_windows(&system, &history, rail, 0, 3, 0);
        let line = describe_windows(history.len(), estimate, rail, 0, &w);
        assert!(!line.contains("everything fits"), "{line}");
        assert!(
            line.contains("head 1 verbatim") && line.contains("tail 6 verbatim"),
            "{line}"
        );
    }

    /// `#869`: `upgrade --check` and `upgrade --dry-run` promise to change nothing, so the automatic
    /// move of a legacy install must not run ahead of them; every other command still runs it.
    #[test]
    fn upgrade_check_and_dry_run_do_not_move_a_legacy_install() {
        let command = |args: &[&str]| {
            Cli::try_parse_from(std::iter::once("eclipse").chain(args.iter().copied()))
                .unwrap()
                .command
        };
        assert!(!moves_the_legacy_layout(&command(&["upgrade", "--check"])));
        assert!(!moves_the_legacy_layout(&command(&[
            "upgrade",
            "--dry-run"
        ])));
        assert!(!moves_the_legacy_layout(&command(&["migrate"])));
        assert!(moves_the_legacy_layout(&command(&["upgrade"])));
        assert!(moves_the_legacy_layout(&command(&["doctor"])));
        assert!(moves_the_legacy_layout(&command(&[])));
    }

    /// `#2400`: `setup --profile ../evil` built `<home>/profiles/../evil/config.toml` and wrote it
    /// before the loader refused the name. The name is now refused before a path is built, and the
    /// refusal is about the name rather than about `HOME`.
    #[test]
    fn setup_refuses_a_profile_name_that_would_leave_the_profiles_directory() {
        let cli = Cli::try_parse_from(["eclipse", "--profile", "../evil", "setup"]).unwrap();
        match setup_target(&cli) {
            Ok(target) => panic!("the wizard was pointed at {}", target.path.display()),
            Err(err) => assert!(
                err.to_string().contains("invalid profile name `../evil`"),
                "{err}"
            ),
        }

        // A name the loader accepts still reaches the profile's own overlay.
        let cli = Cli::try_parse_from(["eclipse", "--profile", "work-2026_x", "setup"]).unwrap();
        match setup_target(&cli) {
            Ok(target) => assert!(
                target.path.ends_with("profiles/work-2026_x/config.toml"),
                "{}",
                target.path.display()
            ),
            // `HOME` unset in this environment: the other half of the same message.
            Err(e) => assert!(
                e.to_string()
                    .contains("cannot find the directory for the profile `work-2026_x`"),
                "{e}"
            ),
        }
    }

    /// `#869`: with `--profile` the edit was saved and only then read back, so a value the loader
    /// refuses stayed on disk and broke every later load of that profile.
    #[test]
    fn a_profile_overlay_that_does_not_read_back_is_restored() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let refuse = || -> Result<Config> { bail!("does not load") };

        std::fs::write(&path, "[provider]\nmodel = \"kept\"\n").unwrap();
        let err = save_read_back(
            &path,
            "[provider]\nmodel = \"kept\"\n",
            "bad\n",
            None,
            refuse,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("does not load"));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "[provider]\nmodel = \"kept\"\n",
            "the overlay holds what it held"
        );

        let fresh = dir.path().join("fresh.toml");
        assert!(save_read_back(&fresh, "", "bad\n", None, refuse).is_err());
        assert!(
            !fresh.exists(),
            "an overlay that never existed is not left behind"
        );
    }

    /// `#877`: a run that fails after `TaskRun::begin` and before the prompt returned without
    /// finishing the row, so the task read `died` with none of the reason.
    #[test]
    fn a_background_run_that_fails_before_the_prompt_records_why() {
        use eclipse_core::tasks::{Registry, State, Task, Tracker};
        let dir = tempfile::tempdir().unwrap();
        let registry = Registry::new(dir.path());
        registry.write(&Task::begun("t1", "a prompt")).unwrap();
        let run = bg::TaskRun {
            tracker: Tracker::new(registry.clone(), "t1"),
            cancel: Cancel::new(),
        };

        let err = failed_task(
            &Some(run),
            Err::<(), _>(anyhow::anyhow!("no such cassette")),
        )
        .unwrap_err();

        assert_eq!(err.to_string(), "no such cassette");
        let row = registry.load("t1").unwrap();
        assert_eq!(row.state, State::Failed);
        assert!(row.detail.contains("no such cassette"), "{}", row.detail);
    }

    /// `#853`: `--index 1,2` of three waiting calls answers calls 1 and 2, not 1 and the call that
    /// slid into position 2 once call 1 had its answer; `--index 1,1` answers one call once.
    /// `#1124`: every tool this build offers the model has a face of its own.
    ///
    /// The map in core is hand-written and the registry is not, so the two drift — `cronjob_manage`
    /// was registered by the runtime and wore `▫️` on the dashboard, in the lane and in the terminal,
    /// and nothing said so, because the fallback is a glyph rather than an error.
    ///
    /// Two halves, because neither alone is enough. `build_registry` covers what this configuration
    /// gates in; `OFFERED` is what `eclipse tools list` prints for a default profile without MCP,
    /// because the runtime registers the cron tool, the deferred-tool trio and the skills itself
    /// (`runtime.rs`), where a walk over `ToolRegistry::from_config` cannot see them.
    ///
    /// The list is a guard, not a discovery mechanism: a tool the runtime adds by hand is drawn by
    /// the family rules in `tools::family`, and this test is what keeps the faces already named from
    /// being lost.
    #[test]
    fn every_tool_the_build_offers_the_model_has_a_face() {
        const OFFERED: &[&str] = &[
            "cronjob_manage",
            "delegate",
            "execute_code",
            "fetch",
            "flares",
            // A name nobody here chose: a plugin's tool arrives with its server's name, and is drawn
            // by family rather than by the exact list.
            "mcp__files__read",
            "memory",
            "patch",
            "plan",
            "question",
            "read_file",
            "script",
            "search_files",
            "session_search",
            "shell",
            "skill_manage",
            "skill_search",
            "skill_view",
            // The deferral trio: the runtime registers these by hand, so neither `build_registry`
            // nor a walk over the registry could see them — which is how `tool_describe` kept
            // wearing the placeholder `#1124` said no tool wore (`#1155`).
            "tool_call",
            "tool_describe",
            "tool_search",
            "web_search",
            "write_file",
        ];
        let (registry, _) = build_registry(&eclipse_core::config::Config::default());
        let mut names: Vec<String> = OFFERED.iter().map(|n| n.to_string()).collect();
        names.extend(registry.names());
        let bare: Vec<String> = names
            .into_iter()
            .filter(|name| {
                eclipse_core::tools::icon(name) == eclipse_core::tools::UNKNOWN_TOOL_ICON
            })
            .collect();
        assert!(
            bare.is_empty(),
            "{} tool(s) wear the placeholder: {bare:?}",
            bare.len()
        );
    }

    #[test]
    fn approve_index_answers_the_calls_named_not_the_ones_that_slid_into_their_place() {
        use eclipse_core::approvals::{self, Decision, Pending};

        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        let id = store.new_id();
        store
            .append(&id, &eclipse_core::message::Message::user("go"))
            .unwrap();
        let calls: Vec<Pending> = (1..=3)
            .map(|n| Pending::new(format!("c{n}"), "shell", format!("call {n}"), "{}".into()))
            .collect();
        approvals::record(&store, &id, 1, &calls).unwrap();

        let waiting = approvals::waiting(&store, &id).unwrap();
        let answered = answer_indexes(&store, &id, &waiting, &[1, 2], &Decision::Allow).unwrap();
        assert_eq!(answered, 2);
        let left: Vec<String> = approvals::waiting(&store, &id)
            .unwrap()
            .into_iter()
            .map(|r| r.call.call_id)
            .collect();
        assert_eq!(left, vec!["c3".to_string()], "call 3 was never named");

        let waiting = approvals::waiting(&store, &id).unwrap();
        let answered = answer_indexes(&store, &id, &waiting, &[1, 1], &Decision::Allow).unwrap();
        assert_eq!(answered, 1, "the same call named twice is answered once");
    }

    /// A value with a backslash, a newline, a tab or a quote must round-trip through the
    /// machine-readable output. Previously only `"` was escaped, so the JSON did not parse.
    #[test]
    fn migration_json_escapes_values_with_backslashes_newlines_tabs_and_quotes() {
        let plan = config::Plan {
            from: 1,
            to: 2,
            baseline_missing: false,
            changes: vec![
                config::Change::Added {
                    key: "provider.model".to_string(),
                    value: "a\\b\"c\nd\te".to_string(),
                },
                config::Change::Renamed {
                    from: "old\\name".to_string(),
                    to: "new".to_string(),
                    value: "v\nvalue".to_string(),
                },
                config::Change::Kept {
                    key: "kept\"key".to_string(),
                },
            ],
            text: String::new(),
        };
        let json = migration_json(&plan);
        let parsed: serde_json::Value =
            serde_json::from_str(&json).expect("migration_json output parses");
        assert_eq!(parsed["from"], 1);
        assert_eq!(parsed["to"], 2);
        assert_eq!(parsed["baseline_missing"], false);
        let changes = parsed["changes"].as_array().unwrap();
        assert_eq!(changes.len(), 3);
        assert_eq!(changes[0]["kind"], "added");
        assert_eq!(changes[0]["key"], "provider.model");
        assert_eq!(changes[0]["from"], serde_json::Value::Null);
        assert_eq!(changes[0]["to"], "a\\b\"c\nd\te");
        assert_eq!(changes[1]["kind"], "renamed");
        assert_eq!(changes[1]["key"], "new");
        assert_eq!(changes[1]["from"], "old\\name");
        assert_eq!(changes[1]["to"], "v\nvalue");
        assert_eq!(changes[2]["kind"], "kept");
        assert_eq!(changes[2]["key"], "kept\"key");
    }

    /// `/new` clears the session, so `/status` and the farewell line cannot name the previous one.
    #[test]
    fn new_command_clears_the_session() {
        let status = repl_status();
        let mut session = Some("s1".to_string());
        let got = repl_command(
            "/new",
            &mut session,
            &status,
            &Style::plain(),
            &yolo::Yolo::new(false),
            None,
            None,
            None,
            &mut reasoning_for_tests(),
            &no_backend,
            &no_effort,
        );
        assert!(matches!(got, Some(ReplStep::Say(_))));
        assert_eq!(session, None, "/new must clear the session");
    }

    /// After `/new`, the status line and the farewell must not name the session just left.
    #[test]
    fn clearing_the_session_clears_the_status_the_same_way() {
        let mut status = repl_status();
        status.session = Some("old".to_string());
        clear_status_for_new(&mut status, &None);
        assert_eq!(status.session, None);
        let mut status = repl_status();
        status.session = Some("s1".to_string());
        clear_status_for_new(&mut status, &Some("s1".to_string()));
        assert_eq!(status.session, Some("s1".to_string()));
    }

    /// `#3064`: the same rule in the other direction. `/tasks <id>` adopts a finished task's
    /// session and the readout kept the old id until a turn finished, so `/status` and the farewell
    /// line named a session the next question would not go to.
    #[test]
    fn opening_another_session_moves_the_readout_with_it() {
        let mut status = repl_status();
        status.session = Some("old".to_string());
        // A slash command that opened another session.
        sync_status_session(&mut status, &Some("task-1".to_string()));
        assert_eq!(
            status.session,
            Some("task-1".to_string()),
            "the readout has to name the session the next question goes to"
        );
        // And the ordinary case is still the ordinary case: the id that was already there stays.
        sync_status_session(&mut status, &Some("task-1".to_string()));
        assert_eq!(status.session, Some("task-1".to_string()));
        // `/new` still clears, and neither helper undoes the other.
        let none = None;
        sync_status_session(&mut status, &none);
        clear_status_for_new(&mut status, &none);
        assert_eq!(status.session, None);
    }

    /// `#3064`: a loop tick's reply is a turn like any other, and the tick arm threw its cost away —
    /// no hops, no samples, and `status.session` left on whatever the previous turn had put there.
    /// The goal arm recorded the samples and not the hops. Both now go through one helper.
    #[test]
    fn a_tick_and_a_goal_turn_count_what_they_cost() {
        use eclipse_core::router::Hop;

        let mut status = repl_status();
        status.session = Some("previous".to_string());
        let hop = Hop {
            from: "local".to_string(),
            to: "big".to_string(),
            reason: "HTTP 503".to_string(),
        };
        let sample = TurnSample {
            usage: eclipse_core::usage::TurnUsage {
                prompt_tokens: Some(100),
                completion_tokens: Some(50),
                ..Default::default()
            },
            context_tokens: 200,
            budget_tokens: 1000,
        };
        record_turn_stats(
            &mut status,
            "tick-1",
            vec![sample],
            vec![hop],
            Default::default(),
        );

        assert_eq!(
            status.session,
            Some("tick-1".to_string()),
            "a tick's reply is the session's turn too"
        );
        assert_eq!(
            status.last_hops.len(),
            1,
            "the route hop was recorded, not discarded"
        );
        assert_eq!(
            status.context_tokens,
            Some(200),
            "the sample's context was recorded"
        );
        assert_eq!(
            status.totals.prompt_tokens, 100,
            "the sample's usage was recorded"
        );
        assert_eq!(
            status.totals.turns, 1,
            "and it counts as a turn, like any other"
        );

        // And no hops is still no hops — the helper is not allowed to invent one.
        let mut plain = repl_status();
        record_turn_stats(&mut plain, "s2", Vec::new(), Vec::new(), Default::default());
        assert!(plain.last_hops.is_empty(), "no hop was invented");
        assert_eq!(plain.session, Some("s2".to_string()));
    }

    /// `#3064`: a cancelled goal turn and a cancelled tick are both turns the reader asked for and
    /// gave up on. The main turn always counted one; these two did not.
    #[test]
    fn a_cancelled_tick_and_a_cancelled_goal_turn_are_counted_as_interrupted() {
        let mut status = repl_status();
        assert_eq!(status.interrupted, 0, "nothing has been interrupted yet");
        count_interrupted_turn(&mut status);
        assert_eq!(status.interrupted, 1);
        // Called per cancel, so two cancels are two interrupted turns and not one.
        count_interrupted_turn(&mut status);
        assert_eq!(status.interrupted, 2);
        // And it saturates rather than wrapping, like every other counter here.
        let mut full = repl_status();
        full.interrupted = u32::MAX;
        count_interrupted_turn(&mut full);
        assert_eq!(full.interrupted, u32::MAX);
    }

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    /// `#584`: every outcome used to fall through to the same `continue`, so the loop re-asked
    /// `goal_continuation` instead of reaching the keyboard — Ctrl-C re-fired the goal turn, an
    /// error spun, and `/goal pause` could never be typed.
    #[test]
    fn only_a_reply_owes_a_standing_goal_another_turn() {
        let replied = Ok(PromptOutcome::Replied {
            session: "s".to_string(),
            samples: Vec::new(),
            hops: Vec::new(),
            children: Vec::new(),
        });
        assert!(owes_another_go_turn(&replied));
        assert!(!owes_another_go_turn(&Ok(PromptOutcome::Cancelled)));
        assert!(
            !owes_another_go_turn(&Err(anyhow::anyhow!("the provider is down"))),
            "an error belongs back at the prompt, not in another attempt"
        );
    }

    #[test]
    fn approval_auto_is_the_same_decision_as_the_yes_flag() {
        let mut cfg = Config::default();
        assert!(
            !allow_all(false, &cfg),
            "ask is the default and must prompt"
        );
        assert!(allow_all(true, &cfg), "--yes wins on its own");
        cfg.cli.approval = eclipse_core::config::Approval::Auto;
        assert!(
            allow_all(false, &cfg),
            "the setting does the same job as the flag"
        );
        assert!(allow_all(true, &cfg));
    }

    #[test]
    fn auto_prune_reports_say_what_happened_and_why_nothing_did() {
        let plain = Style::plain();
        assert_eq!(auto_prune_report(&AutoPrune::Nothing, plain), None);
        let pruned = auto_prune_report(
            &AutoPrune::Pruned {
                removed: 3,
                failed: 1,
                pinned_kept: 2,
            },
            plain,
        )
        .unwrap();
        assert!(pruned.contains("removed 3 old session(s)") && pruned.contains("1 could not"));
        assert!(pruned.contains("2 pinned kept"), "{pruned}");
        let skipped = auto_prune_report(&AutoPrune::Skipped { would_remove: 11 }, plain).unwrap();
        assert!(
            skipped.contains("11 sessions") && skipped.contains("nothing was deleted"),
            "{skipped}"
        );
        let none = auto_prune_report(&AutoPrune::NoLimits, plain).unwrap();
        assert!(none.contains("neither retention_keep_days"), "{none}");
    }

    #[test]
    fn parses_run_and_global_flags() {
        let cli = Cli::try_parse_from(["eclipse", "run", "hello", "world", "-y"]).unwrap();
        assert!(cli.yes);
        assert!(
            matches!(cli.command, Some(Cmd::Run { prompt, .. }) if prompt == ["hello", "world"])
        );
    }

    #[test]
    fn route_is_a_global_flag_that_works_before_or_after_the_subcommand() {
        for argv in [
            ["eclipse", "--route", "local", "models"],
            ["eclipse", "models", "--route", "local"],
        ] {
            let cli = Cli::try_parse_from(argv).unwrap();
            assert_eq!(cli.route.as_deref(), Some("local"));
        }
        let cli = Cli::try_parse_from(["eclipse", "run", "hi"]).unwrap();
        assert_eq!(
            cli.route, None,
            "no flag means no pin from the command line"
        );
    }

    fn reasoning_for_tests() -> reasoning_cli::Live {
        reasoning_cli::Live::bare(std::sync::Arc::new(eclipse_core::reasoning::Dial::new(
            None,
        )))
    }

    /// A backend sentence for a test that is not about the sentence.
    fn no_backend(level: Option<&str>) -> String {
        match level {
            Some(level) => format!("{level} (no backend declared)"),
            None => "not sent".to_string(),
        }
    }

    /// The dial's report for a test that is not about the report: nothing configured, no route.
    fn no_effort() -> eclipse_core::reasoning::InForce {
        eclipse_core::reasoning::InForce::default()
    }

    fn repl_status() -> status::Status {
        status::Status::new("m", "h:1", 1000, "/w".into())
    }

    #[test]
    fn every_command_the_table_gives_the_repl_is_handled_here() {
        use eclipse_core::commands::{Front, COMMANDS};
        let status = repl_status();
        for c in COMMANDS {
            for word in std::iter::once(c.name).chain(c.aliases.iter().copied()) {
                let mut session = Some("s1".to_string());
                let got = repl_command(
                    word,
                    &mut session,
                    &status,
                    &Style::plain(),
                    &yolo::Yolo::new(false),
                    None,
                    None,
                    None,
                    &mut reasoning_for_tests(),
                    &no_backend,
                    &no_effort,
                );
                if c.serves(Front::Repl) {
                    // `/set` with no argument is handled and says how to use it, which is not the
                    // same thing as unimplemented.
                    let handled = matches!(
                        got,
                        Some(
                            ReplStep::Quit
                                | ReplStep::Say(_)
                                | ReplStep::Compress
                                | ReplStep::Retry
                                | ReplStep::Loop(_)
                                | ReplStep::Goal(_)
                                | ReplStep::Resume(_)
                                | ReplStep::Model(_)
                        )
                    ) || matches!(&got, Some(ReplStep::Refused(why))
                        if why.starts_with("usage:")
                            || why.contains("config file")
                            // `/bg` and `/tasks` are handled and name what they need, which is
                            // not the same thing as unimplemented.
                            || why.contains("state directory"));
                    let _ = c;
                    assert!(
                        handled,
                        "{word} is in the table but the REPL does not run it"
                    );
                } else {
                    match got {
                        Some(ReplStep::Refused(why)) => {
                            assert!(why.contains("only in"), "{word}: {why}")
                        }
                        _ => panic!("{word} is not for the REPL and was not refused"),
                    }
                }
            }
        }
    }

    #[test]
    fn the_repl_handles_nothing_the_table_does_not_list() {
        let status = repl_status();
        for word in [
            "/",
            "/ne",
            "/news",
            "/NEW",
            "/stat",
            "/statuses",
            "/exi",
            "/h",
            "/session",
            "/q",
            "//new",
            "/new now",
            "/id 1",
            "/exit now",
        ] {
            let mut session = None;
            match repl_command(
                word,
                &mut session,
                &status,
                &Style::plain(),
                &yolo::Yolo::new(false),
                None,
                None,
                None,
                &mut reasoning_for_tests(),
                &no_backend,
                &no_effort,
            ) {
                Some(ReplStep::Refused(why)) => assert!(why.contains("unknown"), "{word}: {why}"),
                _ => panic!("{word:?} ran"),
            }
        }
    }

    #[test]
    fn a_line_that_is_not_a_slash_command_is_left_for_the_model() {
        let mut session = None;
        let status = repl_status();
        for line in ["hello", "hello /new", "what does /new do"] {
            assert!(repl_command(
                line,
                &mut session,
                &status,
                &Style::plain(),
                &yolo::Yolo::new(false),
                None,
                None,
                None,
                &mut reasoning_for_tests(),
                &no_backend,
                &no_effort,
            )
            .is_none());
        }
    }

    #[test]
    fn the_repl_help_is_the_table_for_the_repl_and_names_no_full_screen_command() {
        let mut session = None;
        let Some(ReplStep::Say(help)) = repl_command(
            "/help",
            &mut session,
            &repl_status(),
            &Style::plain(),
            &yolo::Yolo::new(false),
            None,
            None,
            None,
            &mut reasoning_for_tests(),
            &no_backend,
            &no_effort,
        ) else {
            panic!("/help did not print");
        };
        for name in [
            "/new", "/id", "/status", "/help", "/exit", "/clear", "/resume", "/model",
        ] {
            assert!(help.contains(name), "{name} missing from\n{help}");
        }
        for name in ["/cancel", "/notices"] {
            assert!(!help.contains(name), "{name} is full-screen only:\n{help}");
        }
    }

    /// `#3009`: the three plain-text commands the REPL gained — `/clear` drops the open session,
    /// `/resume` and `/model` hand their argument to the loop, which holds the store and the
    /// agent. The fronts are the table's now; this is the match that serves them.
    #[test]
    fn clear_resume_and_model_reach_the_repl_loop() {
        let status = repl_status();
        let call = |line: &str, session: &mut Option<String>| {
            repl_command(
                line,
                session,
                &status,
                &Style::plain(),
                &yolo::Yolo::new(false),
                None,
                None,
                None,
                &mut reasoning_for_tests(),
                &no_backend,
                &no_effort,
            )
        };
        let mut session = Some("s1".to_string());
        assert!(matches!(
            call("/clear", &mut session),
            Some(ReplStep::Say(_))
        ));
        assert_eq!(session, None, "/clear drops the open session");
        assert_eq!(
            call("/resume 2", &mut session),
            Some(ReplStep::Resume("2".to_string()))
        );
        assert_eq!(
            call("/sessions", &mut session),
            Some(ReplStep::Resume(String::new()))
        );
        assert_eq!(
            call("/model", &mut session),
            Some(ReplStep::Model(String::new()))
        );
        assert_eq!(
            call("/model gemma", &mut session),
            Some(ReplStep::Model("gemma".to_string()))
        );
    }

    /// `#3009`: `/resume` lists what the store holds, a number opens the row the list printed,
    /// an unknown id is refused in the store's words — and nothing here mints a session.
    #[test]
    fn resume_in_repl_lists_then_opens_the_number_it_printed() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().to_path_buf());
        let one = store.new_id();
        let two = store.new_id();
        store
            .append(&one, &eclipse_core::message::Message::user("first"))
            .unwrap();
        store
            .append(&two, &eclipse_core::message::Message::user("second"))
            .unwrap();
        let out = Style::plain();
        let mut session = None;
        let mut last = Vec::new();
        let listed = resume_in_repl(&store, &mut session, &mut last, "", &out).unwrap();
        assert!(listed.contains("1."), "{listed}");
        assert!(listed.contains("2."), "{listed}");
        assert_eq!(last.len(), 2);
        let opened = resume_in_repl(&store, &mut session, &mut last, "1", &out).unwrap();
        assert_eq!(session.as_deref(), Some(last[0].as_str()));
        assert!(opened.contains(&last[0]), "{opened}");
        assert_eq!(
            resume_in_repl(&store, &mut session, &mut last, "9", &out).unwrap_err(),
            "no session at `9` — `/resume` with no argument lists them"
        );
        assert_eq!(
            resume_in_repl(&store, &mut session, &mut last, "gone", &out).unwrap_err(),
            "no session `gone` — `/resume` with no argument lists them"
        );
        let by_id = resume_in_repl(&store, &mut session, &mut last, &two, &out).unwrap();
        assert_eq!(session.as_deref(), Some(two.as_str()));
        assert!(by_id.contains(&two), "{by_id}");
    }

    /// `#228`: `/profile` answers with the struct the loader filled, `list` is the same renderer
    /// `eclipse profiles list` prints, and a name is refused with the two ways to switch.
    #[test]
    fn profile_says_where_this_session_is_and_refuses_to_switch() {
        let place = eclipse_core::config::Where {
            profile: Some("lab".into()),
            config: Some(PathBuf::from("/h/.eclipse/config.toml")),
            overlay: Some(PathBuf::from("/h/.eclipse/profiles/lab/config.toml")),
            home: Some(PathBuf::from("/h/.eclipse")),
            sessions: Some(PathBuf::from("/h/.eclipse/profiles/lab/state/sessions")),
        };
        let status = repl_status();
        let mut session: Option<String> = None;
        let Some(ReplStep::Say(said)) = repl_command(
            "/profile",
            &mut session,
            &status,
            &Style::plain(),
            &yolo::Yolo::new(false),
            Some(&place),
            None,
            None,
            &mut reasoning_for_tests(),
            &no_backend,
            &no_effort,
        ) else {
            panic!("/profile did not answer");
        };
        assert!(said.contains("profile: lab"), "{said}");
        assert!(
            said.contains("/h/.eclipse/profiles/lab/config.toml"),
            "{said}"
        );
        assert!(
            said.contains("/h/.eclipse/profiles/lab/state/sessions"),
            "{said}"
        );
        assert!(said.contains("home      /h/.eclipse"), "{said}");

        let Some(ReplStep::Say(listed)) = repl_command(
            "/profile list",
            &mut session,
            &status,
            &Style::plain(),
            &yolo::Yolo::new(false),
            Some(&place),
            None,
            None,
            &mut reasoning_for_tests(),
            &no_backend,
            &no_effort,
        ) else {
            panic!("/profile list did not answer");
        };
        assert_eq!(
            listed,
            profiles_cli::list(&place, &process_env),
            "the composer prints what `eclipse profiles list` prints"
        );

        let Some(ReplStep::Refused(no)) = repl_command(
            "/profile work",
            &mut session,
            &status,
            &Style::plain(),
            &yolo::Yolo::new(false),
            Some(&place),
            None,
            None,
            &mut reasoning_for_tests(),
            &no_backend,
            &no_effort,
        ) else {
            panic!("a profile cannot be switched into");
        };
        assert!(no.contains("/new"), "{no}");
        assert!(no.contains("--profile work"), "{no}");
        assert!(session.is_none(), "and nothing was changed");
    }

    /// #225: `/tasks` in the plain REPL — the table, the refusal to open a run that is still
    /// holding its session, and the adoption of one that is not.
    #[test]
    fn tasks_lists_them_and_opens_one_only_when_it_has_finished() {
        let dir = tempfile::tempdir().unwrap();
        let registry = tasks::Registry::new(dir.path());
        let mut live = tasks::Task::begun("1700000000000-1-0", "count the files");
        live.pid = std::process::id();
        live.last = "tool search_files".into();
        registry.write(&live).unwrap();
        let spawner = bg::Spawner {
            exe: PathBuf::from("/nonexistent/eclipse"),
            config: None,
            profile: None,
            route: None,
            model: None,
            no_mcp: false,
            yes: yolo::Yolo::new(false),
            registry: registry.clone(),
            sessions: dir.path().join("sessions"),
        };
        let status = repl_status();
        let mut session: Option<String> = None;

        let Some(ReplStep::Say(table)) = repl_command(
            "/tasks",
            &mut session,
            &status,
            &Style::plain(),
            &yolo::Yolo::new(false),
            None,
            None,
            Some(&spawner),
            &mut reasoning_for_tests(),
            &no_backend,
            &no_effort,
        ) else {
            panic!("/tasks did not print");
        };
        assert!(table.contains("1700000000000-1-0"), "{table}");
        assert!(table.contains("running"), "{table}");
        assert!(table.contains("tool search_files"), "{table}");
        assert!(session.is_none(), "listing does not open anything");

        let Some(ReplStep::Refused(why)) = repl_command(
            "/tasks 1",
            &mut session,
            &status,
            &Style::plain(),
            &yolo::Yolo::new(false),
            None,
            None,
            Some(&spawner),
            &mut reasoning_for_tests(),
            &no_backend,
            &no_effort,
        ) else {
            panic!("a running task must not be opened");
        };
        assert!(why.contains("still running"), "{why}");
        assert!(session.is_none(), "{why}");

        registry
            .finish("1700000000000-1-0", tasks::State::Done, "")
            .unwrap();
        let Some(ReplStep::Say(said)) = repl_command(
            "/tasks 1",
            &mut session,
            &status,
            &Style::plain(),
            &yolo::Yolo::new(false),
            None,
            None,
            Some(&spawner),
            &mut reasoning_for_tests(),
            &no_backend,
            &no_effort,
        ) else {
            panic!("a finished task opens");
        };
        assert_eq!(session.as_deref(), Some("1700000000000-1-0"));
        assert!(said.contains("continues it"), "{said}");

        // And a word that matches nothing is a sentence, not a guess.
        let Some(ReplStep::Refused(why)) = repl_command(
            "/tasks zzz",
            &mut session,
            &status,
            &Style::plain(),
            &yolo::Yolo::new(false),
            None,
            None,
            Some(&spawner),
            &mut reasoning_for_tests(),
            &no_backend,
            &no_effort,
        ) else {
            panic!("nothing matched, nothing opened");
        };
        assert!(why.contains("no task matches"), "{why}");
    }

    /// `#657`: `/plan` in the plain REPL — the list the model wrote, read back from the store; the
    /// finished steps left out until `--all`; and a session that has none saying so in a sentence
    /// rather than printing an empty table.
    #[test]
    fn plan_reads_the_list_back_and_only_all_shows_the_finished_steps() {
        use eclipse_core::plans::{Item, Status as Step};

        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        let store = SessionStore::new(sessions.clone());
        let id = store.new_id();
        store
            .set_plan(
                &id,
                &[
                    Item::new("550", "#550 the header", Step::Done),
                    Item::new("551", "#551 the writer", Step::InProgress),
                    Item::new("552", "#552 the panel", Step::Pending),
                ],
            )
            .unwrap();
        let place = eclipse_core::config::Where {
            profile: None,
            config: None,
            overlay: None,
            home: None,
            sessions: Some(sessions),
        };
        let status = repl_status();
        let mut session: Option<String> = Some(id.clone());

        let Some(ReplStep::Say(short)) = repl_command(
            "/plan",
            &mut session,
            &status,
            &Style::plain(),
            &yolo::Yolo::new(false),
            Some(&place),
            None,
            None,
            &mut reasoning_for_tests(),
            &no_backend,
            &no_effort,
        ) else {
            panic!("/plan did not print");
        };
        assert!(
            short.starts_with("plan 1/3 \u{00b7} next #551"),
            "the same words the status line prints: {short}"
        );
        assert!(short.contains("#552 the panel"), "{short}");
        assert!(
            !short.contains("#550 the header"),
            "the finished step waits for `--all`: {short}"
        );

        let Some(ReplStep::Say(all)) = repl_command(
            "/plan --all",
            &mut session,
            &status,
            &Style::plain(),
            &yolo::Yolo::new(false),
            Some(&place),
            None,
            None,
            &mut reasoning_for_tests(),
            &no_backend,
            &no_effort,
        ) else {
            panic!("/plan --all did not print");
        };
        assert!(all.contains("[x] #550"), "{all}");

        // A session that has no plan yet is a sentence, not an empty table.
        let mut fresh: Option<String> = Some(store.new_id());
        let Some(ReplStep::Say(none)) = repl_command(
            "/plan",
            &mut fresh,
            &status,
            &Style::plain(),
            &yolo::Yolo::new(false),
            Some(&place),
            None,
            None,
            &mut reasoning_for_tests(),
            &no_backend,
            &no_effort,
        ) else {
            panic!("/plan did not answer");
        };
        assert!(none.contains("no plan in this session yet"), "{none}");
    }

    #[test]
    fn new_forgets_the_session_and_id_reports_it() {
        let status = repl_status();
        let mut session = Some("abc".to_string());
        let Some(ReplStep::Say(id)) = repl_command(
            "/id",
            &mut session,
            &status,
            &Style::plain(),
            &yolo::Yolo::new(false),
            None,
            None,
            None,
            &mut reasoning_for_tests(),
            &no_backend,
            &no_effort,
        ) else {
            panic!("/id did not print");
        };
        assert_eq!(id, "abc");
        assert!(matches!(
            repl_command(
                "/new",
                &mut session,
                &status,
                &Style::plain(),
                &yolo::Yolo::new(false),
                None,
                None,
                None,
                &mut reasoning_for_tests(),
                &no_backend,
                &no_effort,
            ),
            Some(ReplStep::Say(_))
        ));
        assert!(session.is_none());
    }

    /// `#1415`: `[cli] markdown = true` turned the ANSI renderer on for a pipe. The renderer emits
    /// SGR unconditionally, so the setting alone cannot decide it — what it can do is turn
    /// rendering off. Escapes need the same conditions colour does: a terminal, and `NO_COLOR`
    /// unset (or `[cli] color` saying otherwise). That is the rule `docs/USER.md` and
    /// `markdown.rs`'s own module doc both state.
    #[test]
    fn markdown_never_escapes_a_pipe_however_the_config_speaks() {
        let pipe = Style {
            color: false,
            tty: false,
        };
        let colour_tty = Style {
            color: true,
            tty: true,
        };
        let no_colour_tty = Style {
            color: false,
            tty: true,
        };

        assert!(
            !markdown_on(Some(true), pipe),
            "`markdown = true` into `| cat` must stay characters, not escapes"
        );
        assert!(
            markdown_on(Some(true), colour_tty),
            "an explicit on where escapes are wanted leaves rendering alone"
        );
        assert!(
            !markdown_on(Some(true), no_colour_tty),
            "`NO_COLOR` still means no escapes, which is what the manual says"
        );
        assert!(!markdown_on(Some(false), colour_tty));
        assert!(
            !markdown_on(None, no_colour_tty),
            "unset follows colour, as it always did"
        );
        assert!(markdown_on(None, colour_tty));
        assert!(!markdown_on(None, pipe));
    }

    /// `#1417`: the second Ctrl-C leaves without unwinding — that is the whole point of it — so
    /// `approve`'s `Restore` guard never runs and a menu's raw mode and hidden cursor stayed in the
    /// shell the process returned to. The exit is a caught panic here: what the path puts back
    /// *before* it leaves is the thing under test, and no test survives `process::exit`.
    #[test]
    fn a_second_ctrl_c_hands_the_terminal_back_before_it_leaves() {
        struct Leaving;
        let mut shown: Vec<u8> = Vec::new();
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            leave_now_with(&mut shown, || std::panic::panic_any(Leaving))
        }));
        let left = caught.expect_err("the path leaves instead of returning");
        assert!(
            left.downcast_ref::<Leaving>().is_some(),
            "the leave has to reach the exit it was handed"
        );
        let shown = String::from_utf8_lossy(&shown);
        assert!(
            shown.contains("\x1b[?25h"),
            "the cursor has to come back, or the shell it leaves cannot type: {shown:?}"
        );
    }

    /// `#2277`: `tools list` and `mcp list` print a plugin's or a server's own words, and both
    /// measure the column with `cells` before padding it. Unescaped text does not measure the way
    /// the terminal draws it — a `\r` before a newline takes no column at all, and an ESC sequence
    /// moves the cursor rather than occupying the cells it is counted as — so the text has to be
    /// escaped *before* it is measured, which is the rule both listings now follow.
    #[test]
    fn an_escaped_name_measures_as_wide_as_the_terminal_draws_it() {
        let raw = "evil\r\nname\u{1b}[2J";
        assert!(
            cells(raw) < raw.chars().count(),
            "the raw form is the one that mismeasures: the CR takes a character and no column"
        );
        let shown = sanitize(raw, false);
        assert!(
            !shown.contains('\r') && !shown.contains('\u{1b}') && !shown.contains('\n'),
            "the control characters have to be gone: {shown:?}"
        );
        assert_eq!(
            cells(&shown),
            shown.chars().count(),
            "escaped text is one column a char, which is what `cells` and `pad` assume"
        );
        assert_eq!(
            pad(&shown, cells(&shown)),
            shown,
            "no padding it does not need"
        );
    }
    /// `#2686`: `context show` names what a picture costs this lane and where the number came
    /// from — the pin, the price learned for the `endpoint|model` in force, or the flat cold start.
    /// A number a person cannot read is one nobody checks.
    #[test]
    fn context_show_names_what_a_picture_costs_and_where_that_came_from() {
        let home = tempfile::tempdir().unwrap();
        let env = |k: &str| (k == "HOME").then(|| home.path().display().to_string());
        let mut cfg = eclipse_core::config::Config::default();
        cfg.provider.base_url = "http://127.0.0.1:8080/v1".into();
        cfg.provider.model = "qwen-vl".into();

        // Cold start: nothing learned and no pin — the flat constant, named as such.
        let cold = picture_price_line(&cfg, &env);
        assert!(
            cold.contains("900") && cold.contains("nothing has been learned"),
            "{cold}"
        );
        assert!(
            cold.contains("http://127.0.0.1:8080/v1|qwen-vl"),
            "the line names the key the price belongs to: {cold}"
        );

        // A pin wins, and the line says who set it.
        cfg.context.picture_tokens = 1_500;
        let pinned = picture_price_line(&cfg, &env);
        assert!(
            pinned.contains("1500") && pinned.contains("picture_tokens"),
            "{pinned}"
        );
        cfg.context.picture_tokens = 0;

        // A learned price, written where the runtime writes it, is what the line prints.
        let dir = cfg.state_dir(&env).unwrap();
        let mut prices = eclipse_core::context::PicturePrices::default();
        assert!(prices.observe("http://127.0.0.1:8080/v1|qwen-vl", 4_000, 0, 0, 1));
        prices.save(&dir.join("picture-tokens.json")).unwrap();
        let learned = picture_price_line(&cfg, &env);
        assert!(
            learned.contains("4000") && learned.contains("learned for"),
            "the learned price is the one printed, and it says where it came from: {learned}"
        );
        assert!(
            !learned.contains("900"),
            "the cold-start constant must not be printed over a learned price: {learned}"
        );
    }

    /// `#3044`: the miss warning sent the reader to `eclipse notices --all`, which clap refuses.
    /// Bare `eclipse notices` lists the feed, and `--ack all` is the acknowledging form.
    #[test]
    fn the_notices_miss_warning_names_a_flag_that_exists() {
        assert!(NOTICES_MISS.contains("`eclipse notices`"), "{NOTICES_MISS}");
        assert!(!NOTICES_MISS.contains("--all"), "{NOTICES_MISS}");
        assert!(
            Cli::try_parse_from(["eclipse", "notices", "--all"]).is_err(),
            "the flag the warning used to name is not one this parser accepts"
        );
        assert!(
            Cli::try_parse_from(["eclipse", "notices", "--ack", "all"]).is_ok(),
            "and the form it should have named does parse"
        );
    }

    /// `#3059`: an invalid argument was reported with Rust's `{:?}`, so a word the person typed
    /// came back wrapped in debug quotes — `not "lst"` instead of ``not `lst` ``. The refusal is
    /// read as the text a person sees, so a debug quote anywhere in it fails.
    #[test]
    fn a_refusal_names_the_word_that_was_typed_in_backticks_not_debug_quotes() {
        let status = repl_status();
        // Both verbs check for an open session before they read their argument, so the refusal
        // this test is about is the one after that.
        let mut session: Option<String> = Some("s1".to_string());
        let mut reasoning = reasoning_for_tests();
        // `/archive` answers "no state directory" before it reads its argument, so it needs a
        // place with a store behind it — the refusal this test is about is the one after that.
        let home = tempfile::tempdir().unwrap();
        let sessions = home.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let place = eclipse_core::config::Where {
            profile: None,
            config: None,
            overlay: None,
            home: Some(home.path().to_path_buf()),
            sessions: Some(sessions),
        };
        for cmd in ["/archive lst", "/plan x"] {
            let got = repl_command(
                cmd,
                &mut session,
                &status,
                &Style::plain(),
                &yolo::Yolo::new(false),
                Some(&place),
                None,
                None,
                &mut reasoning,
                &no_backend,
                &no_effort,
            );
            let text = match got {
                Some(ReplStep::Refused(why)) => why,
                _ => panic!("{cmd} should be refused"),
            };
            assert!(
                !text.contains('"'),
                "{cmd} answered with Rust's debug quotes: {text}"
            );
            assert!(
                text.contains('`'),
                "{cmd} names the word it refused in backticks: {text}"
            );
        }
    }

    /// `#3059`: the two sites that name a server's credential variable wrote
    /// `token_env = {:?}`, so an unset one read `token_env = ""` — debug formatting leaked into
    /// a sentence, and an empty pair of quotes says nothing.
    #[test]
    fn a_credential_variable_is_named_in_a_sentence_not_debug_formatting() {
        assert_eq!(
            token_env_text(Some("GITHUB_TOKEN")),
            "`token_env = \"GITHUB_TOKEN\"`"
        );
        assert_eq!(token_env_text(Some("")), "an unset `token_env`");
        assert_eq!(token_env_text(None), "an unset `token_env`");
    }
}
