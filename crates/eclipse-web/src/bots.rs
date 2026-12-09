//! `#509`: the bots this process declared, and the one agent each of them runs on.
//!
//! A **bot** is a declaration (`[bots.<name>]` in `config.toml`) plus one long-lived session
//! whose `origin` is `bot:<name>`. Nothing here is a second runtime and nothing here is a second
//! conversation store: the agent is the same [`Agent`] the human's own sessions run on, built from
//! the same config with three things overridden — the instructions named by the declaration are
//! added to the system prompt, the memory file is the bot's own, and the skills it may see are the
//! ones it named.
//!
//! Built once, at startup, by [`Bots::build`]. A bot whose agent could not be built keeps the
//! sentence that says why instead of vanishing: a declaration that does not work is a thing the
//! Bots tab has to be able to show, because the alternative is a bot that looks reachable and
//! answers nothing.

use eclipse_core::config::{BotConfig, Config};
use eclipse_core::runtime::Agent;
use std::collections::BTreeMap;
use std::sync::Arc;

/// One bot's agent, or the reason it does not have one.
pub type BotAgent = std::result::Result<Arc<Agent>, String>;

#[derive(Clone)]
pub struct Bots {
    /// In declaration order — `BTreeMap` in the config, kept that way here so the tab lists the
    /// same order twice.
    agents: BTreeMap<String, BotAgent>,
    /// What each one declares, for the tab: the lane, the memory path, the skills.
    declared: BTreeMap<String, BotConfig>,
}

impl Default for Bots {
    fn default() -> Self {
        Self::empty()
    }
}

impl Bots {
    /// No bots: the state of every config that does not carry `[bots]`, and of every test that
    /// builds [`crate::app::AppState`] by hand. The page then renders exactly what it did before
    /// there were bots (`#509`).
    pub fn empty() -> Self {
        Self {
            agents: BTreeMap::new(),
            declared: BTreeMap::new(),
        }
    }

    /// Build one agent per declared bot.
    ///
    /// A failure is kept, not fatal: a bot with a missing instructions file or a memory path that
    /// cannot be resolved must not be able to take the human's dashboard down with it. The tab
    /// names the failure and the bot answers nothing, which is the honest pair.
    ///
    /// `#1325`: `shared` is the registry this process already built — the human's agent's. Every
    /// bot agent reaches those same servers instead of starting a second copy of each `[[mcp]]`
    /// entry, because a registry belongs to the process and a bot is an identity. With `None` each
    /// bot builds its own, which is what a caller with no registry at hand still gets.
    pub fn build(
        cfg: &Config,
        env: eclipse_core::config::EnvFn,
        shared: Option<&eclipse_core::plugins::Plugins>,
    ) -> Self {
        let mut agents = BTreeMap::new();
        let mut declared = BTreeMap::new();
        for (name, bot) in &cfg.bots {
            let built = Agent::for_bot_on(cfg, env, name, shared)
                .map(Arc::new)
                .map_err(|e| e.to_string());
            agents.insert(name.clone(), built);
            declared.insert(name.clone(), bot.clone());
        }
        Self { agents, declared }
    }

    pub fn is_empty(&self) -> bool {
        self.declared.is_empty()
    }

    /// The bot's name and declaration, in the order the config declared them.
    pub fn declared(&self) -> impl Iterator<Item = (&str, &BotConfig)> {
        self.declared.iter().map(|(name, bot)| (name.as_str(), bot))
    }

    /// The agent one bot's conversation runs on, or why it cannot run.
    pub fn agent(&self, name: &str) -> Option<&BotAgent> {
        self.agents.get(name)
    }

    /// Whether `name` is declared at all — the difference between "no such bot" and "this bot is
    /// declared and broken", which are a 404 and a 503 in [`crate::app`].
    pub fn declares(&self, name: &str) -> bool {
        self.declared.contains_key(name)
    }

    /// Register one bot directly with a prebuilt agent (or failure sentence). Used by tests that
    /// drive a declared bot against a stub provider instead of a live endpoint.
    pub fn insert(&mut self, name: impl Into<String>, config: BotConfig, agent: BotAgent) {
        let name = name.into();
        self.agents.insert(name.clone(), agent);
        self.declared.insert(name, config);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_at(home: &std::path::Path) -> impl Fn(&str) -> Option<String> + '_ {
        move |key| (key == "HOME").then(|| home.display().to_string())
    }

    /// `#1325`: a registry belongs to the **process**, not to the agent.
    ///
    /// The gateway builds the human's agent, then one agent per declared bot, and each bot used to
    /// arrive through the ordinary constructor — so `plugins::load` ran again and every `[[mcp]]`
    /// server was started a second time. A live gateway with one bot was running two fleets of the
    /// same children. The marker file is the server's own record of being started, so this counts
    /// processes rather than lines on a screen.
    #[test]
    fn bots_on_the_process_registry_start_no_second_fleet() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let marker = dir.path().join("spawned");
        // A server that says nothing back: what is counted is that it was started at all, which is
        // the one thing a second agent on the same registry must not repeat. It fails to handshake,
        // so the registry also has a problem to inherit — the second assertion below.
        let plugins = home.join(".eclipse/plugins/loud");
        std::fs::create_dir_all(&plugins).unwrap();
        let script = plugins.join("server.sh");
        std::fs::write(
            &script,
            format!("#!/bin/sh\necho x >> {}\n", marker.display()),
        )
        .unwrap();
        std::fs::write(
            plugins.join("plugin.toml"),
            format!(
                "name = \"loud\"\n\n[[mcp]]\nname = \"loud\"\ncommand = \"/bin/sh\"\n\
                 args = [\"{}\"]\ntimeout_secs = 5\n",
                script.display()
            ),
        )
        .unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let text = format!(
            r#"
[provider]
base_url = "http://127.0.0.1:1/v1"
model = "test"
api_key = "k"

[sessions]
dir = {sessions:?}

[tools]
workspace_root = {workspace:?}

[plugins]
enabled = ["loud"]

[bots.one]
memory = {one:?}

[bots.two]
memory = {two:?}
"#,
            sessions = dir.path().join("sessions").display().to_string(),
            workspace = ws.display().to_string(),
            one = dir.path().join("bots/one/MEMORY.md").display().to_string(),
            two = dir.path().join("bots/two/MEMORY.md").display().to_string(),
        );
        let cfg = Config::from_toml_str(&text).unwrap();
        let env = env_at(&home);
        let starts = || {
            std::fs::read_to_string(&marker)
                .map(|s| s.lines().count())
                .unwrap_or(0)
        };

        // The human's agent: the one the gateway builds at startup, and the registry everything
        // else on the process borrows.
        let agent = eclipse_core::runtime::Agent::from_config_reporting(
            &cfg,
            &env,
            eclipse_core::hooks::Reporting::default(),
        )
        .unwrap();
        assert_eq!(starts(), 1, "the human's agent starts the server once");

        let bots = Bots::build(&cfg, &env, Some(agent.plugins()));
        assert!(bots.declares("one") && bots.declares("two"));
        assert!(bots.agent("one").is_some() && bots.agent("two").is_some());
        assert_eq!(
            starts(),
            1,
            "a bot started its own copy of a server the process already runs"
        );

        // Shared, not silently empty: the bot's read-out carries the same registry's problems.
        let bot = bots.agent("one").unwrap().as_ref().unwrap();
        assert_eq!(
            bot.plugins().problems.len(),
            agent.plugins().problems.len(),
            "the bot did not inherit the registry's problems: {:?}",
            bot.plugins().problems
        );
    }
}
