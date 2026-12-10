//! `#505`: what the loaders complained about, in one answer.
//!
//! Every manifest, skill and plugin warning this build produces used to exist only on stderr: the
//! CLI printed it at startup and nobody else ever saw it. `doctor` was the only other consumer, and
//! a dashboard user has no reason to run a command in another window. This module is the answer
//! both read — one `Report` with one shape, so the panes and the terminal cannot disagree about what
//! is wrong.
//!
//! It is deliberately a *collection* and not a second implementation: the plugin problems are the
//! ones `plugins::load` produced, the broken skills are the ones `skills::discover` marked, the skill
//! notes are `context_files`' own budget notes. A problem that is not produced by a loader cannot
//! appear here, which is what keeps the list honest.
//!
//! Re-reading the loaders is cheap — they are file walks, no process — and it is what makes the
//! report live: a fixed skill disappears from the next `GET /api/problems` with nothing to reload.

use crate::config::{Config, EnvFn};
use std::path::PathBuf;

/// What kind of thing complained. The dashboard groups by this, and a person reads the group name
/// before the sentence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A `plugin.toml` that did not parse, a plugin that could not be enabled, an MCP server a
    /// manifest declared and could not start.
    Plugin,
    /// A `SKILL.md` that is missing its frontmatter, has no description, or is unreadable.
    Skill,
    /// The context a request is built from: a file that could not be read, a skills index that had
    /// to drop entries to fit its budget (`#350`).
    Context,
    /// The configuration itself — a route that is not a route, a value that is the wrong type.
    Config,
    /// The external memory bank (`#802`): a retain that did not land. A run never fails because of
    /// it, so this is the one place the failure is visible.
    Memory,
}

impl Kind {
    /// The word the dashboard shows, and the one `eclipse doctor` prints.
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Plugin => "plugin",
            Kind::Skill => "skill",
            Kind::Context => "context",
            Kind::Config => "config",
            Kind::Memory => "memory",
        }
    }
}

/// One complaint, with where it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub kind: Kind,
    pub text: String,
    /// The file or directory the complaint is about, when the loader named one.
    pub path: Option<PathBuf>,
}

impl Problem {
    pub fn new(kind: Kind, text: impl Into<String>) -> Self {
        Self {
            kind,
            text: text.into(),
            path: None,
        }
    }

    pub fn at(mut self, path: impl Into<PathBuf>) -> Self {
        self.path = Some(path.into());
        self
    }
}

/// Everything the loaders said, and what they looked at.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    pub problems: Vec<Problem>,
    /// The things that loaded cleanly, by their own names — so an empty list is visibly "nothing
    /// found" rather than "nothing checked". `plugin:seeing`, `skill:deploy`, `context:USER.md`.
    pub checked: Vec<String>,
}

impl Report {
    pub fn is_empty(&self) -> bool {
        self.problems.is_empty()
    }

    /// Count by kind, for the readout.
    pub fn count(&self, kind: Kind) -> usize {
        self.problems.iter().filter(|p| p.kind == kind).count()
    }

    /// The one line a front shows when there is nothing to say.
    pub fn summary(&self) -> String {
        if self.problems.is_empty() {
            format!(
                "nothing to fix — {} thing(s) checked and all of them loaded",
                self.checked.len()
            )
        } else {
            // `#1407`: the total counts a failed retain (`Kind::Memory`), so the breakdown has to
            // as well — otherwise one memory problem reads "1 problem(s): 0, 0, 0, 0".
            let memory = self.count(Kind::Memory);
            format!(
                "{} problem(s): {} plugin, {} skill, {} context, {} config, {} memory",
                self.problems.len(),
                self.count(Kind::Plugin),
                self.count(Kind::Skill),
                self.count(Kind::Context),
                self.count(Kind::Config),
                memory
            )
        }
    }
}

/// Ask the loaders what they think, the same way a run does.
///
/// The order is the one the agent uses: plugins first (they carry skills and prompts), then the
/// skills roots, then the context that is assembled from both. The plugin tools are asked for too,
/// which starts the MCP servers the manifests name (#766); a pane that cannot see a down server is not better than no pane.
pub fn collect(cfg: &Config, env: EnvFn) -> Report {
    let workspace = cfg.workspace_root(env);
    let plugin_dirs = cfg.plugins_dirs(env);
    let loaded = crate::plugins::load(&plugin_dirs, &cfg.plugins.enabled)
        .with_scripts_dir(cfg.scripts_dir(env))
        .with_mcp(crate::plugins::McpSettings::from_config(cfg))
        // `#975`: every other root above comes from the env this report was handed, and the
        // token directory is derived from `state_dir` — so it comes from the same env. Reading
        // the process's own `HOME` would report on a store nobody asked about (`#949`).
        .with_config_mcp_env(cfg, env);
    let mut report = Report::default();

    // What was *searched* is part of the answer: "nothing to fix" over zero directories is a
    // different statement from "nothing to fix" over four, and only one of them is reassuring.
    for dir in &plugin_dirs {
        report
            .checked
            .push(format!("plugin dir: {}", dir.display()));
    }
    for problem in &loaded.problems {
        report
            .problems
            .push(Problem::new(Kind::Plugin, problem.clone()));
    }
    // The plugin tools are asked for too: a rejected [[tool]] or a server that would not start is
    // the one honest answer about what is not loaded. The MCP start is the price of an honest report.
    let (_tools, tool_problems) = loaded.tools(&workspace, 1024, &[]);
    for problem in tool_problems {
        report.problems.push(Problem::new(Kind::Plugin, problem));
    }
    for plugin in &loaded.plugins {
        report.checked.push(format!("plugin:{}", plugin.name));
    }

    let roots = crate::skills::roots_for(cfg, env, &loaded, &workspace);
    for root in &roots {
        report
            .checked
            .push(format!("skill root: {}", root.dir.display()));
    }
    let skills = crate::skills::discover(&roots);
    for problem in &skills.problems {
        report
            .problems
            .push(Problem::new(Kind::Skill, problem.clone()));
    }
    for broken in skills.broken() {
        // The loader keeps a broken skill as a `Found` with its reason, which is the thing a person
        // needs: the file and the sentence. A broken skill is never silently absent from the count.
        let why = match &broken.state {
            Ok(_) => continue,
            Err(why) => why.clone(),
        };
        report.problems.push(
            Problem::new(Kind::Skill, format!("{}: {why}", broken.name)).at(broken.path.clone()),
        );
    }
    for (found, _) in skills.active() {
        report.checked.push(format!("skill:{}", found.name));
    }
    for shadowed in skills.found.iter().filter(|f| !f.shadows.is_empty()) {
        report.checked.push(format!(
            "skill:{} (won the name in {})",
            shadowed.name,
            shadowed.dir.display()
        ));
    }

    let ctx = crate::context_files::for_config(cfg, env, &loaded);
    // The context-file notes (a file that could not be read, a layer that was dropped to fit the
    // budget) are the loader's own words for what is wrong with the prompt; the CLI warns about
    // these and the pane must not skip them (#750).
    for note in &ctx.notes {
        report
            .problems
            .push(Problem::new(Kind::Context, note.clone()));
    }
    // `skill_notes` begins with the skills report's own problems and adds one line per broken
    // skill — both already reported above as `Kind::Skill`, which is why every broken skill used to
    // appear twice under two headings and the summary line counted it twice (#772). What is left
    // after that filter is the index's own note: the skills dropped to stay under the budget, which
    // nothing else says.
    for note in &ctx.skill_notes {
        let duplicate = skills.problems.contains(note)
            || (note.starts_with("skill `")
                && note.contains("is broken and left out of the index"));
        if duplicate {
            continue;
        }
        report
            .problems
            .push(Problem::new(Kind::Context, note.clone()));
    }
    // The context layers are what an agent's prompt is built from, so "checked" names them the way
    // `context show` does: the file, not the internal type.
    for layer in ctx
        .instructions
        .iter()
        .chain(ctx.user.iter())
        .chain(ctx.memory.iter())
    {
        report
            .checked
            .push(format!("context:{}", layer.path.display()));
    }

    // `#509`: declared bots with an unknown adapter, or a Telegram adapter whose token variable is
    // absent/unset, are reported here rather than crashing startup — the web tab still opens.
    for (name, bot) in &cfg.bots {
        report.checked.push(format!("bot:{name}"));
        let Some(adapter) = bot.adapter.as_deref() else {
            continue;
        };
        if !crate::config::BOT_ADAPTERS.contains(&adapter) {
            report.problems.push(Problem::new(
                Kind::Config,
                format!(
                    "bots.{name}: unknown adapter {adapter:?} (supported: {})",
                    crate::config::BOT_ADAPTERS.join(", ")
                ),
            ));
            continue;
        }
        if adapter == "telegram" {
            match bot.token_env.as_deref() {
                None => report.problems.push(Problem::new(
                    Kind::Config,
                    format!(
                        "bots.{name}: adapter = \"telegram\" has no `token_env` — put the bot \
                         token in `.env` and name the variable in `token_env`"
                    ),
                )),
                Some(var) if cfg.bot_token(env, bot).is_none() => {
                    report.problems.push(Problem::new(
                        Kind::Config,
                        format!(
                            "bots.{name}: `token_env = \"{var}\"` is not set in `.env` or the \
                             environment — the Telegram adapter will not start"
                        ),
                    ))
                }
                Some(_) => {}
            }
        }
    }

    // `#802`: a retain that did not land is a line here and nowhere else — the run it belonged to
    // answered normally. The file was written by the run that tried, so this reports the last
    // attempt rather than inventing one, and a profile with no bank never opens it.
    if cfg.memory.backend == crate::config::MemoryBackend::Hindsight
        && cfg.memory.bank_retain == crate::config::RetainWhen::Settled
    {
        if let Ok(state) = cfg.state_dir(env) {
            if let Some(retain) = crate::memory_bank::RetainReport::read(&state) {
                if !retain.ok {
                    report
                        .problems
                        .push(Problem::new(Kind::Memory, retain.line()));
                }
            }
        }
    }

    report
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config_with(home: &std::path::Path) -> Config {
        let env = [("HOME".to_string(), home.display().to_string())];
        let lookup = move |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        Config::load_with_profile(None, None, &lookup).expect("a config")
    }

    #[test]
    fn a_directory_that_is_not_there_is_not_a_problem() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join(".eclipse")).unwrap();
        let cfg = config_with(&home);
        let env = [("HOME".to_string(), home.display().to_string())];
        let lookup = move |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        let report = collect(&cfg, &lookup);
        assert!(
            report.is_empty(),
            "an empty install has nothing to fix: {:?}",
            report.problems
        );
        assert!(report.summary().contains("nothing to fix"));
        assert!(
            report.checked.iter().any(|c| c.starts_with("skill root:")),
            "the readout says what was searched, even when it found nothing: {:?}",
            report.checked
        );
    }

    /// `#772`: one malformed `SKILL.md` was reported twice — as `Kind::Skill` and again as
    /// `Kind::Context`, because `skill_notes` begins with the very problems the report already
    /// holds and adds a second sentence per broken skill.
    #[test]
    fn a_broken_skill_is_reported_once() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let config_dir = home.join(".eclipse");
        std::fs::create_dir_all(config_dir.join("skills/broken")).unwrap();
        std::fs::write(
            config_dir.join("skills/broken/SKILL.md"),
            "just some text with no frontmatter\n",
        )
        .unwrap();
        let cfg = config_with(&home);
        let env = [("HOME".to_string(), home.display().to_string())];
        let lookup = move |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        let report = collect(&cfg, &lookup);
        assert_eq!(
            report.count(Kind::Skill),
            1,
            "one broken skill is one problem: {:?}",
            report.problems
        );
        assert!(
            !report
                .problems
                .iter()
                .any(|p| p.kind == Kind::Context && p.text.contains("broken")),
            "the same cause must not also arrive as a context note: {:?}",
            report.problems
        );
    }

    #[test]
    fn a_broken_skill_and_a_broken_manifest_both_appear() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let config_dir = home.join(".eclipse");
        std::fs::create_dir_all(config_dir.join("skills/broken")).unwrap();
        // No frontmatter at all: the loader's own refusal, not one invented here.
        std::fs::write(
            config_dir.join("skills/broken/SKILL.md"),
            "just some text with no frontmatter\n",
        )
        .unwrap();
        // An unenabled plugin with a broken manifest stays quiet on purpose (`plugins::load`: not
        // the user's problem until they enable it) — so it is enabled here, which is the state in
        // which a person would be looking at the dashboard and wondering why it did nothing.
        std::fs::write(
            config_dir.join("config.toml"),
            "[plugins]\nenabled = [\"bad\"]\n",
        )
        .unwrap();
        std::fs::create_dir_all(config_dir.join("plugins/bad")).unwrap();
        std::fs::write(config_dir.join("plugins/bad/plugin.toml"), "name = \n").unwrap();

        let cfg = config_with(&home);
        let env = [("HOME".to_string(), home.display().to_string())];
        let lookup = move |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        let report = collect(&cfg, &lookup);
        assert!(
            report.count(Kind::Skill) >= 1,
            "the broken skill is reported: {:?}",
            report.problems
        );
        assert!(
            report.count(Kind::Plugin) >= 1,
            "the broken manifest is reported: {:?}",
            report.problems
        );
        let summary = report.summary();
        assert!(summary.contains("skill"), "{summary}");
        assert!(summary.contains("plugin"), "{summary}");
        // Fix it, and it goes away with no reload: the report is a re-read, not a cache.
        std::fs::write(
            config_dir.join("skills/broken/SKILL.md"),
            "---\nname: broken\ndescription: now valid\n---\n\nbody\n",
        )
        .unwrap();
        std::fs::write(
            config_dir.join("plugins/bad/plugin.toml"),
            "name = \"bad\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        let after = collect(&cfg, &lookup);
        assert!(
            after.is_empty(),
            "both are gone once fixed: {:?}",
            after.problems
        );
    }

    #[test]
    fn a_kind_says_the_word_the_dashboard_groups_by() {
        assert_eq!(Kind::Plugin.as_str(), "plugin");
        assert_eq!(Kind::Skill.as_str(), "skill");
        assert_eq!(Kind::Context.as_str(), "context");
        assert_eq!(Kind::Config.as_str(), "config");
    }

    /// `#1407`: a failed retain is a problem the total counts, and a breakdown that leaves it out
    /// prints "1 problem(s): 0 plugin, 0 skill, 0 context, 0 config" — the one thing that is wrong
    /// nowhere on the line. `[memory] backend = "hindsight"` with `bank_retain = "settled"` is
    /// exactly the state that produces it.
    #[test]
    fn the_summary_names_the_memory_problem_it_counted() {
        let report = Report {
            problems: vec![Problem::new(
                Kind::Memory,
                "the last retain did not land: 500 from the bank",
            )],
            checked: vec!["plugin:seeing".to_string()],
        };
        assert_eq!(
            report.summary(),
            "1 problem(s): 0 plugin, 0 skill, 0 context, 0 config, 1 memory"
        );
    }

    #[test]
    fn a_telegram_bot_without_a_resolved_token_variable_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let config_dir = home.join(".eclipse");
        std::fs::create_dir_all(&config_dir).unwrap();
        let env = [("HOME".to_string(), home.display().to_string())];
        let lookup = move |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());

        // Unknown adapter and Telegram bot missing token_env are both reported.
        std::fs::write(
            config_dir.join("config.toml"),
            "[bots.nox]\nadapter = \"telegram\"\n\n[bots.ghost]\nadapter = \"carrier-pigeon\"\n",
        )
        .unwrap();
        let cfg = config_with(&home);
        let report = collect(&cfg, &lookup);
        assert!(
            report.problems.iter().any(|p| p.kind == Kind::Config
                && p.text.contains("nox")
                && p.text.contains("token_env")),
            "telegram bot without token_env must be reported: {:?}",
            report.problems
        );
        assert!(
            report.problems.iter().any(|p| p.kind == Kind::Config
                && p.text.contains("ghost")
                && p.text.contains("carrier-pigeon")),
            "unknown adapter must be reported: {:?}",
            report.problems
        );

        // With token_env set to an unset variable, the missing variable is named.
        std::fs::write(
            config_dir.join("config.toml"),
            "[bots.nox]\nadapter = \"telegram\"\ntoken_env = \"NOX_TG_TOKEN\"\n",
        )
        .unwrap();
        let cfg = config_with(&home);
        let report = collect(&cfg, &lookup);
        assert!(
            report
                .problems
                .iter()
                .any(|p| p.kind == Kind::Config && p.text.contains("NOX_TG_TOKEN")),
            "unset token_env variable must be reported: {:?}",
            report.problems
        );

        // Once the variable is set in .env, the problem disappears.
        std::fs::write(config_dir.join(".env"), "NOX_TG_TOKEN=12345:abc\n").unwrap();
        let cfg = config_with(&home);
        let report = collect(&cfg, &lookup);
        assert!(
            report.is_empty(),
            "resolved token_env clears the problem: {:?}",
            report.problems
        );
    }

    /// #766: `tools()` is what the registry hears, so a rejected tool or a server that would not
    /// start must appear here — the pane must not say "everything is loaded" over a down server.
    #[test]
    fn the_report_contains_mcp_start_failures_and_rejected_tools() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let config_dir = home.join(".eclipse");
        std::fs::create_dir_all(config_dir.join("plugins/nocmd")).unwrap();
        std::fs::write(
            config_dir.join("plugins/nocmd/plugin.toml"),
            "name = \"nocmd\"\nversion = \"0.1.0\"\ndescription = \"t\"\n[[tool]]\nname = \"x\"\ndescription = \"d\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(config_dir.join("plugins/bad")).unwrap();
        std::fs::write(
            config_dir.join("plugins/bad/plugin.toml"),
            "name = \"bad\"\nversion = \"0.1.0\"\ndescription = \"t\"\n[[mcp]]\nname = \"bad\"\ncommand = \"sh\"\nargs = [\"-c\", \"exit 1\"]\n",
        )
        .unwrap();
        std::fs::write(
            config_dir.join("config.toml"),
            "[plugins]\nenabled = [\"nocmd\", \"bad\"]\n",
        )
        .unwrap();

        let cfg = config_with(&home);
        let env = [("HOME".to_string(), home.display().to_string())];
        let lookup = move |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        let report = collect(&cfg, &lookup);
        let plugin: Vec<&str> = report
            .problems
            .iter()
            .filter(|p| p.kind == Kind::Plugin)
            .map(|p| p.text.as_str())
            .collect();
        assert!(
            plugin.iter().any(|t| t.contains("no `command`")),
            "a rejected tool is reported: {plugin:?}"
        );
        assert!(
            plugin.iter().any(|t| t.contains("bad")),
            "a failed MCP start is reported: {plugin:?}"
        );
    }

    /// #750 (part 1, the report side): a context file the loader could not read is a Context
    /// problem in the pane.
    #[test]
    fn a_non_utf8_context_file_shows_up_as_a_context_problem() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let memory = home.join(".eclipse/memory");
        std::fs::create_dir_all(&memory).unwrap();
        std::fs::write(memory.join("USER.md"), b"\xff\xfe garbage").unwrap();

        let cfg = config_with(&home);
        let env = [("HOME".to_string(), home.display().to_string())];
        let lookup = move |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        let report = collect(&cfg, &lookup);
        assert!(
            report
                .problems
                .iter()
                .any(|p| p.kind == Kind::Context && p.text.contains("not valid UTF-8")),
            "{report:?}"
        );
    }
    /// `#975`: the report describes the environment it was handed. The MCP token directory is
    /// derived from `state_dir`, which `HOME` decides — so a fake environment with a planted
    /// credential must be the directory read. The planted file carries no access token, and
    /// `start` refuses it *by path*: that sentence is the proof of whose home was consulted.
    #[test]
    fn the_report_reads_the_mcp_token_dir_of_the_environment_it_was_given() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("fake-home");
        let tokens = home.join(".eclipse/state/mcp-tokens");
        std::fs::create_dir_all(&tokens).unwrap();
        std::fs::write(
            tokens.join("ha.json"),
            r#"{"access_token":"","token_endpoint":"http://127.0.0.1:1/token","client_id":"x"}"#,
        )
        .unwrap();
        let cfg = Config::from_toml_str(
            "[[mcp]]\nname = \"ha\"\ntransport = \"http\"\nurl = \"http://127.0.0.1:1/mcp\"\n\
             auth = \"oauth\"\n",
        )
        .unwrap();
        let env = [("HOME".to_string(), home.display().to_string())];
        let lookup = |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        let report = collect(&cfg, &lookup);
        let text = format!("{:?}", report.problems);
        assert!(
            text.contains(&tokens.join("ha.json").display().to_string()),
            "the planted credential is the one read: {text}"
        );
        assert!(
            !text.contains("there is no OAuth credential"),
            "the process's own home was consulted instead: {text}"
        );
    }
}
