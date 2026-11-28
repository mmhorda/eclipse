mod ui;

use agent_core::config::{self, process_env, Config};
use agent_core::message::Role;
use agent_core::runtime::{Agent, AgentEvent};
use agent_core::session::SessionStore;
use agent_core::tools::{AllowAll, Approver};
use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use clap::{Parser, Subcommand};
use std::io::{BufRead, Read, Write};
use std::path::PathBuf;
use ui::{clip, format_utc, sanitize, Style};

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

fn print_event(style: Style, event: &AgentEvent) {
    match event {
        AgentEvent::ToolCall { name, arguments } => {
            eprintln!(
                "{}",
                style.dim(&format!("→ {name}({})", clip(arguments, 100)))
            );
        }
        AgentEvent::ToolResult {
            output, is_error, ..
        } => {
            let line = format!("  {}", clip(output, 100));
            eprintln!(
                "{}",
                if *is_error {
                    style.red(&line)
                } else {
                    style.dim(&line)
                }
            );
        }
        AgentEvent::Message(_) => {}
    }
}

async fn run_prompt(
    agent: &Agent,
    session: Option<&str>,
    prompt: &str,
    yes: bool,
) -> Result<String> {
    let err_style = Style::for_stderr();
    let sink = move |e: AgentEvent| print_event(err_style, &e);
    let result = if yes {
        agent.run(session, prompt, &AllowAll, &sink).await?
    } else {
        let approver = TtyApprover { style: err_style };
        agent.run(session, prompt, &approver, &sink).await?
    };
    println!("{}", sanitize(&result.reply, true));
    Ok(result.session_id)
}

async fn repl(agent: Agent, mut session: Option<String>, yes: bool) -> Result<()> {
    let out = Style::for_stdout();
    eprintln!(
        "{} {}",
        out.bold("rust-agent"),
        out.dim("— /help for commands, /exit to quit")
    );
    let stdin = std::io::stdin();
    loop {
        print!("{} ", out.cyan("you>"));
        std::io::stdout().flush()?;
        let mut line = String::new();
        if stdin.lock().read_line(&mut line)? == 0 {
            println!();
            break;
        }
        let line = line.trim();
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
            Ok(id) => session = Some(id),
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
                            s.preview
                        );
                    }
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
            run_prompt(&agent, session.as_deref(), &text, cli.yes).await?;
        }
        None => {
            let cfg = Config::load(cli.config.as_deref())?;
            let agent = Agent::from_config(&cfg)?;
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
    fn parses_run_and_global_flags() {
        let cli = Cli::try_parse_from(["rust-agent", "run", "hello", "world", "-y"]).unwrap();
        assert!(cli.yes);
        assert!(
            matches!(cli.command, Some(Cmd::Run { prompt, .. }) if prompt == ["hello", "world"])
        );
    }
}
