//! Asking: the one gate in the loop whose answer is words.
//!
//! The approval gate answers "may this run?" in three fixed words. That is the whole vocabulary a
//! person had for talking back mid-run, and every one of those words is about one tool call. A
//! model facing an ambiguous instruction therefore had one move: guess, and write the guess to
//! disk.
//!
//! This module is the second gate, and it is deliberately the same gate: a [`Pending`] call, an
//! [`Approver`] that is asked, and the same three-valued outcome — answered, declined, deferred.
//! The difference is the payload. An answer is [labels and typed text](Answer::Answered), never an
//! index: the loop hands the model the words a person chose, because a model reading `2` cannot
//! tell a reordered list from the same list.
//!
//! [`Pending`]: crate::approvals::Pending
//! [`Approver`]: crate::tools::Approver

use serde_json::Value;

/// The tool's name, as the model writes it and as every surface prints it.
pub const TOOL: &str = "question";

/// The smallest menu worth opening. One option is not a question, it is an instruction with a
/// receipt.
pub const MIN_OPTIONS: usize = 2;

/// The largest menu that still fits above a prompt without scrolling on any of the three fronts.
/// Nine is the last number a single keypress can reach.
pub const MAX_OPTIONS: usize = 9;

/// The longest label the panel draws in full. A row that wraps is a row nobody compares.
pub const MAX_LABEL: usize = 64;

/// The longest question the panel draws in full, in characters.
pub const MAX_QUESTION: usize = 400;

/// One row the model offered.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Offered {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// A question as the model asked it, after the rules have been checked.
///
/// This type is only ever built by [`Asked::parse`], so its existence means "well-formed". A
/// malformed call never reaches a front: a menu is not a place to discover that the model wrote
/// ten options.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Asked {
    pub question: String,
    pub options: Vec<Offered>,
    #[serde(default)]
    pub multi: bool,
}

impl Asked {
    /// The arguments the tool advertises.
    pub fn schema() -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "question": {
                    "type": "string",
                    "description": "The one sentence to put to the person. Ask what you cannot \
                                    work out from the repository, and say what turns on the answer."
                },
                "options": {
                    "type": "array",
                    "minItems": MIN_OPTIONS,
                    "maxItems": MAX_OPTIONS,
                    "description": "Two to nine answers worth offering. Every front also offers a \
                                    typed answer and a way to decline, so a list that guesses \
                                    wrong still gets a usable answer.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "label": { "type": "string", "description": "The answer itself, as \
                                        the model will read it back." },
                            "description": { "type": "string", "description": "One line on what \
                                              choosing this means." }
                        },
                        "required": ["label"]
                    }
                },
                "multi": {
                    "type": "boolean",
                    "description": "Whether more than one option may be chosen. Defaults to false."
                }
            },
            "required": ["question", "options"]
        })
    }

    /// Read the arguments, or say which rule the call broke.
    ///
    /// Every message names the rule and the number it broke, because the model reads this as the
    /// tool result and has to be able to fix the call: "options must have between 2 and 9
    /// entries, and this call has 10" is actionable in a way "invalid arguments" is not.
    pub fn parse(args: &Value) -> Result<Self, String> {
        let Some(object) = args.as_object() else {
            return Err(format!(
                "`{TOOL}` takes an object with `question` and `options`; this call is {}",
                kind_of(args)
            ));
        };
        let question = match object.get("question") {
            Some(Value::String(s)) => s.trim().to_string(),
            Some(other) => {
                return Err(format!(
                    "`question` must be a string, and this call has {}",
                    kind_of(other)
                ))
            }
            None => return Err("`question` is required: the sentence to put to the person".into()),
        };
        if question.is_empty() {
            return Err("`question` is empty: there is nothing to ask".into());
        }
        if question.chars().count() > MAX_QUESTION {
            return Err(format!(
                "`question` is longer than {MAX_QUESTION} characters; ask one thing at a time"
            ));
        }
        if question.contains('\n') {
            return Err(
                "`question` is one line: a prompt draws one sentence, not a paragraph".to_string(),
            );
        }
        let options = match object.get("options") {
            Some(Value::Array(items)) => items,
            Some(other) => {
                return Err(format!(
                    "`options` must be an array of {{label, description?}}, and this call has {}",
                    kind_of(other)
                ))
            }
            None => return Err("`options` is required: two to nine answers worth offering".into()),
        };
        if options.len() < MIN_OPTIONS {
            return Err(format!(
                "`options` must have between {MIN_OPTIONS} and {MAX_OPTIONS} entries, and this \
                 call has {}: one option is an instruction, not a question",
                options.len()
            ));
        }
        if options.len() > MAX_OPTIONS {
            return Err(format!(
                "`options` must have between {MIN_OPTIONS} and {MAX_OPTIONS} entries, and this \
                 call has {}",
                options.len()
            ));
        }
        let mut parsed = Vec::with_capacity(options.len());
        for (n, item) in options.iter().enumerate() {
            let position = n + 1;
            let Some(fields) = item.as_object() else {
                return Err(format!(
                    "option {position} must be an object with `label`; it is {}",
                    kind_of(item)
                ));
            };
            let label = match fields.get("label") {
                Some(Value::String(s)) => s.trim().to_string(),
                Some(other) => {
                    return Err(format!(
                        "option {position}'s `label` must be a string, and it is {}",
                        kind_of(other)
                    ))
                }
                None => return Err(format!("option {position} has no `label`")),
            };
            if label.is_empty() {
                return Err(format!("option {position}'s `label` is empty"));
            }
            if label.chars().count() > MAX_LABEL {
                return Err(format!(
                    "option {position}'s `label` is longer than {MAX_LABEL} characters: a row the \
                     panel cannot draw in full is a row nobody compares"
                ));
            }
            if parsed.iter().any(|o: &Offered| o.label == label) {
                return Err(format!(
                    "option {position}'s `label` repeats an earlier one ({label:?}): two rows a \
                     person cannot tell apart are one row"
                ));
            }
            let description = match fields.get("description") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) if s.trim().is_empty() => None,
                Some(Value::String(s)) => Some(s.trim().to_string()),
                Some(other) => {
                    return Err(format!(
                        "option {position}'s `description` must be a string, and it is {}",
                        kind_of(other)
                    ))
                }
            };
            parsed.push(Offered { label, description });
        }
        let multi = match object.get("multi") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            Some(other) => {
                return Err(format!(
                    "`multi` must be a boolean, and this call has {}",
                    kind_of(other)
                ))
            }
        };
        Ok(Asked {
            question,
            options: parsed,
            multi,
        })
    }

    /// The one-liner every front shows above the options, and the summary an approval row keeps.
    pub fn summary(&self) -> String {
        let suffix = if self.options.len() == 1 { "" } else { "s" };
        format!("{} ({} option{suffix})", self.question, self.options.len())
    }

    /// The labels, in the order the model offered them.
    pub fn labels(&self) -> Vec<String> {
        self.options.iter().map(|o| o.label.clone()).collect()
    }

    /// Whether `label` is one the model offered.
    pub fn offers(&self, label: &str) -> bool {
        self.options.iter().any(|o| o.label == label)
    }
}

/// A secret the shell needs from a person (`#2407`): a masked prompt, never a transcript entry.
///
/// Deliberately not a tool: the model never sees or writes it. The shell raises it when a command
/// wants a password, the front asks the person with hidden input, and the answer goes straight to
/// the child's stdin — never to the session store, the tool result or a log.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SecretAsked {
    /// One line naming what needs the secret.
    pub prompt: String,
    /// The tool that raised it (`shell`).
    pub tool: String,
}

impl SecretAsked {
    pub fn new(prompt: impl Into<String>, tool: impl Into<String>) -> Self {
        SecretAsked {
            prompt: prompt.into(),
            tool: tool.into(),
        }
    }

    /// The one-liner a front shows above its masked field.
    pub fn summary(&self) -> String {
        self.prompt.clone()
    }
}

/// What a front answered to a secret prompt.
///
/// The value lives only in memory for as long as the call needs it: it is never serialised to a
/// session, never put in a tool result, and the only thing that reads it is the child's stdin.
#[derive(Clone, PartialEq, Eq)]
pub enum SecretAnswer {
    /// The secret the person typed, non-empty and unmasked in memory only.
    Answered(String),
    /// Nobody answered, with the sentence the model may read (never the value).
    Declined(String),
    /// Nobody has answered yet: the loop stops instead of guessing.
    Deferred,
}

/// The secret is never printed by a `{:?}` log line, a panic message or a test failure.
impl std::fmt::Debug for SecretAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SecretAnswer::Answered(_) => write!(f, "Answered(<redacted>)"),
            SecretAnswer::Declined(reason) => write!(f, "Declined({reason:?})"),
            SecretAnswer::Deferred => write!(f, "Deferred"),
        }
    }
}

impl SecretAnswer {
    /// The value for the child's stdin, if there is one.
    pub fn secret(&self) -> Option<&str> {
        match self {
            SecretAnswer::Answered(secret) if !secret.is_empty() => Some(secret),
            _ => None,
        }
    }

    /// The sentence a person or the model may see — never the secret itself.
    pub fn refusal(&self) -> Option<String> {
        match self {
            SecretAnswer::Answered(_) => None,
            SecretAnswer::Declined(reason) => Some(reason.clone()),
            SecretAnswer::Deferred => Some("the secret prompt was not answered".to_string()),
        }
    }
}

/// What a front answered.
///
/// Three, the approval gate's own vocabulary: [`Answered`](Self::Answered),
/// [`Declined`](Self::Declined) and [`Deferred`](Self::Deferred). The last one is the reason a
/// question can outlive the process that asked: nobody answered, so the loop stops with the call
/// still waiting rather than deciding on the person's behalf.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Answer {
    /// The labels chosen, and any text typed instead of — or as well as — a label. Never an index.
    Answered(Vec<String>),
    /// Nobody answered, with the reason the model reads. A cancellation is a decline with a
    /// reason, not an empty answer.
    Declined(String),
    /// Nobody has answered yet.
    Deferred,
}

impl Answer {
    /// The answer as a person gave it: trimmed, empty entries dropped, order kept.
    pub fn answered(words: impl IntoIterator<Item = String>) -> Self {
        let words: Vec<String> = words
            .into_iter()
            .map(|w| w.trim().to_string())
            .filter(|w| !w.is_empty())
            .collect();
        if words.is_empty() {
            // An empty answer is not an answer. Fail the way a dismissal does, because that is
            // what it is.
            return Answer::Declined("the question was dismissed without an answer".into());
        }
        Answer::Answered(words)
    }

    /// The tool result the model reads.
    ///
    /// A decline is information: it says what happened and what to do instead, because a model
    /// told only "declined" learns nothing and asks again.
    pub fn result(&self) -> String {
        match self {
            Answer::Answered(words) if words.len() == 1 => words[0].clone(),
            Answer::Answered(words) => words
                .iter()
                .map(|w| format!("- {w}"))
                .collect::<Vec<_>>()
                .join("\n"),
            Answer::Declined(reason) => format!(
                "declined: {reason}\nthe question was not answered — proceed on a stated \
                 assumption and say which one you made, or stop and say what you need"
            ),
            // `Deferred` never reaches the model: the tool returns `ToolError::Deferred`, which
            // pauses the turn. Kept here so the arm exists and says so.
            Answer::Deferred => "no answer has arrived; the run is waiting".to_string(),
        }
    }
}

/// The JSON type of a value, for a message that has to name what arrived.
fn kind_of(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

#[cfg(test)]
mod tests;
