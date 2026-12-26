use std::collections::{BTreeMap, BTreeSet};

use cortexkit_role_tool_provider::{call::SchemaPin, catalog::CatalogTool};

use super::{
    latest,
    served::{Pin, Table, Version, SOURCE},
    versions,
};

const REGENERATE: &str =
    "AFT_SERVED_TOOL_VIEWS_OUT=crates/aft-subc/src/subc/tool_views/served.json \
    cargo test -p aft-subc --lib regenerate_served_tool_views -- --ignored";

fn generate<'a>(kept: &Table, catalog: impl IntoIterator<Item = &'a CatalogTool>) -> Table {
    let mut next = kept.clone();
    let mut family_schemas = BTreeMap::new();
    for (family, template, schema) in latest::families() {
        let schema_key = format!("{}:{}", schema.name, schema.revision);
        next.record_schemas.insert(schema_key.clone(), schema);
        // Keep the published JSON member order when the template is unchanged.
        if next.templates.get(family) != Some(&template) {
            next.templates.insert(family.to_owned(), template);
        }
        family_schemas.insert(family, schema_key);
    }

    let mut seen_schemas = BTreeSet::new();
    let mut new_pins = BTreeMap::new();
    for tool in catalog {
        let Some(family) = latest::family(tool) else {
            continue;
        };
        // A digest ignores help, so refresh its schema even when the pin stays
        // unchanged. As with the catalog, use the first occurrence of a variant.
        if seen_schemas.insert(&tool.schema_digest)
            && next.schemas.get(&tool.schema_digest) != Some(&tool.input_schema)
        {
            next.schemas
                .insert(tool.schema_digest.clone(), tool.input_schema.clone());
        }
        let legacy = || {
            SchemaPin::new(&tool.name, &tool.schema_digest, tool.semantics)
                .encode()
                .expect("current legacy pin")
        };
        let legacy_version = Version::Legacy {
            semantics: tool.semantics,
        };
        let pin = |version| Pin {
            tool: tool.name.clone(),
            version,
            schema: tool.schema_digest.clone(),
            family: family.into(),
            record_schema: family_schemas[family].clone(),
            template_revision: 0,
        };
        if let Some(version) = tool.version {
            new_pins
                .entry(tool.schema_pin().encode().expect("current versioned pin"))
                .or_insert_with(|| {
                    pin(Version::Versioned {
                        major: version.major,
                    })
                });
        } else {
            new_pins
                .entry(legacy())
                .or_insert_with(|| pin(legacy_version));
        }
        // These are the only tools that offered a legacy view for each new
        // catalog variant. Other tools keep their already-published legacy pins.
        if matches!(tool.name.as_str(), "bash" | "patch") {
            new_pins
                .entry(legacy())
                .or_insert_with(|| pin(legacy_version));
        }
    }

    let mut family_revisions = BTreeMap::<String, u64>::new();
    for (encoded, old) in &kept.pins {
        let mut pin = new_pins.remove(encoded).unwrap_or_else(|| old.clone());
        pin.template_revision = old.template_revision;
        if let Some(schema) = family_schemas.get(pin.family.as_str()) {
            pin.record_schema = schema.clone();
        }
        if next.manifest(&pin) != kept.manifest(old) {
            pin.template_revision += 1;
        }
        family_revisions
            .entry(pin.family.clone())
            .and_modify(|revision| *revision = (*revision).max(pin.template_revision))
            .or_insert(pin.template_revision);
        next.pins.insert(encoded.clone(), pin);
    }
    for (encoded, mut pin) in new_pins {
        pin.template_revision = family_revisions.get(&pin.family).copied().unwrap_or(1);
        next.pins.insert(encoded, pin);
    }

    let schemas: BTreeSet<_> = next.pins.values().map(|pin| pin.schema.as_str()).collect();
    let templates: BTreeSet<_> = next.pins.values().map(|pin| pin.family.as_str()).collect();
    let records: BTreeSet<_> = next
        .pins
        .values()
        .map(|pin| pin.record_schema.as_str())
        .collect();
    next.schemas.retain(|key, _| schemas.contains(key.as_str()));
    next.templates
        .retain(|key, _| templates.contains(key.as_str()));
    next.record_schemas
        .retain(|key, _| records.contains(key.as_str()));
    next
}

fn generated_json() -> String {
    let next = generate(&Table::parse(), versions::current_pin_tools());
    format!("{}\n", serde_json::to_string_pretty(&next).unwrap())
}

#[test]
fn committed_served_tool_views_match_the_generator() {
    assert!(
        generated_json() == SOURCE,
        "regenerate the committed tool view table: {REGENERATE}"
    );
}

#[test]
#[ignore = "explicit tool view table regeneration"]
fn regenerate_served_tool_views() {
    let path = std::env::var_os("AFT_SERVED_TOOL_VIEWS_OUT")
        .unwrap_or_else(|| panic!("choose an output path: {REGENERATE}"));
    std::fs::write(path, generated_json()).expect("write generated tool view table");
}

#[test]
fn changing_catalog_help_only_raises_revisions_for_the_affected_schema() {
    let kept = Table::parse();
    let mut catalog: Vec<_> = versions::current_pin_tools().cloned().collect();
    let digest = catalog
        .iter()
        .find(|tool| tool.name == "bash" && tool.input_schema["properties"].get("runon").is_some())
        .unwrap()
        .schema_digest
        .clone();
    let description = serde_json::json!("Describe the simulated command in a few words.");
    for tool in catalog
        .iter_mut()
        .filter(|tool| tool.schema_digest == digest)
    {
        tool.input_schema["properties"]["description"]["description"] = description.clone();
    }
    let next = generate(&kept, &catalog);
    assert_eq!(next.pins.len(), kept.pins.len());

    let mut affected = BTreeSet::new();
    for (encoded, pin) in &kept.pins {
        let old = kept.manifest(pin);
        let new = next.manifest(&next.pins[encoded]);
        if pin.schema != digest {
            assert_eq!(new, old, "unrelated pin changed: {encoded}");
            continue;
        }
        affected.insert(&encoded[..3]);
        let mut expected = old;
        expected.template_revision += 1;
        expected.tool.as_mut().unwrap().input_schema["properties"]["description"]["description"] =
            description.clone();
        assert!(new.check_pin(encoded).unwrap());
        assert_eq!(
            new, expected,
            "only the description and revision should change: {encoded}"
        );
    }
    assert_eq!(affected, BTreeSet::from(["tp1", "tp2"]));
}

#[test]
fn new_pin_inherits_the_highest_family_revision_without_dropping_retired_pins() {
    let kept = Table::parse();
    let mut tool = versions::current_pin_tools()
        .find(|tool| tool.name == "read")
        .unwrap()
        .clone();
    tool.input_schema["properties"]["new_option"] = serde_json::json!({"type":"boolean"});
    tool.schema_digest =
        cortexkit_role_tool_provider::catalog::schema_digest(&tool.input_schema).unwrap();
    let new_pin = tool.schema_pin().encode().unwrap();
    let next = generate(&kept, [&tool]);
    assert_eq!(next.pins.len(), kept.pins.len() + 1);
    for (encoded, old) in &kept.pins {
        assert_eq!(
            kept.manifest(old),
            next.manifest(&next.pins[encoded]),
            "{encoded}"
        );
    }
    let read = next.manifest(&next.pins[&new_pin]);
    let highest = kept
        .pins
        .values()
        .filter(|pin| pin.tool == "read")
        .map(|pin| pin.template_revision)
        .max()
        .unwrap();
    assert!(read.check_pin(&new_pin).unwrap());
    assert_eq!(read.template_revision, highest);
}
