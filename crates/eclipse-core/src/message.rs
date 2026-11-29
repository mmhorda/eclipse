//! OpenAI-compatible chat message types.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FunctionCall {
    pub name: String,
    /// JSON-encoded arguments, exactly as the model produced them.
    pub arguments: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type", default = "function_kind")]
    pub kind: String,
    pub function: FunctionCall,
}

fn function_kind() -> String {
    "function".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    #[serde(default)]
    pub content: Option<String>,
    /// Reasoning/thinking text emitted by reasoning-capable models. Kept so a backend that
    /// needs it round-tripped in the next request can get it — but only included in the
    /// request body when the profile says the backend wants it.
    #[serde(
        rename = "reasoning_content",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub reasoning: Option<String>,
    /// The finish reason the server reported (`stop`, `tool_calls`, `length`, ...). Metadata,
    /// not wire payload: skipped on serialize so history never echoes a lie about the reply.
    #[serde(skip)]
    pub finish_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// The row's sequence number in the session store, when this message was loaded from one.
    /// Not wire payload and not persisted (the row already carries it): it exists so a compiled
    /// handoff can cite `[#N]` and that ref lands on a real row.
    #[serde(skip)]
    pub seq: Option<u64>,
}

/// Two messages are the same when they say the same thing. `seq` is provenance — the row a
/// message came from — not part of its identity, so a message built in a test equals the same
/// message loaded from a session.
impl PartialEq for Message {
    fn eq(&self, other: &Self) -> bool {
        self.role == other.role
            && self.content == other.content
            && self.reasoning == other.reasoning
            && self.finish_reason == other.finish_reason
            && self.tool_calls == other.tool_calls
            && self.tool_call_id == other.tool_call_id
    }
}

impl Message {
    pub fn system(text: impl Into<String>) -> Self {
        Self::text(Role::System, text)
    }

    pub fn user(text: impl Into<String>) -> Self {
        Self::text(Role::User, text)
    }

    pub fn assistant(text: impl Into<String>) -> Self {
        Self::text(Role::Assistant, text)
    }

    pub fn assistant_tool_calls(content: Option<String>, calls: Vec<ToolCall>) -> Self {
        Self {
            role: Role::Assistant,
            content,
            reasoning: None,
            finish_reason: None,
            tool_calls: calls,
            tool_call_id: None,
            seq: None,
        }
    }

    pub fn tool_result(call_id: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            role: Role::Tool,
            content: Some(text.into()),
            reasoning: None,
            finish_reason: None,
            tool_calls: Vec::new(),
            tool_call_id: Some(call_id.into()),
            seq: None,
        }
    }

    fn text(role: Role, text: impl Into<String>) -> Self {
        Self {
            role,
            content: Some(text.into()),
            reasoning: None,
            finish_reason: None,
            tool_calls: Vec::new(),
            tool_call_id: None,
            seq: None,
        }
    }
}
