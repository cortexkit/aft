use std::collections::BTreeMap;

use super::*;
use cortexkit_role_tool_provider::{
    call::{SchemaPin, ToolMajorPin},
    views::ViewChange,
};
use serde::Deserialize;
use serde_json::json;

#[derive(Deserialize)]
struct LegacyFixture {
    tool: Value,
    history: Vec<ViewManifest>,
}

fn legacy_fixture() -> BTreeMap<String, LegacyFixture> {
    serde_json::from_str(include_str!(
        "../../../../aft/tests/fixtures/tool_views/shipped-v1.json"
    ))
    .unwrap()
}

#[test]
fn every_shipped_pin_remains_servable() {
    let baseline = legacy_fixture();
    assert!(!baseline.is_empty());
    let pins: Vec<_> = baseline.keys().collect();
    let reply = answer(json!({"pins":pins})).unwrap();
    for (pin, kept) in baseline {
        let fetched: ViewManifest = serde_json::from_value(reply["views"][&pin].clone())
            .unwrap_or_else(|error| panic!("served pin disappeared: {pin}: {error}"));
        let old =
            serde_json::from_value::<cortexkit_role_tool_provider::views::ViewTool>(kept.tool)
                .unwrap();
        assert_eq!(old.schema_pin().unwrap(), pin);
        for manifest in kept.history {
            assert_eq!(
                fetched.compare_with_kept(&manifest.with_tool(old.clone())),
                ViewChange::NewerTemplate,
                "latest view must still refresh the published template for {pin}"
            );
        }
    }
}

#[test]
fn each_stored_definition_recomputes_its_literal_pin() {
    for pin in tool_view_pins() {
        assert!(view(pin).unwrap().check_pin(pin).unwrap(), "{pin}");
    }
}

#[test]
fn latest_views_use_the_current_catalog_and_preserve_the_record_schema() {
    assert_eq!(
        current::CATALOG_DIGEST,
        occipital_registry::view::tool_catalog_digest()
    );
    for (pin, manifest) in served::VIEWS.legacy.iter().chain(&served::VIEWS.versioned) {
        let mut schema = match manifest.tool.as_ref().unwrap().name.as_str() {
            "bash" => crate::subc::rich_ui::records::bash_schema(),
            _ => crate::subc::rich_ui::records::files_schema(),
        };
        if has_bash_tail(pin) {
            schema.revision = 2;
            schema.completion_fields.insert(
                "tail".into(),
                cortexkit_role_tool_display::FieldKind::TextLines,
            );
        }
        assert_eq!(manifest.record_schema, schema, "{pin}");
        for (slot, profile) in [("row", "tool_row"), ("page", "tool_page")] {
            let template = &manifest.template[slot];
            assert_eq!(template["schema"], "occipital.template/1", "{pin}");
            assert_eq!(template["profile"], profile, "{pin}");
            assert_eq!(
                template["catalog"]["digest"],
                current::CATALOG_DIGEST,
                "{pin}"
            );
        }
    }
}

#[test]
fn pipeline_review_view_lookups_do_not_allocate_after_warmup() {
    let legacy = legacy_pins().next().unwrap();
    let versioned = served::VIEWS.versioned.keys().next().unwrap();
    for pin in [legacy, versioned] {
        assert!(view(pin).is_some());
    }
    let (_, allocations) = aft_base::test_allocations::count(|| {
        for _ in 0..1000 {
            for pin in [legacy, versioned] {
                assert!(std::hint::black_box(view(pin)).is_some());
            }
        }
    });
    assert_eq!(allocations, 0, "warm display lookups rebuilt views");
}

#[test]
fn pipeline_review_bus_snapshots_do_not_allocate_after_warmup() {
    assert!(!bus_snapshot().is_empty());
    let (_, allocations) = aft_base::test_allocations::count(|| {
        for _ in 0..3 {
            assert!(!std::hint::black_box(bus_snapshot()).is_empty());
        }
    });
    assert_eq!(allocations, 0, "warm bus ticks rebuilt view snapshots");
}

#[test]
fn versioned_views_keep_historical_pins_but_refuse_unknown_digests_and_majors() {
    let legacy =
        "tp1:apply_patch:fa62c9797e5d14436714f5630d15815d2adc1185023a3dcba3f3ed20fc9f0548:1";
    let old = SchemaPin::parse(legacy).unwrap();
    let pin = ToolMajorPin::new(&old.tool, &old.schema_digest, 1);
    let pin = pin.encode().unwrap();
    assert_eq!(
        view(&pin).unwrap().tool.as_ref().unwrap().input_schema,
        view(legacy).unwrap().tool.as_ref().unwrap().input_schema,
    );

    let unknown_digest = ToolMajorPin::new(&old.tool, "0".repeat(64), 1)
        .encode()
        .unwrap();
    let unknown_major = ToolMajorPin::new(&old.tool, &old.schema_digest, 99)
        .encode()
        .unwrap();
    let response = answer(json!({"pins":[unknown_digest,unknown_major]})).unwrap();
    assert_eq!(response["views"][&unknown_digest], "unknown");
    assert_eq!(response["views"][&unknown_major], "unknown");
}

#[test]
fn patch_views_use_the_same_current_templates_as_opencode_one() {
    let tool = versions::current_pin_tools()
        .find(|tool| tool.name == "patch")
        .unwrap();
    let new_pin = tool.schema_pin().encode().unwrap();
    let legacy_pin = SchemaPin::new("apply_patch", &tool.schema_digest, tool.semantics)
        .encode()
        .unwrap();
    let current = view(&new_pin).unwrap();
    let legacy = view(&legacy_pin).unwrap();
    assert!(current.check_pin(&new_pin).unwrap());
    assert!(legacy.check_pin(&legacy_pin).unwrap());
    assert_eq!(current.template, legacy.template);
    assert_eq!(current.template_revision, legacy.template_revision);
    assert_eq!(current.record_schema, legacy.record_schema);
    for (slot, source) in [
        ("row", include_str!("patch.row.ui")),
        ("page", include_str!("patch.page.ui")),
    ] {
        assert_eq!(
            current.template[slot]["catalog"]["digest"],
            current::CATALOG_DIGEST
        );
        assert_eq!(
            current.template[slot]["source"],
            json!(source.replace(
                "$FILE_LINKS",
                include_str!("changed-files.links.ui").trim_end()
            ))
        );
    }
    assert!(!current.template.to_string().contains("apply_patch"));
    assert!(bus_snapshot().iter().any(|(pin, _)| pin == &new_pin));
}

#[test]
fn versioned_views_include_the_current_hashline_edit_schema() {
    let hashline = versions::current_pin_tools()
        .find(|tool| tool.name == "edit" && tool.input_schema["properties"].get("patch").is_some())
        .unwrap();
    let pin = hashline.schema_pin().encode().unwrap();
    assert!(served::VIEWS.versioned.contains_key(&pin));
    let view = view(&pin).unwrap();
    assert_eq!(
        view.template["row"]["source"],
        include_str!("hashline-edit.row.ui")
    );
    assert_eq!(
        view.template["page"]["source"],
        include_str!("hashline-edit.page.ui").replace(
            "$FILE_LINKS",
            include_str!("changed-files.links.ui").trim_end()
        )
    );
    assert!(view.check_pin(&pin).unwrap());
    assert_eq!(
        view.tool.as_ref().unwrap().input_schema,
        hashline.input_schema
    );
}

#[test]
fn bash_views_keep_current_and_historical_pins_without_changing_record_schemas() {
    use crate::subc::tool_provider::{tools_for_session, CatalogPreset};

    let base = legacy_fixture();
    let sample: Value = serde_json::from_str(include_str!(
        "../../../../aft/tests/fixtures/tool_views/phone-reader-tool-tail-v3/02-views.json"
    ))
    .unwrap();
    let sample_schema = &sample["result"]["views"]
        .as_object()
        .unwrap()
        .values()
        .next()
        .unwrap()["recordSchema"];
    for (remote, old_digest, major_two_digest) in [
        (
            false,
            "da852fe71bf96fc7597ea7236d99a23f311dbd1d32f6ef026259c7140a70fc0a",
            "c0483a7bcb53cbe7b3779c216e2eb7b238a6d6348254d98b46ac985decccc9b0",
        ),
        (
            true,
            "019128a28f9f2724d2c086f93a1c74222b294ad95fee8b255fa799b257397a4f",
            "b1b9c46c6f578a6ac0c77a012009ac52df08218edf3bb96814a661a08f185629",
        ),
    ] {
        let bash = tools_for_session(CatalogPreset::Head, &[], true, remote, false)
            .into_iter()
            .find(|tool| tool.name == "bash")
            .unwrap();
        assert_eq!(bash.semantics, 3);
        let current = bash.schema_pin().encode().unwrap();
        assert!(current.ends_with(":3"), "{current}");
        let old_major_one = ToolMajorPin::new("bash", old_digest, 1).encode().unwrap();
        let previous_major_one = ToolMajorPin::new("bash", major_two_digest, 1)
            .encode()
            .unwrap();
        // Calls admitted while major 2 was current could leave display records.
        let historical_major_two = ToolMajorPin::new("bash", major_two_digest, 2)
            .encode()
            .unwrap();
        let pin = SchemaPin::new("bash", old_digest, BASH_SEMANTICS)
            .encode()
            .unwrap();
        let old = SchemaPin::new("bash", old_digest, 2).encode().unwrap();
        let reply = answer(json!({"pins":[
            pin,old,current,old_major_one,previous_major_one,historical_major_two
        ]}))
        .unwrap();
        assert_ne!(bash.schema_digest, old_digest);
        for versioned_pin in [
            &current,
            &old_major_one,
            &previous_major_one,
            &historical_major_two,
        ] {
            assert!(
                served::VIEWS.versioned.contains_key(versioned_pin),
                "{versioned_pin}"
            );
            assert_eq!(
                reply["views"][versioned_pin]["record_schema"],
                reply["views"][&pin]["record_schema"],
                "{versioned_pin}"
            );
            assert_eq!(
                reply["views"][versioned_pin]["template"], reply["views"][&pin]["template"],
                "{versioned_pin}"
            );
            assert!(view(versioned_pin)
                .unwrap()
                .check_pin(versioned_pin)
                .unwrap());
        }
        for versioned_pin in [&current, &previous_major_one, &historical_major_two] {
            assert_eq!(
                reply["views"][versioned_pin]["tool"]["input_schema"]["required"],
                json!(["command", "description"]),
                "{versioned_pin}"
            );
        }
        assert_eq!(
            reply["views"][&previous_major_one]["tool"]["input_schema"],
            reply["views"][&historical_major_two]["tool"]["input_schema"],
        );
        assert_eq!(
            reply["views"][&old]["record_schema"],
            serde_json::to_value(&base[&old].history[0].record_schema).unwrap(),
        );
        let schema = &reply["views"][&pin]["record_schema"];
        assert_eq!(
            schema["completion_fields"],
            sample_schema["completion_fields"]
        );
        assert_eq!(
            schema["fields"],
            reply["views"][&old]["record_schema"]["fields"]
        );
    }
}

#[test]
fn published_view_tool_vectors_match_mismatch_and_legacy() {
    let vectors: Value =
        serde_json::from_str(cortexkit_role_tool_provider::vectors::VIEW_TOOLS_JSON).unwrap();
    let cases = vectors["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 3);
    for case in cases {
        let manifest: ViewManifest = serde_json::from_value(case["view"].clone()).unwrap();
        let pin = case["pin"].as_str().unwrap();
        match case["check"].as_str().unwrap() {
            "present" => assert!(manifest.check_pin(pin).unwrap()),
            "mismatch" => assert!(manifest.check_pin(pin).is_err()),
            "absent" => {
                assert!(!manifest.check_pin(pin).unwrap());
                assert_eq!(
                    serde_json::to_string(&manifest).unwrap(),
                    case["encoded"].as_str().unwrap()
                );
            }
            _ => panic!("unexpected shared vector"),
        }
        if let Some(tool) = manifest.tool {
            assert_eq!(
                tool.schema_pin().unwrap(),
                case["computed_pin"].as_str().unwrap()
            );
        }
    }
}

#[test]
fn views_requests_validate_and_return_exactly_distinct_keys() {
    for body in [json!({}), json!({"pins":null}), json!({"pins":"x"})] {
        assert!(answer(body).is_err());
    }
    assert_eq!(
        answer(json!({"pins":[""]})).unwrap_err().detail.unwrap()["field"],
        "pins[0]"
    );
    assert!(answer(json!({"pins":vec!["x";65]})).is_err());
    assert_eq!(answer(json!({"pins":[]})).unwrap(), json!({"views":{}}));
    assert_eq!(
        answer(json!({"pins":["future", "future"]})).unwrap(),
        json!({"views":{"future":"unknown"}})
    );
}
