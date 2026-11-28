mod markdown;
mod repl;
mod ui;

use agent_core::cancel::Cancel;
use agent_core::config::{self, process_env, Config};
use agent_core::message::Role;
use agent_core::runtime::{Agent, AgentEvent};
use agent_core::session::{now_ms, AutoPrune, ExportFormat, SessionStore, PRUNE_CONFIRM_ABOVE};
use agent_core::tools::{AllowAll, Approver};
use agent_core::Error;
use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use clap::{Parser, Subcommand};
use std::io::{BufRead, Read, Write};
use std::path::PathBuf;
use ui::{format_utc, sanitize, EventPrinter, Style};

#[derive(Parser)]
#[command(
    name = "rust-agent",
    version,
    about = "Self-hosted personal AI assistant"
)]
struct Cli {
    /// Path to config file (default: $XDG_CONFIG_HOME/rust-agent/config.toml)
    #[arg(long, global = true, env = "RUST_AGENT_CONFIG")]
    config: Option<PathBuf>,
    /// Resume this session in the interactive REPL
    #[arg(long, short = 's')]
    session: Option<String>,
    /// Auto-approve tools whose policy is "ask" (dangerous)
    #[arg(long, short = 'y', global = true)]
    yes: bool,
    #[command(subcommand)]
    command: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run a single prompt and print the reply ("-" reads the prompt from stdin)
    Run {
        prompt: Vec<String>,
        /// Continue an existing session
        #[arg(long, short = 's')]
        session: Option<String>,
    },
    /// Manage configuration
    Config {
        #[command(subcommand)]
        action: ConfigCmd,
    },
    /// Inspect stored sessions
    Sessions {
        #[command(subcommand)]
        action: SessionsCmd,
    },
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
}

#[derive(Subcommand)]
enum SessionsCmd {
    /// List sessions, newest first
    List,
    /// Print a session transcript
    Show { id: String },
    /// Delete a session (its transcript, title and memory)
    Delete { id: String },
    /// Give a session a title, shown by `sessions list` and the dashboard
    Rename { id: String, title: String },
    /// Delete old sessions (and their titles and memory) by age and/or count. Limits default to
    /// `sessions.retention_keep_days` / `retention_keep_count`; 0 disables a limit.
    Prune {
        /// Delete sessions whose last activity is older than N days
        #[arg(long)]
        keep_days: Option<u64>,
        /// Keep only the newest N sessions
        #[arg(long)]
        keep_count: Option<usize>,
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

/// Asks on the terminal before running a gated tool.
struct TtyApprover {
    style: Style,
}

#[async_trait]
impl Approver for TtyApprover {
    async fn approve(&self, tool: &str, summary: &str) -> bool {
        let prompt = format!(
            "{} {} {} [y/N] ",
            self.style.yellow("?"),
            self.style
                .bold(&format!("Allow {}:", sanitize(tool, false))),
            sanitize(summary, false)
        );
        tokio::task::spawn_blocking(move || {
            let mut err = std::io::stderr();
            let _ = write!(err, "{prompt}");
            let _ = err.flush();
            let mut line = String::new();
            std::io::stdin().lock().read_line(&mut line).is_ok()
                && matches!(line.trim().to_lowercase().as_str(), "y" | "yes")
        })
        .await
        .unwrap_or(false)
    }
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
        AutoPrune::Pruned { removed, failed } => {
            let mut line = format!("{} removed {removed} old session(s)", style.dim("auto-prune:"));
            if *failed > 0 {
                line.push_str(&format!(" ({failed} could not be deleted)"));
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

/// What one prompt produced.
enum PromptOutcome {
    Replied(String),
    /// Ctrl-C stopped the run before it finished. The prompt stays in the session, so
    /// asking again (or a follow-up) continues the same conversation.
    Cancelled,
}

/// Cancel the current run on Ctrl-C; a second Ctrl-C exits immediately (a run whose tool
/// ignores cancellation must never trap the terminal).
fn watch_for_interrupt(cancel: Cancel) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_err() {
            return;
        }
        cancel.cancel();
        if tokio::signal::ctrl_c().await.is_ok() {
            std::process::exit(130);
        }
    })
}

async fn run_prompt(
    agent: &Agent,
    session: Option<&str>,
    prompt: &str,
    yes: bool,
) -> Result<PromptOutcome> {
    let err_style = Style::for_stderr();
    let printer = EventPrinter::new(err_style).with_markdown(Style::for_stdout().color);
    let sink = |e: AgentEvent| printer.handle(&e);
    let cancel = Cancel::new();
    let watcher = watch_for_interrupt(cancel.clone());
    let result = if yes {
        agent
            .run_cancellable(session, prompt, &AllowAll, &sink, &cancel)
            .await
    } else {
        let approver = TtyApprover { style: err_style };
        agent
            .run_cancellable(session, prompt, &approver, &sink, &cancel)
            .await
    };
    watcher.abort();
    printer.finish();
    match result {
        Ok(run) => Ok(PromptOutcome::Replied(run.session_id)),
        Err(Error::Cancelled) => Ok(PromptOutcome::Cancelled),
        Err(e) => Err(e.into()),
    }
}

async fn repl(agent: Agent, mut session: Option<String>, yes: bool) -> Result<()> {
    let out = Style::for_stdout();
    eprintln!(
        "{} {}",
        out.bold("rust-agent"),
        out.dim("— /help for commands, /exit to quit")
    );
    let mut reader = repl::LineReader::detect(repl::history_path(&process_env));
    let plain_prompt = format!("{} ", out.cyan("you>"));
    loop {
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
        match line {
            "" => continue,
            "/exit" | "/quit" => break,
            "/help" => {
                println!("/new   start a new session\n/id    show current session id\n/exit  quit");
                continue;
            }
            "/new" => {
                session = None;
                println!("{}", out.dim("new session"));
                continue;
            }
            "/id" => {
                println!("{}", session.as_deref().unwrap_or("(none yet)"));
                continue;
            }
            _ if line.starts_with('/') => {
                println!("{}", out.yellow("unknown command; try /help"));
                continue;
            }
            _ => {}
        }
        // Fix the id up front so a failed first turn can be retried in the same session.
        let id = session
            .get_or_insert_with(|| agent.store().new_id())
            .clone();
        match run_prompt(&agent, Some(&id), line, yes).await {
            Ok(PromptOutcome::Replied(id)) => session = Some(id),
            // Ctrl-C: the prompt stays in the session (it is not deleted), so the next
            // thing typed continues the same conversation.
            Ok(PromptOutcome::Cancelled) => {
                println!("{}", out.dim("[cancelled]"));
            }
            Err(e) => eprintln!("{} {e:#}", out.red("error:")),
        }
    }
    Ok(())
}

fn config_target(cli: &Cli) -> Result<PathBuf> {
    match &cli.config {
        Some(p) => Ok(p.clone()),
        None => config::config_path(&process_env)
            .context("cannot determine config path: HOME is not set"),
    }
}

async fn real_main() -> Result<()> {
    let cli = Cli::parse();
    let style = Style::for_stdout();
    match &cli.command {
        Some(Cmd::Config { action }) => match action {
            ConfigCmd::Init { force } => {
                let path = config_target(&cli)?;
                config::write_starter_config(&path, *force)?;
                println!("{} {}", style.green("wrote"), path.display());
                println!("Edit it to set provider.base_url and provider.model.");
                println!(
                    "A random dashboard login token was saved as web.auth_token \
                     (it is never printed; read it from that file)."
                );
            }
            ConfigCmd::Path => println!("{}", config_target(&cli)?.display()),
            ConfigCmd::Show => {
                let cfg = Config::load(cli.config.as_deref())?;
                print!("{}", cfg.to_toml_redacted()?);
            }
        },
        Some(Cmd::Sessions { action }) => {
            let cfg = Config::load(cli.config.as_deref())?;
            let store = SessionStore::new(cfg.sessions_dir(&process_env)?);
            match action {
                SessionsCmd::List => {
                    let list = store.list()?;
                    if list.is_empty() {
                        println!("no sessions in {}", store.dir().display());
                    }
                    for s in list {
                        println!(
                            "{}  {}  {:>3} msgs  {}",
                            style.cyan(&s.id),
                            style.dim(&format_utc(s.updated_ms)),
                            s.messages,
                            sanitize(s.label(), false)
                        );
                    }
                }
                SessionsCmd::Delete { id } => {
                    store.delete(id)?;
                    println!("{} session {id}", style.green("deleted"));
                }
                SessionsCmd::Prune {
                    keep_days,
                    keep_count,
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
                    let doomed = store.prune_candidates(days, count, now_ms())?;
                    if doomed.len() > PRUNE_CONFIRM_ABOVE && !*force {
                        bail!(
                            "{} sessions would be deleted; nothing was removed \
                             (re-run with --force to confirm)",
                            doomed.len()
                        );
                    }
                    let mut removed = 0;
                    for id in &doomed {
                        match store.delete(id) {
                            Ok(()) => removed += 1,
                            Err(e) => eprintln!("{} {id}: {e}", style.yellow("skipped")),
                        }
                    }
                    println!("{} {removed} session(s)", style.green("pruned"));
                }
                SessionsCmd::Rename { id, title } => {
                    store.rename(id, title)?;
                    println!("{} session {id}", style.green("renamed"));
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
                SessionsCmd::Show { id } => {
                    for m in store.load(id)? {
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
                            println!(
                                "\n{}",
                                style.dim(&format!(
                                    "memory (model-written and approximate, not the transcript; \
                                     covers the first {} turn(s), {} message(s); saved {}):",
                                    m.covered_turns,
                                    m.covered_messages,
                                    format_utc(m.generated_at_ms)
                                ))
                            );
                            println!("{}", sanitize(&m.summary, true));
                        }
                        Ok(Some(_)) | Err(_) => eprintln!(
                            "{} memory file for session {id} is invalid and is ignored",
                            style.yellow("warning:")
                        ),
                    }
                }
            }
        }
        Some(Cmd::Run { prompt, session }) => {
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
            let cfg = Config::load(cli.config.as_deref())?;
            let agent = Agent::from_config(&cfg)?;
            startup_auto_prune(&cfg, session.as_deref());
            if let PromptOutcome::Cancelled =
                run_prompt(&agent, session.as_deref(), &text, cli.yes).await?
            {
                eprintln!("{}", style.dim("[cancelled]"));
                std::process::exit(130);
            }
        }
        None => {
            let cfg = Config::load(cli.config.as_deref())?;
            let agent = Agent::from_config(&cfg)?;
            startup_auto_prune(&cfg, cli.session.as_deref());
            repl(agent, cli.session.clone(), cli.yes).await?;
        }
    }
    Ok(())
}

#[tokio::main]
async fn main() {
    if let Err(e) = real_main().await {
        eprintln!("{} {e:#}", Style::for_stderr().red("error:"));
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn auto_prune_reports_say_what_happened_and_why_nothing_did() {
        let plain = Style { color: false };
        assert_eq!(auto_prune_report(&AutoPrune::Nothing, plain), None);
        let pruned = auto_prune_report(
            &AutoPrune::Pruned {
                removed: 3,
                failed: 1,
            },
            plain,
        )
        .unwrap();
        assert!(pruned.contains("removed 3 old session(s)") && pruned.contains("1 could not"));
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
        let cli = Cli::try_parse_from(["rust-agent", "run", "hello", "world", "-y"]).unwrap();
        assert!(cli.yes);
        assert!(
            matches!(cli.command, Some(Cmd::Run { prompt, .. }) if prompt == ["hello", "world"])
        );
    }
}
