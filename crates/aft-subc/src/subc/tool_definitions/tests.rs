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

#[test]
fn native_overrides_are_available_for_their_tools_and_presets() {
    let tools = || base_names().chain(std::iter::once("bash_watch"));
    for (preset, expected) in [
        ("head", &["bash_watch"][..]),
        (
            "worker",
            &["bash", "bash_status", "bash_watch", "powershell"],
        ),
        ("reader", &[]),
    ] {
        let names = tools()
            .filter(|name| preset_tool(preset, name).is_some())
            .collect::<BTreeSet<_>>();
        assert_eq!(names, expected.iter().copied().collect(), "{preset}");

        let bash = if preset == "reader" {
            &[][..]
        } else {
            &["bash"]
        };
        let remote = tools()
            .filter(|name| remote_tool(Some(preset), name).is_some())
            .collect::<BTreeSet<_>>();
        assert_eq!(remote, bash.iter().copied().collect(), "remote {preset}");
        for remote_runs in [false, true] {
            let saved = tools()
                .filter(|name| local_secret_tool(Some(preset), name, remote_runs).is_some())
                .collect::<BTreeSet<_>>();
            assert_eq!(
                saved,
                bash.iter().copied().collect(),
                "saved keys {preset}, remote={remote_runs}"
            );
        }
    }

    let revisions = tools()
        .filter(|name| revision_tool(name).is_some())
        .collect::<BTreeSet<_>>();
    assert_eq!(revisions, BTreeSet::from(["read", "outline", "zoom"]));
}
