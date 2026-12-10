//! One schema-guided pass over a tool call's arguments (`#1461`).
//!
//! A model writes `"True"` for a boolean as readily as `true`, and `"42"` for an integer: a
//! loosely-typed build emits stringly-typed JSON, and `serde_json`'s `as_bool()` answers `None`
//! for both. A tool that read that through `.unwrap_or(false)` therefore ran the **opposite** of
//! what it was asked for, and reported success — `patch` replacing the first occurrence while the
//! model meant every one.
//!
//! The repair happens once, at the dispatch seam, guided by the schema the model was offered
//! ([`crate::tools::Tool::parameters`]) rather than by a guess about the value. It runs on the
//! parsed arguments before any hook or approval prompt sees them, so the payload a `before_tool`
//! hook reads and the arguments [`crate::approvals::Pending`] records are the ones the call will
//! actually run with — which is what that type's own doc comment promises.
//!
//! **Coercion is conservative on purpose.** `"true"`/`"false"` in any casing, `"yes"`/`"no"`,
//! `"on"`/`"off"`, `"1"`/`"0"` and the integers `1`/`0` are a bool; a decimal integer string is an
//! integer; a string that *is* a JSON array or object, for a field the schema declares as one, is
//! that container. **Anything ambiguous keeps its original value**, so the tool's own check is the
//! one that complains and names the field. A pass that guessed would fix the silent-`false` bug by
//! introducing a silent rewrite in the other direction, which is the same bug with better manners.
//!
//! A value that is already the right type is left untouched, so a correctly-typed call behaves
//! exactly as it did before this module existed.

use crate::tools::ToolError;
use serde_json::Value;

/// Rewrite the arguments of one call towards the schema the tool publishes.
///
/// Absent fields are not invented, fields the schema does not name are not read, and a value that
/// does not decode unambiguously is left exactly as it arrived.
pub fn coerce_arguments(schema: &Value, args: &mut Value) {
    coerce_within(schema, args);
}

/// Read a boolean the way the pass does, for the surfaces that have no schema in hand: a display
/// line drawn from a recorded call has only the JSON the model wrote, and it has to say what the
/// call will actually do. `None` for a value the pass would leave alone.
pub fn as_bool(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => match n.as_i64() {
            Some(1) => Some(true),
            Some(0) => Some(false),
            // `1.0` is not `1`: a float is a different claim, and the tool should see it.
            _ => None,
        },
        Value::String(s) => as_bool_word(s),
        _ => None,
    }
}

/// Read a boolean argument, refusing a present value that is not one.
///
/// Absent (or `null`) takes the tool's default, which is `false` for every field this serves.
/// A value the pass could not decode is refused **with the argument named**, the rule `#1371` set
/// for `merge`: defaulting it to `false` is the bug, not the recovery.
pub fn bool_arg(args: &Value, key: &str) -> Result<bool, ToolError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(value) => as_bool(value).ok_or_else(|| {
            ToolError::InvalidArgs(format!(
                "`{key}` is `true` or `false`, not {} — and left out it means false",
                shown(value)
            ))
        }),
    }
}

/// One word, any casing, that unambiguously means a boolean.
fn as_bool_word(text: &str) -> Option<bool> {
    match text.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" | "1" => Some(true),
        "false" | "no" | "off" | "0" => Some(false),
        _ => None,
    }
}

/// The coerced form of one value, if the schema makes the answer unambiguous.
fn decode(schema: &Value, value: &Value) -> Option<Value> {
    // A union (`"type": ["boolean","null"]`) is not decoded: picking a branch is the kind of guess
    // this pass exists not to make.
    let want = schema.get("type").and_then(Value::as_str)?;
    match want {
        "boolean" => as_bool(value).map(Value::Bool),
        "integer" => match value {
            // `"42"` is an integer written as a string. `"42.0"` and `"4e1"` are not: those are
            // floats, and an integer field that takes one is a different question.
            Value::String(s) => s.trim().parse::<i64>().ok().map(Value::from),
            _ => None,
        },
        "array" | "object" => match value {
            Value::String(s) => {
                let decoded: Value = serde_json::from_str(s).ok()?;
                let right_shape = if want == "array" {
                    decoded.is_array()
                } else {
                    decoded.is_object()
                };
                // `"[\"a\"]"` for an array field is that array; the same string for an *object*
                // field is a string, because the shape it decodes to is not the shape asked for.
                right_shape.then_some(decoded)
            }
            _ => None,
        },
        _ => None,
    }
}

/// Walk one value against its subschema: decode it if it can be, then recurse into what it holds.
fn coerce_within(schema: &Value, value: &mut Value) {
    let decoded = decode(schema, value);
    if let Some(replacement) = decoded {
        *value = replacement;
    }
    match value {
        Value::Object(fields) => {
            let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
                return;
            };
            for (key, subschema) in properties {
                if let Some(slot) = fields.get_mut(key) {
                    coerce_within(subschema, slot);
                }
            }
        }
        Value::Array(items) => {
            if let Some(item_schema) = schema.get("items") {
                for item in items.iter_mut() {
                    coerce_within(item_schema, item);
                }
            }
        }
        _ => {}
    }
}

/// How a value that is not a boolean reads in the refusal.
fn shown(value: &Value) -> String {
    match value {
        Value::String(s) => format!("the string {s:?}"),
        Value::Number(n) => format!("the number {n}"),
        Value::Array(_) => "an array".to_string(),
        Value::Object(_) => "an object".to_string(),
        Value::Null | Value::Bool(_) => "that value".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn boolean_field() -> Value {
        json!({"type": "object", "properties": {"flag": {"type": "boolean"}}})
    }

    fn coerced(schema: Value, args: Value) -> Value {
        let mut args = args;
        coerce_arguments(&schema, &mut args);
        args
    }

    /// The issue's "done when" list, first line: every unambiguous spelling of a boolean.
    #[test]
    fn every_unambiguous_spelling_of_true_and_false_becomes_a_bool() {
        for (written, want) in [
            (json!("True"), true),
            (json!("TRUE"), true),
            (json!("true"), true),
            (json!("yes"), true),
            (json!("on"), true),
            (json!(1), true),
            (json!("1"), true),
            (json!("False"), false),
            (json!("FALSE"), false),
            (json!(0), false),
            (json!("0"), false),
            (json!("no"), false),
            (json!("off"), false),
        ] {
            let out = coerced(boolean_field(), json!({ "flag": written.clone() }));
            assert_eq!(
                out["flag"],
                Value::Bool(want),
                "{written} should have reached the tool as {want}"
            );
        }
    }

    #[test]
    fn a_decimal_integer_written_as_a_string_becomes_a_number() {
        let schema = json!({"type": "object", "properties": {"count": {"type": "integer"}}});
        let out = coerced(schema, json!({"count": "42"}));
        assert_eq!(out["count"], json!(42));
    }

    #[test]
    fn a_container_written_as_a_json_string_becomes_that_container() {
        let schema = json!({"type": "object", "properties": {
            "tags": {"type": "array", "items": {"type": "string"}},
            "options": {"type": "object", "properties": {"deep": {"type": "boolean"}}}
        }});
        let out = coerced(
            schema,
            // The nested `deep` is written stringly and is still inside the encoding, so the walk
            // has to reach it *after* the outer decode — that ordering is the whole trick.
            json!({"tags": "[\"a\"]", "options": "{\"deep\":\"yes\"}"}),
        );
        assert_eq!(out["tags"], json!(["a"]));
        assert_eq!(out["options"]["deep"], json!(true), "{out}");
    }

    /// The rule that keeps the pass from rewriting meaning: what it cannot read, it leaves.
    #[test]
    fn a_value_that_is_not_unambiguous_keeps_its_original_form() {
        let schema = json!({"type": "object", "properties": {
            "flag": {"type": "boolean"},
            "count": {"type": "integer"}
        }});
        for written in [json!("maybe"), json!("yes please"), json!(""), json!({})] {
            let out = coerced(schema.clone(), json!({"flag": written.clone()}));
            assert_eq!(
                out["flag"], written,
                "the tool's own check must be the one to complain"
            );
        }
        // A float is not an integer, and `"42.0"` is not a decimal integer either.
        for written in [json!("42.0"), json!("4e1"), json!("forty")] {
            let out = coerced(schema.clone(), json!({"count": written.clone()}));
            assert_eq!(out["count"], written);
        }
        // Nor is a container for a field that is not that shape: an array for an object stays a
        // string, because the encoding says something the schema did not ask for.
        let objects = json!({"type": "object", "properties": {"options": {"type": "object"}}});
        let out = coerced(objects, json!({"options": "[\"a\"]"}));
        assert_eq!(out["options"], json!("[\"a\"]"));
    }

    #[test]
    fn a_field_the_schema_does_not_name_is_never_touched() {
        let out = coerced(boolean_field(), json!({"flag": true, "other": "True"}));
        assert_eq!(
            out["other"],
            json!("True"),
            "an unnamed field is not the pass's business"
        );
    }

    #[test]
    fn an_already_correct_argument_is_left_exactly_as_it_was() {
        let args = json!({"flag": true});
        assert_eq!(coerced(boolean_field(), args.clone()), args);
        // And an absent field is not invented: the tool's default still applies.
        assert_eq!(coerced(boolean_field(), json!({})), json!({}));
    }

    /// The reader the five call sites use: absent takes the default, present-and-wrong is refused
    /// with the field named, and a coercible value is read rather than lost.
    #[test]
    fn the_boolean_reader_refuses_a_wrong_type_instead_of_defaulting_it() {
        assert!(!bool_arg(&json!({}), "flag").unwrap(), "absent means false");
        assert!(!bool_arg(&json!({"flag": null}), "flag").unwrap());
        assert!(bool_arg(&json!({"flag": "True"}), "flag").unwrap());
        assert!(!bool_arg(&json!({"flag": "off"}), "flag").unwrap());

        let err = bool_arg(&json!({"flag": "maybe"}), "flag").unwrap_err();
        assert!(
            err.to_string().contains("`flag`"),
            "the refusal has to name the argument: {err}"
        );
        assert!(
            err.to_string().contains("\"maybe\""),
            "and the value the model wrote: {err}"
        );
    }
}
