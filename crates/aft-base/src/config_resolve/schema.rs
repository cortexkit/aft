//! Editor schema for aft.jsonc. The raw deserializer defines the file shape;
//! the runtime `Config` contains process state that files may not set.

use crate::config_resolve::{RawAftConfig, RawEditMode, RawPiToolPresentation};
use schemars::{generate::SchemaSettings, JsonSchema, Schema, SchemaGenerator};
use serde_json::{json, Value};
use std::borrow::Cow;

macro_rules! string_schema {
    ($type:ty) => {
        impl JsonSchema for $type {
            fn schema_name() -> Cow<'static, str> {
                stringify!($type).into()
            }

            fn json_schema(_: &mut SchemaGenerator) -> Schema {
                schemars::json_schema!({"type": "string"})
            }
        }
    };
}

// Both enums deliberately preserve unrecognized strings for resolver warnings.
string_schema!(RawEditMode);
string_schema!(RawPiToolPresentation);

pub fn editor_schema() -> Value {
    let mut settings = SchemaSettings::draft2020_12();
    settings.inline_subschemas = true;
    let mut schema = serde_json::to_value(
        settings
            .into_generator()
            .into_root_schema_for::<RawAftConfig>(),
    )
    .expect("serialize schema");
    let root = schema.as_object_mut().expect("AFT config object");
    root.insert("title".into(), json!("AFT configuration"));
    root.insert(
        "$id".into(),
        json!("https://raw.githubusercontent.com/cortexkit/aft/main/assets/aft.schema.json"),
    );
    root.remove("additionalProperties");
    root.insert("unevaluatedProperties".into(), json!(false));

    let fields = root["properties"]
        .as_object_mut()
        .expect("AFT config fields");
    // Annotate optional values with their runtime defaults without filling in
    // missing fields: absence and an explicit choice can merge differently.
    let bash = fields.get_mut("bash").expect("bash schema");
    bash["title"] = json!("Shell commands");
    bash["properties"]["project_filters"]["title"] = json!("Project output filters");
    bash["properties"]["priority"]["title"] = json!("Priority of commands and indexing");
    let defaults = crate::config::BashConfig::default();
    for (key, default) in [
        ("project_filters", json!(defaults.project_filters)),
        // Only the plugin acts on this setting, so `BashConfig` has no field for it.
        ("match_unreadable_text", json!(false)),
        ("priority", json!(defaults.priority)),
        ("linux_scope", json!(defaults.linux_scope)),
        (
            "linux_scope_max_runtime_secs",
            json!(defaults.linux_scope_max_runtime_secs),
        ),
        ("disclaim_privacy", json!(defaults.disclaim_privacy)),
    ] {
        bash["properties"][key]["default"] = default;
    }
    let semantic = &mut fields.get_mut("semantic").expect("semantic schema")["properties"];
    let defaults = crate::config::SemanticBackendConfig::default();
    for (key, default) in [
        ("documents", json!(defaults.documents)),
        ("timeout_ms", json!(defaults.timeout_ms)),
        ("query_timeout_ms", json!(defaults.query_timeout_ms)),
        ("max_batch_size", json!(defaults.max_batch_size)),
        ("max_files", json!(defaults.max_files)),
    ] {
        semantic[key]["default"] = default;
    }
    fields.get_mut("lsp").expect("lsp schema")["properties"]["idle_shutdown"]["default"] =
        json!(true);
    fields.get_mut("secrets").expect("secrets schema")["properties"]["local"]["properties"]
        ["enabled"]["default"] = json!(false);
    let file_access = fields.get_mut("file_access").expect("file access schema");
    file_access["title"] = json!("File access");
    let outside = &mut file_access["properties"]["outside_project"];
    outside["title"] = json!("Access outside the project");
    outside["default"] = json!(crate::config::OutsideProject::default());
    let approvals = fields.get_mut("approvals").expect("approvals schema");
    approvals["title"] = json!("Approvals");
    let card_check = &mut approvals["properties"]["card_check"];
    card_check["title"] = json!("Verify it's you for approvals");
    card_check["default"] = json!("tap");
    let sandbox = fields.get_mut("sandbox").expect("sandbox schema");
    sandbox["title"] = json!("Command sandbox");
    let head = &mut sandbox["properties"]["profile"]["properties"]["head"];
    head["description"] = json!("Choose how strictly AFT limits a main agent's shell commands.");
    head["default"] = json!(crate::config::SandboxRoles::SERVICE_HEAD_DEFAULT);
    let close_data = &mut sandbox["properties"]["close_cortexkit_data"];
    close_data["title"] = json!("Keep file tools out of the CortexKit data folder");
    close_data["default"] = json!(crate::config::SandboxConfig::default().close_cortexkit_data);
    let escape = &mut sandbox["properties"]["escape"];
    escape["title"] = json!("Sandbox escape");
    escape["default"] = json!(crate::config::SandboxEscape::default());
    sandbox["properties"]["programs"]["title"] = json!("Programs that ask before they start");
    let route = &mut sandbox["properties"]["worker_escape_route"];
    route["title"] = json!("Worker requests to run outside the sandbox");
    route["default"] = json!(crate::config::SandboxWorkerEscapeRoute::default());
    // Only the active harness is interpreted as settings. Keep the other
    // blocks opaque and omit top-level-only keys from harness suggestions.
    let mut harness_fields = fields.clone();
    harness_fields.remove("harnesses");
    harness_fields.retain(|name, _| name != "approvals");
    harness_fields["bash"]["properties"]
        .as_object_mut()
        .expect("bash override fields")
        .remove("project_filters");
    harness_fields["sandbox"]["properties"]
        .as_object_mut()
        .expect("sandbox override fields")
        .retain(|key, _| {
            !matches!(
                key.as_str(),
                "escape" | "programs" | "close_cortexkit_data" | "worker_escape_route"
            )
        });
    fields.get_mut("harnesses").expect("harness schema")["additionalProperties"] = json!({
        "properties": harness_fields,
    });
    exclude_null(&mut schema);
    schema
}

// Rust uses Option for presence. Settings may be omitted, but explicit null
// is not part of the current settings format.
fn exclude_null(schema: &mut Value) {
    if *schema == Value::Bool(true) {
        *schema = json!({"not": {"type": "null"}});
        return;
    }
    let Some(node) = schema.as_object_mut() else {
        return;
    };
    if node.get("default") == Some(&Value::Null) {
        node.remove("default");
    }
    if let Some(Value::Array(types)) = node.get_mut("type") {
        types.retain(|kind| kind != "null");
        if types.len() == 1 {
            let kind = types[0].clone();
            node.insert("type".into(), kind);
        }
    }
    if let Some(Value::Array(values)) = node.get_mut("enum") {
        values.retain(|value| !value.is_null());
    }
    for keyword in ["anyOf", "oneOf", "allOf"] {
        if let Some(Value::Array(branches)) = node.get_mut(keyword) {
            branches.retain(|branch| branch.get("type").and_then(Value::as_str) != Some("null"));
            for branch in branches {
                exclude_null(branch);
            }
        }
    }
    if let Some(Value::Object(fields)) = node.get_mut("properties") {
        for child in fields.values_mut() {
            exclude_null(child);
        }
    }
    for keyword in ["items", "additionalProperties"] {
        if let Some(child) = node.get_mut(keyword) {
            exclude_null(child);
        }
    }
    if !node.contains_key("type")
        && !node.contains_key("const")
        && !node.contains_key("not")
        && !node.contains_key("oneOf")
    {
        node.insert("not".into(), json!({"type": "null"}));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;
    use std::collections::BTreeMap;

    #[test]
    fn config_schema_keys_match_the_raw_parser() {
        struct Fields<'a>(&'a mut &'static [&'static str]);
        impl<'de> serde::Deserializer<'de> for Fields<'_> {
            type Error = serde::de::value::Error;
            fn deserialize_any<V: serde::de::Visitor<'de>>(
                self,
                _: V,
            ) -> Result<V::Value, Self::Error> {
                Err(serde::de::Error::custom("field probe"))
            }
            fn deserialize_struct<V: serde::de::Visitor<'de>>(
                self,
                _: &'static str,
                fields: &'static [&'static str],
                visitor: V,
            ) -> Result<V::Value, Self::Error> {
                *self.0 = fields;
                self.deserialize_any(visitor)
            }
            serde::forward_to_deserialize_any! { bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes byte_buf option unit unit_struct newtype_struct seq tuple tuple_struct map enum identifier ignored_any }
        }
        let mut parser_fields = &[][..];
        assert!(RawAftConfig::deserialize(Fields(&mut parser_fields)).is_err());
        assert!(!parser_fields.is_empty());
        let schema = editor_schema();
        let schema_fields = schema["properties"].as_object().unwrap();
        // `dev` holds hidden benchmark settings, kept out of the editor schema
        // on purpose (`#[schemars(skip)]` on `RawAftConfig::dev`).
        let parser_fields: Vec<&str> = parser_fields
            .iter()
            .copied()
            .filter(|key| *key != "dev")
            .collect();
        assert_eq!(schema_fields.len(), parser_fields.len());
        for key in parser_fields {
            assert!(schema_fields.contains_key(key), "missing {key}");
        }
    }

    #[test]
    fn config_schema_suggests_sandbox_escape_only_at_top_level() {
        let schema = editor_schema();
        let sandbox = &schema["properties"]["sandbox"];
        assert_eq!(sandbox["title"], "Command sandbox");
        let escape = &sandbox["properties"]["escape"];
        assert_eq!(escape["title"], "Sandbox escape");
        assert_eq!(escape["enum"], json!(["allow", "ask"]));
        assert_eq!(escape["default"], "ask");

        let harness = schema
            .pointer("/properties/harnesses/additionalProperties/properties/sandbox/properties")
            .and_then(Value::as_object)
            .expect("harness sandbox properties");
        assert!(harness.contains_key("profile"));
        assert!(!harness.contains_key("escape"));
        assert!(!harness.contains_key("worker_escape_route"));
        let route = &sandbox["properties"]["worker_escape_route"];
        assert_eq!(route["title"], "Worker requests to run outside the sandbox");
        assert_eq!(route["enum"], json!(["person", "head"]));
        assert_eq!(route["default"], "person");
    }

    fn annotations<'a>(
        node: &'a Value,
        path: &str,
        found: &mut BTreeMap<(String, &'a str), &'a str>,
    ) {
        for keyword in ["description", "markdownDescription"] {
            if let Some(text) = node.get(keyword).and_then(Value::as_str) {
                assert!(
                    found.insert((path.to_owned(), keyword), text).is_none(),
                    "duplicate {keyword} at {path}"
                );
            }
        }
        if let Some(properties) = node.get("properties").and_then(Value::as_object) {
            for (name, child) in properties {
                annotations(child, &format!("{path}.{name}"), found);
            }
        }
        for (keyword, suffix) in [("additionalProperties", ".*"), ("items", "[]")] {
            if let Some(child) = node.get(keyword) {
                annotations(child, &format!("{path}{suffix}"), found);
            }
        }
        for keyword in ["oneOf", "anyOf", "allOf"] {
            if let Some(branches) = node.get(keyword).and_then(Value::as_array) {
                for branch in branches {
                    // Object branches do not change the path users type. The
                    // bash shorthand, however, has its own separate hover.
                    if branch.get("type").and_then(Value::as_str) == Some("boolean") {
                        annotations(branch, &format!("{path}<boolean>"), found);
                    } else {
                        annotations(branch, path, found);
                    }
                }
            }
        }
    }

    #[test]
    fn config_schema_preserves_legacy_editor_annotations() {
        let legacy: Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/config_schema/legacy_editor_schema.json"
        ))
        .unwrap();
        let generated = editor_schema();
        let (mut expected, mut actual) = (BTreeMap::new(), BTreeMap::new());
        annotations(&legacy, "", &mut expected);
        annotations(&generated, "", &mut actual);
        assert!(
            expected.len() >= 244,
            "legacy schema snapshot is incomplete"
        );
        for (key, text) in expected {
            // These descriptions explained a spelling that has been retired.
            if key.0.ends_with(".bash<boolean>")
                || key.0.ends_with(".lsp.idle_minutes")
                || key.0.ends_with(".inspect.duplicates.expected_mirrors")
                || key.0.ends_with(".initialization_options")
                || key.0.ends_with(".restrict_to_project_root")
                || key.0.ends_with(".sandbox")
                || key.0.ends_with(".sandbox.profile")
                || key.0.ends_with(".sandbox.write_allow")
                || key.0.ends_with(".api_key_env")
            {
                continue;
            }
            // The old text named folders that the settings file no longer has.
            if key == (String::new(), "description") {
                continue;
            }
            if key.1 == "description" && key.0.ends_with(".remote_exec.default_demand") {
                assert!(actual.get(&key).is_some_and(|description| {
                    description.starts_with(&text)
                        && description.contains(",net")
                        && description.contains(",offline")
                }));
                continue;
            }
            // The index of an idle checkout leaves the disk now, too. The others
            // said less, or something else, than the program does.
            if key.1 == "description"
                && [
                    ".backup.enabled",
                    ".checkout_hours",
                    ".remote_exec.enabled",
                    ".sandbox.read_deny",
                    ".bash<object>.memory_limit_mib",
                    ".bash.memory_limit_mib",
                ]
                .iter()
                .any(|suffix| key.0.ends_with(suffix))
            {
                continue;
            }
            if key.1 == "description" && key.0.ends_with(".api_key") {
                assert!(actual
                    .get(&key)
                    .is_some_and(|description| description.contains("{env:NAME}")));
                continue;
            }
            // These defaults changed; the shipped schema pins their new descriptions.
            if key.1 == "description"
                && [
                    ".semantic.backend",
                    ".semantic.model",
                    ".search.rerank",
                    ".search.rerank.backend",
                    ".search.rerank.model",
                    ".github.shim",
                ]
                .iter()
                .any(|suffix| key.0.ends_with(suffix))
            {
                assert!(
                    actual.contains_key(&key),
                    "missing description at {}",
                    key.0
                );
                continue;
            }
            if key.0.ends_with(".storage.cache_dir") || key.0.ends_with(".formatter") {
                assert!(actual
                    .get(&key)
                    .is_some_and(|actual| actual.starts_with(text)));
                continue;
            }
            assert_eq!(
                actual.get(&key),
                Some(&text),
                "missing or changed {} at {}",
                key.1,
                key.0
            );
        }
    }

    #[test]
    fn config_schema_suggests_every_inspect_category() {
        let schema = editor_schema();
        for path in [
            "/properties",
            "/properties/harnesses/additionalProperties/properties",
        ] {
            let categories =
                &schema.pointer(path).unwrap()["inspect"]["properties"]["categories"]["properties"];
            assert_eq!(
                categories.as_object().unwrap().len(),
                crate::config::InspectCategories::KEYS.len()
            );
            for name in crate::config::InspectCategories::KEYS {
                assert_eq!(categories[name]["type"], "boolean");
                assert_eq!(categories[name]["default"], true);
            }
        }
    }

    #[test]
    fn config_schema_uses_canonical_settings_shapes() {
        let schema = editor_schema();
        let fields = &schema["properties"];
        assert_eq!(fields["bash"]["type"], "object");
        assert_eq!(
            fields["lsp"]["properties"]["idle_minutes"]["type"],
            "integer"
        );
        let shutdown = &fields["lsp"]["properties"]["idle_shutdown"];
        assert_eq!(shutdown["type"], "boolean");
        assert_eq!(shutdown["default"], true);
        let pair = schema
            .pointer("/properties/inspect/properties/duplicates/properties/expected_mirrors/items")
            .unwrap();
        assert_eq!(pair["properties"]["source"]["type"], "string");
        assert_eq!(pair["properties"]["mirror"]["type"], "string");
        let options = schema.pointer("/properties/lsp/properties/servers/additionalProperties/properties/initialization_options").unwrap();
        assert_eq!(options["type"], "string");
        let cache = &fields["storage"]["properties"]["cache_dir"];
        let choices = cache["oneOf"].as_array().unwrap();
        assert_eq!(choices.len(), 3);
        for (choice, kind) in choices.iter().zip(["default", "main_disk", "dir"]) {
            assert_eq!(choice["type"], "object");
            assert_eq!(choice["properties"]["kind"]["const"], kind);
            assert_eq!(choice["additionalProperties"], false);
            if kind == "dir" {
                assert_eq!(choice["properties"]["path"]["type"], "string");
                assert_eq!(choice["required"], json!(["kind", "path"]));
            } else {
                assert!(choice["properties"].get("path").is_none());
                assert_eq!(choice["required"], json!(["kind"]));
            }
        }
    }
}
