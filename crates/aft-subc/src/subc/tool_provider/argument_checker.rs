//! Compiling a tool's description into the checker for its arguments.

use jsonschema::{Draft, ValidationError, Validator};
use serde_json::Value;

/// Compile a built-in tool description.
///
/// The library first checks each description against its own rules for the
/// draft it is read as, and keeps those rules for the life of the process: 38
/// MB for 2020-12, the draft the descriptions name, and 12 MB for draft 7. The
/// descriptions use only keywords that mean the same in both, which the tests
/// below make sure of, so they are read as draft 7. Only the default for
/// `format` differs, so it is set to 2020-12's: a note, not a check.
pub(super) fn compile(description: &Value) -> Result<Validator, ValidationError<'static>> {
    jsonschema::options()
        .with_draft(Draft::Draft7)
        .should_validate_formats(false)
        .build(description)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subc::tool_provider::versions;
    use serde_json::json;

    /// Keywords that check the same thing in draft 7 and in 2020-12, or check
    /// nothing in either.
    const SAME_IN_BOTH: &[&str] = &[
        "$comment",
        "$schema",
        "additionalProperties",
        "allOf",
        "anyOf",
        "const",
        "default",
        "deprecated",
        "description",
        "else",
        "enum",
        "examples",
        "exclusiveMaximum",
        "exclusiveMinimum",
        "format",
        "if",
        "items",
        "maxItems",
        "maxLength",
        "maxProperties",
        "maximum",
        "minItems",
        "minLength",
        "minProperties",
        "minimum",
        "multipleOf",
        "not",
        "oneOf",
        "pattern",
        "patternProperties",
        "properties",
        "propertyNames",
        "required",
        "then",
        "title",
        "type",
        "uniqueItems",
    ];

    /// Every keyword of `schema` that draft 7 ignores or reads differently,
    /// with where it stands.
    fn unreadable(schema: &Value, at: &str, found: &mut Vec<String>) {
        let Some(schema) = schema.as_object() else {
            return;
        };
        for (keyword, value) in schema {
            let at = format!("{at}/{keyword}");
            // A list of `items` is a tuple in draft 7 and an error in 2020-12.
            let tuple = keyword == "items" && value.is_array();
            // `x-` keys are notes for AFT's own hosts.
            if tuple || !(SAME_IN_BOTH.contains(&keyword.as_str()) || keyword.starts_with("x-")) {
                found.push(at);
                continue;
            }
            match keyword.as_str() {
                "properties" | "patternProperties" => {
                    for (name, schema) in value.as_object().into_iter().flatten() {
                        unreadable(schema, &format!("{at}/{name}"), found);
                    }
                }
                "allOf" | "anyOf" | "oneOf" => {
                    for schema in value.as_array().into_iter().flatten() {
                        unreadable(schema, &at, found);
                    }
                }
                "additionalProperties"
                | "else"
                | "if"
                | "items"
                | "not"
                | "propertyNames"
                | "then" => unreadable(value, &at, found),
                _ => {}
            }
        }
    }

    #[test]
    fn every_description_uses_only_keywords_that_draft_7_reads_as_2020_12_does() {
        let mut checked = 0;
        for tool in versions::current_pin_tools() {
            let mut found = Vec::new();
            unreadable(&tool.input_schema, "", &mut found);
            assert!(
                found.is_empty(),
                "the description of {} uses keywords that its argument checker \
                 would ignore or misread: {found:?}. See `compile`.",
                tool.name
            );
            compile(&versions::validator_schema(tool)).unwrap();
            checked += 1;
        }
        assert!(checked >= 40, "only {checked} descriptions checked");
    }

    #[test]
    fn a_keyword_that_only_2020_12_knows_is_refused() {
        for (keyword, value) in [
            ("prefixItems", json!([{"type": "string"}])),
            ("unevaluatedProperties", json!(false)),
            ("unevaluatedItems", json!(false)),
            ("dependentRequired", json!({"a": ["b"]})),
            ("dependentSchemas", json!({"a": {"required": ["b"]}})),
            ("minContains", json!(2)),
            ("maxContains", json!(2)),
            ("$dynamicRef", json!("#node")),
            // Known to both, with different meanings.
            ("$ref", json!("#/properties/a")),
            ("contentEncoding", json!("base64")),
            ("items", json!([{"type": "string"}])),
        ] {
            let part = json!({(keyword): value});
            for (place, schema) in [
                ("", part.clone()),
                ("/properties/a", json!({"properties": {"a": part}})),
                ("/items", json!({"items": part})),
                ("/anyOf", json!({"anyOf": [{"type": "string"}, part]})),
                (
                    "/additionalProperties",
                    json!({"additionalProperties": part}),
                ),
            ] {
                let mut found = Vec::new();
                unreadable(&schema, "", &mut found);
                assert_eq!(found, [format!("{place}/{keyword}")]);
            }
        }
    }

    /// Values of every kind, alone and in each argument of `schema`, beside
    /// arguments that are missing or that the tool doesn't have.
    fn calls(schema: &Value) -> Vec<Value> {
        let values = [
            json!(null),
            json!(true),
            json!(-1),
            json!(2.5),
            json!("x"),
            json!(["x", 1]),
            json!([{"path": 1}]),
            json!({"nope": 1}),
        ];
        let mut calls = values.to_vec();
        for name in schema["properties"].as_object().unwrap().keys() {
            for value in &values {
                calls.push(json!({(name): value}));
                calls.push(json!({(name): value, "nope": 1}));
            }
        }
        calls
    }

    #[test]
    fn both_drafts_name_the_same_errors_in_the_same_order() {
        // The rules of 2020-12 need more stack to compile than a test has.
        let compared = std::thread::Builder::new()
            .stack_size(16 << 20)
            .spawn(|| {
                let errors = |checker: &Validator, call: &Value| {
                    checker
                        .iter_errors(call)
                        .map(|error| (error.instance_path.to_string(), error.to_string()))
                        .collect::<Vec<_>>()
                };
                let mut compared = 0;
                for tool in versions::current_pin_tools() {
                    let ours = compile(&tool.input_schema).unwrap();
                    let named = jsonschema::validator_for(&tool.input_schema).unwrap();
                    for call in calls(&tool.input_schema) {
                        let expected = errors(&named, &call);
                        compared += usize::from(!expected.is_empty());
                        assert_eq!(errors(&ours, &call), expected, "{}: {call}", tool.name);
                    }
                }
                compared
            })
            .unwrap()
            .join()
            .unwrap();
        assert!(compared > 1_000, "only {compared} refused calls compared");
    }

    #[test]
    fn a_format_stays_a_note() {
        let checker = compile(&json!({"type": "string", "format": "ipv4"})).unwrap();
        assert!(checker.is_valid(&json!("no address")));
    }
}
