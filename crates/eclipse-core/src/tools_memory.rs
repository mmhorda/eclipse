//! The `memory` tool: the agent writing to its own `MEMORY.md`.
//!
//! Kept in its own module because it is the one built-in tool that writes outside the
//! workspace — deliberately, to the file the config names, with a budget and a lock (see
//! [`crate::memory`]). Everything it does is reported back to the model *and* shown to the
//! user in the transcript, so a memory change is never silent.

use crate::memory::Memory;
use crate::tools::{str_arg, Tool, ToolError};
use async_trait::async_trait;
use serde_json::{json, Value};

pub struct MemoryTool {
    memory: Memory,
}

impl MemoryTool {
    pub fn new(memory: Memory) -> Self {
        Self { memory }
    }
}

#[async_trait]
impl Tool for MemoryTool {
    fn name(&self) -> &str {
        "memory"
    }

    fn description(&self) -> &str {
        "Keep durable facts about the user and their setup across sessions: add, patch, \
remove or list entries in MEMORY.md. Use it for things worth remembering next time (how \
the user likes to be answered, what their machines are called, a decision already made) — not \
for anything that belongs in this session's conversation."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["add", "patch", "remove", "list"],
                    "description": "add a new entry; patch the first entry containing `old`; remove it; or list what is stored"
                },
                "text": {
                    "type": "string",
                    "description": "For add: the entry to store. For remove: text that identifies it. For patch: the replacement (omit to delete)."
                },
                "old": {
                    "type": "string",
                    "description": "For patch: text that identifies the entry to change"
                }
            },
            "required": ["action"]
        })
    }

    fn describe_call(&self, args: &Value) -> String {
        let action = args["action"].as_str().unwrap_or("?");
        let text = args["text"].as_str().unwrap_or("");
        let shown: String = text.chars().take(60).collect();
        format!("memory {action} {shown:?}")
    }

    async fn call(&self, args: Value) -> Result<String, ToolError> {
        let action = str_arg(&args, "action")?;
        let fail = |e: crate::Error| ToolError::Failed(e.to_string());
        match action {
            "add" => {
                let text = str_arg(&args, "text")?;
                let outcome = self.memory.add(text).map_err(fail)?;
                Ok(outcome.describe())
            }
            "patch" => {
                let old = str_arg(&args, "old")?;
                // `#420`: an absent `text` is the documented way to delete an entry, but a `text`
                // that is *not a string* collapsed to `""` down the same path — so `{"action":
                // "patch", "old": "x", "text": 5}` deleted an entry, silently, under a policy that
                // never asks. Absent still means delete; present-and-wrong is refused.
                let text = match args.get("text") {
                    None | Some(Value::Null) => "",
                    Some(Value::String(s)) => s.as_str(),
                    Some(_) => {
                        return Err(ToolError::InvalidArgs(
                            "`text` must be a string; omit it to delete the entry".into(),
                        ))
                    }
                };
                let outcome = self.memory.patch(old, text).map_err(fail)?;
                Ok(outcome.describe())
            }
            "remove" => {
                let text = args["text"]
                    .as_str()
                    .or_else(|| args["old"].as_str())
                    .ok_or_else(|| ToolError::InvalidArgs("remove needs `text`".into()))?;
                let outcome = self.memory.remove(text).map_err(fail)?;
                Ok(outcome.describe())
            }
            "list" => {
                let entries = self.memory.read().map_err(fail)?;
                if entries.is_empty() {
                    return Ok(format!(
                        "memory is empty ({} of {} chars)",
                        self.memory.size().map_err(fail)?,
                        self.memory.budget()
                    ));
                }
                let mut out = format!(
                    "{} entries, {} of {} chars, in {}:\n",
                    entries.len(),
                    self.memory.size().map_err(fail)?,
                    self.memory.budget(),
                    self.memory.path().display()
                );
                for (i, entry) in entries.iter().enumerate() {
                    out.push_str(&format!("{}. {entry}\n", i + 1));
                }
                Ok(out)
            }
            other => Err(ToolError::InvalidArgs(format!(
                "unknown action {other:?}: use add, patch, remove or list"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::Memory;

    fn tool(dir: &std::path::Path, budget: usize) -> MemoryTool {
        MemoryTool::new(Memory::new(dir.join("MEMORY.md"), budget))
    }

    /// `#420`: a `text` that is not a string used to reach `patch` as `""` — the same value as
    /// "omitted", which the schema documents as *delete*. So a malformed call deleted an entry, and
    /// `memory` is an `allow` tool: no prompt, no undo.
    #[tokio::test]
    async fn a_patch_with_a_text_that_is_not_a_string_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tool(tmp.path(), 1000);
        t.call(json!({"action": "add", "text": "Max runs two servers"}))
            .await
            .unwrap();

        for wrong in [json!(5), json!(true), json!(["a"]), json!({"a": 1})] {
            let err = t
                .call(json!({"action": "patch", "old": "two servers", "text": wrong}))
                .await
                .expect_err("a non-string text must not be taken as a delete");
            assert!(err.to_string().contains("must be a string"), "{err}");
        }
        let out = t.call(json!({"action": "list"})).await.unwrap();
        assert!(
            out.contains("Max runs two servers"),
            "the entry is untouched: {out}"
        );

        // Omitting it is the documented delete, and still works.
        t.call(json!({"action": "patch", "old": "two servers"}))
            .await
            .unwrap();
        let out = t.call(json!({"action": "list"})).await.unwrap();
        assert!(out.contains("memory is empty"), "{out}");
    }

    #[tokio::test]
    async fn the_tool_adds_lists_patches_and_removes() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tool(tmp.path(), 1000);

        let out = t
            .call(json!({"action": "add", "text": "Max runs two servers"}))
            .await
            .unwrap();
        assert!(out.contains("memory:"), "{out}");
        assert!(out.contains("Max runs two servers"), "{out}");

        let out = t.call(json!({"action": "list"})).await.unwrap();
        assert!(out.contains("1 entries"), "{out}");
        assert!(out.contains("Max runs two servers"), "{out}");

        let out = t
            .call(json!({"action": "patch", "old": "two servers", "text": "Max runs two servers and two desktops"}))
            .await
            .unwrap();
        assert!(out.contains("memory:"), "{out}");

        let out = t
            .call(json!({"action": "remove", "text": "two desktops"}))
            .await
            .unwrap();
        assert!(out.contains("memory:"), "{out}");
        assert!(
            !t.call(json!({"action": "list"}))
                .await
                .unwrap()
                .contains("1 entries"),
            "the only entry went"
        );
    }

    #[tokio::test]
    async fn a_full_memory_refuses_and_says_what_is_there() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tool(tmp.path(), 40);
        t.call(json!({"action": "add", "text": "a".repeat(30).as_str()}))
            .await
            .unwrap();
        let out = t
            .call(json!({"action": "add", "text": "b".repeat(30).as_str()}))
            .await
            .unwrap();
        assert!(out.contains("memory is full"), "{out}");
        assert!(
            out.contains("Current entries"),
            "it hands the list back: {out}"
        );
    }

    #[tokio::test]
    async fn a_bad_action_says_what_the_actions_are() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tool(tmp.path(), 100);
        let err = t.call(json!({"action": "remember"})).await.unwrap_err();
        assert!(
            err.to_string().contains("add, patch, remove or list"),
            "{err}"
        );
        let err = t.call(json!({"action": "add"})).await.unwrap_err();
        assert!(err.to_string().contains("text"), "{err}");
    }

    #[tokio::test]
    async fn the_tool_advertises_itself_in_a_shape_a_model_can_use() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tool(tmp.path(), 100);
        assert_eq!(t.name(), "memory");
        let actions = &t.parameters()["properties"]["action"]["enum"];
        assert_eq!(actions, &json!(["add", "patch", "remove", "list"]));
        // The description steers away from session state, which is what a model gets wrong.
        assert!(t
            .description()
            .contains("not for anything that belongs in this session"));
        assert!(t
            .describe_call(&json!({"action": "add", "text": "x"}))
            .contains("add"));
    }
}
