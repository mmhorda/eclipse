//! `#1639`: the licence one `execute_code` execution holds.
//!
//! A script's tool calls go through the same funnel as a call the model made
//! (`tools_bridge.rs`), and a scripted call has nowhere to pause — the parent turn is inside the
//! script, so there is no boundary to stop at. Before this module a `Policy::Ask` tool reached
//! from inside a script was therefore *refused*, which made a composition that needed `shell` or
//! `patch` impossible: the script did not ask fifty times, it failed once.
//!
//! So the fix is not fewer cards, it is **a bounded licence granted up front**: one card at the
//! execution, naming what the script may call, and inside that grant the nested calls run instead
//! of being refused. Three rules decide everything here, and they are decisions, not tunables:
//!
//! - **The list is config** ([`Compose`]): `[tools] compose` widens it, the default is the safe
//!   set, and widening it is a config edit rather than a release.
//! - **Durable state is not grantable** ([`DURABLE`]): a card at the execution cannot stand for a
//!   write that outlives the run, so those names are dropped with a sentence — never honoured, and
//!   never fatal, because a config that bricks itself over one line is worse than a line that does
//!   nothing.
//! - **No card, no licence** ([`Licence`]): the grant is spent by the approval a *person* gave. A
//!   rule's `allow` (`--yes`, `/yolo`, `[tools] execute_code = "allow"`) hands a script nothing, so
//!   its nested calls fall back to their own policies and a gated one is still refused. Without
//!   that rule "one approval per execution" quietly becomes "one approval for everything the
//!   execution can reach".
//!
//! [`Licence::refusal`] is the one sentence a script reads for a call it may not make. It names the
//! tool and the reason, and says a retry cannot change the answer: the model's repeated-call guard
//! (`#1632`) lives in the model's loop and never sees a script, so a retry loop here is bounded by
//! the bridge's own call cap (`tools_bridge.rs`) and must not be provoked by a message that reads
//! like it might succeed next time.

use serde_json::Value;

/// Tool names **never** granted to a script, whatever `[tools] compose` says (`#1639`).
///
/// The principle is the persistence boundary: file-and-read tools compose, and anything that writes
/// durable state outside the workspace or outlives the run does not. `speak` and `transcribe` are
/// here because they reach a device and a service rather than a file; `question` because the gate
/// it opens has nobody to answer it from inside a script; `delegate` because a child agent writes a
/// session row and spends tokens, which one card at the execution cannot price; `flares` because it
/// writes `flare_jobs` rows and, with `write: true`, hands every child `write_file`/`patch` at
/// `Allow` — the same boundary `delegate` sits behind, and the `#1639` decision names "anything else
/// that writes outside the workspace or outlives the run".
pub const DURABLE: &[&str] = &[
    // `#1790`: the five browser verbs are missing from this list and are not missing in the
    // reason for it — they drive a container outside this process and write screenshots into the
    // attachment store, which is exactly "state that outlives the run".
    "browser_click",
    "browser_navigate",
    "browser_read",
    "browser_screenshot",
    "browser_type",
    "cronjob_manage",
    "delegate",
    "flares",
    "question",
    "skill_manage",
    "speak",
    "transcribe",
];

/// The `memory` actions a script may call: reads. `add`, `patch` and `remove` write `MEMORY.md`
/// or the bank and outlive the run; `reflect` spends a model call the execution's card never
/// priced. A partially-durable tool is narrowed rather than dropped, because `recall` is in the
/// default set — a script that cannot read memory is a script that guesses.
const MEMORY_READS: &[&str] = &["recall", "list"];

/// Every tool name this build will grant a script when a config names it.
///
/// The vocabulary [`Compose::resolve`] holds a `[tools] compose` line to, so a typo is a sentence
/// rather than a tool that silently never runs. A plugin's tool is not here: compose is about the
/// tree's own tools, and a name nothing can resolve is refused at the call with the grant in the
/// message.
pub const COMPOSABLE: &[&str] = &[
    "diagnostics",
    // `#2013`: `docs` and `skill_search` are built-in read-only tools like `skill_view`, and a
    // script that can read a skill but not search for one had to be told the name before it ran.
    "docs",
    "execute_code",
    "fetch",
    "memory",
    "patch",
    "plan",
    "read_file",
    "script",
    "search_files",
    "session_search",
    "shell",
    "skill_search",
    "skill_view",
    "view_image",
    "web_search",
    "write_file",
];

/// The safe set `[tools] compose` starts at: the file tools, `shell` under its own policy and
/// sandbox, nested `execute_code`, skills to read, and memory **recall**.
pub fn default_compose() -> Vec<String> {
    [
        "read_file",
        "search_files",
        "shell",
        "write_file",
        "patch",
        "execute_code",
        "skill_view",
        "memory",
    ]
    .iter()
    .map(|name| (*name).to_string())
    .collect()
}

/// A name `[tools] compose` asked for and did not get, with the sentence explaining why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dropped {
    pub name: String,
    pub why: String,
}

/// What one execution may call, resolved from `[tools] compose`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Compose {
    names: Vec<String>,
}

impl Compose {
    /// Resolve the configured list: durable names and names no tool answers to are **dropped**, and
    /// come back with their sentence. Never an error — the rest of the list stands, and
    /// `config check` is where a person reads what was ignored.
    pub fn resolve(asked: &[String]) -> (Self, Vec<Dropped>) {
        let mut names: Vec<String> = Vec::new();
        let mut dropped: Vec<Dropped> = Vec::new();
        for name in asked {
            let name = name.trim();
            if name.is_empty() {
                continue;
            }
            if DURABLE.contains(&name) {
                dropped.push(Dropped {
                    name: name.to_string(),
                    why: format!(
                        "`{name}` writes durable state outside the workspace, or outlives the run, \
                         so a single card at an execution cannot stand for it"
                    ),
                });
                continue;
            }
            if !COMPOSABLE.contains(&name) {
                dropped.push(Dropped {
                    name: name.to_string(),
                    why: format!("nothing in this build answers to a tool called `{name}`"),
                });
                continue;
            }
            if !names.iter().any(|have| have == name) {
                names.push(name.to_string());
            }
        }
        (Self { names }, dropped)
    }

    /// The safe set, resolved (the default `[tools] compose`).
    pub fn default_safe() -> Self {
        Self::resolve(&default_compose()).0
    }

    /// The names granted, in the order the config listed them.
    pub fn names(&self) -> &[String] {
        &self.names
    }

    /// Whether `tool` (called with `args`) may run inside an execution holding this grant.
    ///
    /// `Err` is the sentence the script reads: it names the tool and the reason, and says a retry
    /// cannot change it. Public because the bridge answers the refusal, so the text is built in one
    /// place for both a nested call and the tests that pin it.
    pub fn refusal(&self, tool: &str, args: &Value) -> Option<String> {
        if DURABLE.contains(&tool) {
            return Some(format!(
                "`{tool}`: not in this execution's compose grant — it writes durable state \
                 outside the workspace, or outlives the run, so no card at the execution can stand \
                 for it. A retry cannot change this: the grant is fixed before the script runs. \
                 The model's own turn can call it."
            ));
        }
        if !self.names.iter().any(|have| have == tool) {
            return Some(format!(
                "`{tool}`: not in this execution's compose grant ({}), so it was refused. A retry \
                 cannot change this: the grant is fixed before the script runs. Add `{tool}` to \
                 `[tools] compose` and start a new execution, or make the call from the model's \
                 turn.",
                self.list()
            ));
        }
        if tool == "memory" {
            let action = args["action"].as_str().unwrap_or("");
            if !MEMORY_READS.contains(&action) {
                return Some(format!(
                    "`memory` `{action}`: not in this execution's compose grant — a script may \
                     read memory ({}), not write it: a memory write outlives the run. A retry \
                     cannot change this.",
                    MEMORY_READS.join(", ")
                ));
            }
        }
        None
    }

    /// The granted names as one comma-separated list, for a card and for a refusal.
    fn list(&self) -> String {
        if self.names.is_empty() {
            return "nothing is granted to this execution".to_string();
        }
        self.names
            .iter()
            .map(|name| {
                if name == "memory" {
                    format!("memory ({})", MEMORY_READS.join(", "))
                } else {
                    name.clone()
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// The two lines the approval card carries, in place of a call count nobody can know before the
    /// script runs (`#1639`).
    ///
    /// `shell` gets its own line on purpose: one card that green-lights a program is the largest
    /// thing this feature hands over, so it is read before `Allow` rather than discovered after.
    pub fn card(&self) -> String {
        let shell = self.names.iter().any(|name| name == "shell");
        format!(
            "may call without another card: {}\nshell: {}",
            self.list(),
            if shell {
                "yes — this script may run programs, under the same policy and sandbox `shell` \
                 gets, and it will not ask again"
            } else {
                "no — this script may not run programs"
            }
        )
    }
}

/// The licence one execution holds: a grant, and the fact that a person paid for it.
///
/// Deliberately not `Option<Compose>` — the presence of this value *is* the licence. An execution
/// that ran without a card (its own policy was `allow`, or `/yolo` was on) holds no licence, and
/// its nested calls fall back to their own policies, which is today's behaviour.
#[derive(Debug, Clone, Copy)]
pub struct Licence<'a> {
    pub compose: &'a Compose,
}

impl Licence<'_> {
    /// Why a call may not run under this licence, or `None` when it may.
    pub fn refusal(&self, tool: &str, args: &Value) -> Option<String> {
        self.compose.refusal(tool, args)
    }

    /// The card's grant lines.
    pub fn card(&self) -> String {
        self.compose.card()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn names(compose: &Compose) -> Vec<&str> {
        compose.names().iter().map(String::as_str).collect()
    }

    #[test]
    fn the_default_set_is_the_safe_one_and_reads_as_a_card() {
        let compose = Compose::default_safe();
        assert_eq!(
            names(&compose),
            vec![
                "read_file",
                "search_files",
                "shell",
                "write_file",
                "patch",
                "execute_code",
                "skill_view",
                "memory"
            ]
        );
        let card = compose.card();
        assert!(card.contains("read_file"), "{card}");
        assert!(
            card.lines().any(|line| line.starts_with("shell: yes")),
            "shell is called out on its own line: {card}"
        );
    }

    /// `#1644`: `flares` sits on the durable side of the boundary, not the composable one. It writes
    /// `flare_jobs` rows and, with `write: true`, hands each child `write_file`/`patch` at `Allow` —
    /// the same reason `delegate` is there, and the reason a card at one execution cannot stand for
    /// it. `COMPOSABLE` is the vocabulary a config may ask for, so a name in both lists would be
    /// grantable through the durable check's blind side.
    #[test]
    fn flares_is_durable_and_not_on_the_composable_vocabulary() {
        assert!(
            DURABLE.contains(&"flares"),
            "a flare outlives the run it was started from"
        );
        assert!(
            !COMPOSABLE.contains(&"flares"),
            "a name in the composable list is what `[tools] compose` can grant"
        );
        let (compose, dropped) = Compose::resolve(&["flares".to_string()]);
        assert!(names(&compose).is_empty(), "{:?}", names(&compose));
        assert_eq!(dropped.len(), 1);
        assert!(dropped[0].why.contains("durable state"), "{:?}", dropped[0]);
    }

    /// `#1790`: the browser verbs drive a container outside this process and write screenshots into
    /// the attachment store, so they are durable state — absent from this list, a script was told to
    /// "add browser_navigate to `[tools] compose`" and then refused for asking.
    #[test]
    fn the_browser_verbs_are_durable_state() {
        for name in [
            "browser_navigate",
            "browser_click",
            "browser_type",
            "browser_read",
            "browser_screenshot",
        ] {
            assert!(DURABLE.contains(&name), "{name} outlives the run");
            assert!(
                !COMPOSABLE.contains(&name),
                "{name} must not be grantable through the composable vocabulary"
            );
        }
    }

    /// `#1639` decision 2: a durable name in the config is dropped, reported, and the rest of the
    /// list stands — the file is never failed over one line.
    #[test]
    fn a_durable_name_is_dropped_with_its_reason_and_the_rest_of_the_list_stands() {
        let (compose, dropped) = Compose::resolve(&[
            "read_file".to_string(),
            "skill_manage".to_string(),
            "patch".to_string(),
        ]);
        assert_eq!(names(&compose), vec!["read_file", "patch"]);
        assert_eq!(dropped.len(), 1);
        assert_eq!(dropped[0].name, "skill_manage");
        assert!(
            dropped[0].why.contains("durable state"),
            "the sentence explains why: {}",
            dropped[0].why
        );
    }

    /// A typo is reported rather than silently granting nothing.
    #[test]
    fn a_name_no_tool_answers_to_is_dropped_and_named() {
        let (compose, dropped) = Compose::resolve(&["red_file".to_string()]);
        assert!(compose.names().is_empty());
        assert_eq!(dropped[0].name, "red_file");
        assert!(
            dropped[0].why.contains("nothing in this build"),
            "{dropped:?}"
        );
    }

    /// `#2013`: `docs` and `skill_search` are built-in read-only tools the registry answers to, and a
    /// script that could read a skill but not search for one had to know its name before it started.
    #[test]
    fn docs_and_skill_search_are_composable() {
        let asked = ["docs".to_string(), "skill_search".to_string()];
        let (compose, dropped) = Compose::resolve(&asked);
        assert!(
            dropped.is_empty(),
            "both are read-only built-ins: {dropped:?}"
        );
        assert_eq!(names(&compose), vec!["docs", "skill_search"]);
    }

    /// `#1639` decision 3: an out-of-grant call is refused, and the sentence names the tool, the
    /// grant, and the fact that retrying is pointless.
    #[test]
    fn an_out_of_grant_call_is_refused_with_the_tool_named_and_the_retry_note() {
        let compose = Compose::default_safe();
        let why = compose
            .refusal("web_search", &json!({"query": "x"}))
            .unwrap();
        assert!(why.contains("`web_search`"), "{why}");
        assert!(
            why.contains("not in this execution's compose grant"),
            "{why}"
        );
        assert!(why.contains("A retry cannot change this"), "{why}");
        assert!(why.contains("read_file"), "the grant is listed: {why}");
    }

    /// In-grant names are not refused — that is the whole point of the licence.
    #[test]
    fn an_in_grant_call_is_not_refused() {
        let compose = Compose::default_safe();
        assert!(compose
            .refusal("read_file", &json!({"path": "a"}))
            .is_none());
        assert!(compose
            .refusal("shell", &json!({"command": "ls"}))
            .is_none());
    }

    /// `memory` is narrowed rather than dropped: recall is a read, `add` outlives the run.
    #[test]
    fn memory_is_granted_for_recall_and_refused_for_a_write() {
        let compose = Compose::default_safe();
        assert!(compose
            .refusal("memory", &json!({"action": "recall"}))
            .is_none());
        assert!(compose
            .refusal("memory", &json!({"action": "list"}))
            .is_none());
        for durable in ["add", "patch", "remove", "reflect"] {
            let why = compose
                .refusal("memory", &json!({"action": durable}))
                .unwrap_or_else(|| panic!("{durable} must be refused"));
            assert!(why.contains(durable), "{why}");
            assert!(why.contains("A retry cannot change this"), "{why}");
        }
    }

    /// A durable tool is refused even though it is not in the list at all — the reason says which
    /// rule refused it, so a script's author does not go looking for a config line to add.
    #[test]
    fn a_durable_tool_is_refused_for_the_persistence_reason_not_for_being_unlisted() {
        let compose = Compose::default_safe();
        let why = compose.refusal("cronjob_manage", &json!({})).unwrap();
        assert!(why.contains("durable state"), "{why}");
        assert!(why.contains("model's own turn"), "{why}");
    }

    #[test]
    fn a_card_that_grants_no_shell_says_so() {
        let (compose, _) = Compose::resolve(&["read_file".to_string()]);
        let card = compose.card();
        assert!(
            card.lines().any(|line| line.starts_with("shell: no")),
            "{card}"
        );
    }
}
