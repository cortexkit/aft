use serde_json::{Map, Value};

pub(super) fn schema(schema: &Map<String, Value>) -> Result<(), String> {
    if schema.get("type").and_then(Value::as_str) != Some("object")
        || schema
            .get("properties")
            .and_then(Value::as_object)
            .is_none()
    {
        return Err("schema must be an object with properties".into());
    }
    if schema.contains_key("description") {
        return Err("put the tool description in `parts`, not schema.description".into());
    }
    keywords(schema, "schema")
}

// JSON Schema permits unknown keywords. These files are hand-edited, so a
// misspelling should fail rather than silently dropping a model constraint.
fn keywords(schema: &Map<String, Value>, path: &str) -> Result<(), String> {
    for (key, value) in schema {
        let path = format!("{path}.{key}");
        match key.as_str() {
            "properties" => {
                if let Some(properties) = value.as_object() {
                    for (name, property) in properties {
                        child(property, &format!("{path}.{name}"))?;
                    }
                }
            }
            "anyOf" | "allOf" | "oneOf" | "prefixItems" => {
                if let Some(arms) = value.as_array() {
                    for (index, arm) in arms.iter().enumerate() {
                        child(arm, &format!("{path}[{index}]"))?;
                    }
                }
            }
            "items" | "additionalProperties" => child(value, &path)?,
            "$schema" | "type" | "description" | "required" | "enum" | "const" | "minimum"
            | "maximum" | "exclusiveMinimum" | "exclusiveMaximum" | "minItems" | "maxItems"
            | "minLength" | "maxLength" => {}
            _ => return Err(format!("unknown JSON Schema keyword `{path}`")),
        }
    }
    if let Some(required) = schema.get("required").and_then(Value::as_array) {
        for field in required {
            if !field.as_str().is_some_and(|field| {
                schema
                    .get("properties")
                    .is_some_and(|props| props.get(field).is_some())
            }) {
                return Err(format!(
                    "`{path}.required` names undeclared argument {field}"
                ));
            }
        }
    }
    Ok(())
}

fn child(value: &Value, path: &str) -> Result<(), String> {
    if let Some(object) = value.as_object() {
        keywords(object, path)?;
    }
    Ok(())
}
