use std::collections::BTreeSet;

use super::*;

#[test]
fn every_tool_definition_composes_and_validates() {
    // Read the path at run time: a compiled-in one names whichever checkout built
    // the test.
    let root = std::env::var_os("CARGO_MANIFEST_DIR").unwrap();
    let paths = std::fs::read_dir(std::path::Path::new(&root).join("src/tool_definitions"))
        .unwrap()
        .map(|file| file.unwrap().path());
    let found: BTreeSet<_> = paths
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .map(|path| path.file_stem().unwrap().to_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        found,
        DEFINITIONS.keys().map(|name| (*name).into()).collect()
    );
    for (name, source) in sources::SOURCES {
        let composed = Definition::load(source).unwrap_or_else(|error| panic!("{name}: {error}"));
        assert_eq!(
            composed.entries.len(),
            DEFINITIONS[name].entries.len(),
            "{name}"
        );
        for (variant, entry) in composed.entries {
            jsonschema::draft202012::meta::validate(&entry.schema)
                .unwrap_or_else(|error| panic!("{name} {variant:?}: {error}"));
        }
    }
}

#[test]
fn malformed_tool_definitions_fail_validation() {
    let broken = |change: fn(&mut Value), expected: &str| {
        let mut definition = json!({
            "schema": {"type": "object", "properties": {"a": {"type": "string"}}},
            "parts": ["Use ", {"tool": "read"}],
            "overlays": [{"condition": "worker"}],
        });
        change(&mut definition);
        let Err(error) = Definition::load(&definition.to_string()) else {
            panic!("accepted a malformed definition: {definition}");
        };
        assert!(error.contains(expected), "{error}");
    };
    broken(|d| d["typo"] = true.into(), "unknown field `typo`");
    broken(
        |d| d["overlays"][0]["condition"] = "admin".into(),
        "unknown variant `admin`",
    );
    broken(
        |d| d["overlays"][0]["arguments"] = json!({"typo": []}),
        "unknown field `typo`",
    );
    broken(
        |d| d["parts"][1]["typo"] = true.into(),
        "untagged enum Part",
    );
    broken(
        |d| d["schema"]["properties"]["a"]["typo"] = true.into(),
        "schema.properties.a.typo",
    );
    broken(
        |d| d["overlays"][0]["arguments"] = json!({"remove": ["b"]}),
        "absent argument `b`",
    );
    broken(
        |d| d["overlays"][0]["parts"] = json!([{"op": "splice", "at": -3}]),
        "out of bounds",
    );
}

// Remove this compatibility test when the TypeScript plugins and their five
// schema fixtures are removed.
#[test]
fn rust_tool_definitions_match_legacy_plugin_artifacts() {
    let parse = |src: &str| serde_json::from_str::<Value>(src).unwrap();
    let base = parse(include_str!("../../subc_tool_schemas.json"));
    let presets = parse(include_str!("../../subc_tool_presets.json"));
    let remote = parse(include_str!("../../subc_tool_remote_schemas.json"));
    let saved = parse(include_str!("../../subc_tool_local_secret_schemas.json"));
    let revisions = parse(include_str!("../../subc_tool_revision_schemas.json"));

    let names = |map: &Value| {
        map.as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<BTreeSet<_>>()
    };
    assert_eq!(
        base_names().map(str::to_owned).collect::<BTreeSet<_>>(),
        names(&base),
        "base tools"
    );
    let tools: BTreeSet<_> = base_names().chain(std::iter::once("bash_watch")).collect();
    for name in tools {
        let base_entry = base.get(name);
        if let Some(expected) = base_entry {
            compare(
                name,
                "base (HELLO)",
                expected,
                entry(name, Variant::default()).unwrap(),
            );
        }
        for preset in ["head", "worker", "reader"] {
            let preset_entry = presets[preset].get(name);
            let remote_entry = remote[preset].get(name);
            assert_eq!(
                preset_tool(preset, name).is_some(),
                preset_entry.is_some(),
                "{name}, preset {preset}"
            );
            assert_eq!(
                remote_tool(Some(preset), name).is_some(),
                remote_entry.is_some(),
                "{name}, remote {preset}"
            );
            assert_eq!(
                revision_tool(name).is_some(),
                revisions.get(name).is_some(),
                "{name}, revisions"
            );
            for remote_runs in [false, true] {
                let saved_entry =
                    saved[if remote_runs { "remote" } else { "local" }][preset].get(name);
                assert_eq!(
                    local_secret_tool(Some(preset), name, remote_runs).is_some(),
                    saved_entry.is_some(),
                    "{name}, saved_keys {preset}, remote={remote_runs}"
                );
                for (revision_reads, saved_keys) in
                    [(false, false), (true, false), (false, true), (true, true)]
                {
                    // This is the retired selection rule, retained only to derive
                    // the expected result for combinations absent from a fixture.
                    let expected = saved_keys
                        .then_some(saved_entry)
                        .flatten()
                        .or(remote_runs.then_some(remote_entry).flatten())
                        .or(revision_reads.then(|| revisions.get(name)).flatten())
                        .or(preset_entry)
                        .or(base_entry);
                    if let Some(expected) = expected {
                        let context = format!("{preset}, remote={remote_runs}, saved_keys={saved_keys}, revisions={revision_reads}");
                        let variant =
                            catalog_variant(preset, remote_runs, revision_reads, saved_keys);
                        compare(name, &context, expected, entry(name, variant).unwrap());
                    }
                }
            }
        }
    }
    for map in [
        &presets["head"],
        &presets["worker"],
        &remote["head"],
        &remote["worker"],
        &saved["local"]["head"],
        &saved["local"]["worker"],
        &saved["remote"]["head"],
        &saved["remote"]["worker"],
        &revisions,
    ] {
        for name in names(map) {
            assert!(
                stock(&name).is_some(),
                "legacy artifact has unknown tool {name}"
            );
        }
    }
}

fn compare(name: &str, context: &str, expected: &Value, actual: &Entry) {
    let mut schema = expected.clone();
    let object = schema.as_object_mut().unwrap();
    let parts = object.remove(description_parts::FIELD).unwrap();
    let flat = object.remove("description").unwrap();
    let mut consumer_only = BTreeSet::new();
    object
        .get_mut("properties")
        .and_then(Value::as_object_mut)
        .unwrap()
        .retain(|name, property| {
            if property["x-aft-consumer-only"] == true {
                consumer_only.insert(name.clone());
                false
            } else {
                true
            }
        });
    if let Some(required) = object.get_mut("required").and_then(Value::as_array_mut) {
        required.retain(|name| !consumer_only.contains(name.as_str().unwrap()));
    }
    compare_at(name, context, "schema", &schema, &actual.schema);
    compare_at(name, context, "parts", &parts, &actual.parts);
    compare_at(
        name,
        context,
        "description",
        &flat,
        &Value::String(actual.flat.clone()),
    );
    assert_eq!(
        serde_json::to_vec(&schema).unwrap(),
        serde_json::to_vec(&actual.schema).unwrap(),
        "{name}.json ({context}): serialized schema bytes differ"
    );
}

fn compare_at(name: &str, context: &str, path: &str, legacy: &Value, rust: &Value) {
    match (legacy, rust) {
        (Value::Object(a), Value::Object(b)) => {
            for key in a.keys().chain(b.keys()).collect::<BTreeSet<_>>() {
                let path = format!("{path}.{key}");
                let old = a
                    .get(key)
                    .unwrap_or_else(|| panic!("{name}.json ({context}): unexpected {path}"));
                let new = b
                    .get(key)
                    .unwrap_or_else(|| panic!("{name}.json ({context}): missing {path}"));
                compare_at(name, context, &path, old, new);
            }
        }
        (Value::Array(a), Value::Array(b)) => {
            for (index, (old, new)) in a.iter().zip(b).enumerate() {
                compare_at(name, context, &format!("{path}[{index}]"), old, new);
            }
            assert_eq!(
                a.len(),
                b.len(),
                "{name}.json ({context}): {path} length (legacy vs Rust)"
            );
        }
        _ => assert_eq!(
            legacy, rust,
            "{name}.json ({context}): {path} (legacy vs Rust)"
        ),
    }
}
