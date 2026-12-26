//! View templates answered through `tool.views`. Legacy pins keep their exact
//! views; versioned pins resolve to current or shipped tool definitions so
//! transcripts can still draw calls made against an older schema.
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use cortexkit_role_tool_provider::{
    call::{SchemaPin, ToolMajorPin},
    catalog::{CatalogTool, ToolVersion},
    views::{ViewEntry, ViewManifest, ViewTool, ViewsReply, ViewsRequest},
};
use serde::Deserialize;
use serde_json::Value;
use subc_protocol::ErrorBody;

#[cfg(test)]
pub(super) mod checker;
pub(super) mod current;
mod read_side;
#[cfg(test)]
mod revision_tests;
use super::rich_ui::notices;
use super::tool_provider::versions;

pub(crate) const BASH_SEMANTICS: u64 = 3;
const BASH_REMOTE_REQUIRED_DESCRIPTION_PIN: &str =
    "tp1:bash:b1b9c46c6f578a6ac0c77a012009ac52df08218edf3bb96814a661a08f185629:3";
const BASH_LOCAL_REQUIRED_DESCRIPTION_PIN: &str =
    "tp1:bash:c0483a7bcb53cbe7b3779c216e2eb7b238a6d6348254d98b46ac985decccc9b0:3";

#[derive(Clone, Deserialize, serde::Serialize)]
pub(crate) struct Definition {
    pub name: String,
    pub input_schema: Value,
    pub semantics: u64,
}
#[derive(Deserialize)]
pub(crate) struct Shipped {
    pub tool: Definition,
    pub history: Vec<ViewManifest>,
}

pub(crate) static SHIPPED: LazyLock<BTreeMap<String, Shipped>> = LazyLock::new(|| {
    let mut shipped: BTreeMap<String, Shipped> =
        serde_json::from_str(include_str!("tool_views/shipped.json"))
            .expect("committed view table");
    for (pin, entry) in &mut shipped {
        let digest = cortexkit_role_tool_provider::catalog::schema_digest(&entry.tool.input_schema)
            .expect("shipped schema");
        assert_eq!(
            SchemaPin::new(&entry.tool.name, &digest, entry.tool.semantics)
                .encode()
                .expect("shipped pin"),
            *pin
        );
        current::append(entry);
        if entry.tool.name == "bash" {
            current::append_bash_row(entry);
        }
        current::append_file_page(entry);
    }
    let bash_tail = shipped
        .values()
        .find(|entry| entry.tool.name == "bash" && entry.tool.semantics == BASH_SEMANTICS)
        .expect("shipped bash tail view");
    let manifest = bash_tail.history.last().unwrap().clone();
    // Keep display views for records written before the escape schema and
    // before the removal of the old host option.
    let previous = [
        include_str!("tool_views/bash-before-escape-schemas.json"),
        include_str!("tool_views/bash-before-host-removal-schemas.json"),
    ];
    for (digest, schema) in previous.into_iter().flat_map(|source| {
        serde_json::from_str::<BTreeMap<String, Value>>(source).expect("previous bash view schemas")
    }) {
        assert_eq!(
            cortexkit_role_tool_provider::catalog::schema_digest(&schema).unwrap(),
            digest
        );
        let pin = SchemaPin::new("bash", digest, BASH_SEMANTICS);
        assert!(versions::shipped_major(&pin.encode().unwrap()).is_some());
        shipped.insert(
            pin.encode().expect("previous bash schema pin"),
            Shipped {
                tool: Definition {
                    name: "bash".to_owned(),
                    semantics: BASH_SEMANTICS,
                    input_schema: schema,
                },
                history: vec![manifest.clone()],
            },
        );
    }
    let current_bash_pins = current_bash_view_pins();
    for (pin, tool) in &current_bash_pins {
        shipped.entry(pin.clone()).or_insert_with(|| Shipped {
            tool: Definition {
                name: tool.name.clone(),
                semantics: tool.semantics,
                input_schema: tool.input_schema.clone(),
            },
            history: vec![manifest.clone()],
        });
    }
    for (pin, entry) in shipped
        .iter_mut()
        .filter(|(_, entry)| entry.tool.name == "bash")
    {
        current::append_bash_neutral_stop(entry);
        let revision = match pin.as_str() {
            BASH_REMOTE_REQUIRED_DESCRIPTION_PIN => 7,
            BASH_LOCAL_REQUIRED_DESCRIPTION_PIN => 6,
            _ if entry.tool.input_schema["properties"]
                .get("escape_sandbox")
                .is_some() =>
            {
                // Current Bash schemas carry the updated argument descriptions.
                // Older pins keep their original descriptions and revisions.
                if entry.tool.input_schema["properties"].get("runon").is_some() {
                    8
                } else {
                    7
                }
            }
            _ => continue,
        };
        // Keep the published revisions for the prior Bash pins as well as
        // the local and remote revisions for the new escape schema.
        let manifest = entry.history.last_mut().unwrap();
        manifest.template_revision = manifest.template_revision.max(revision);
    }
    for entry in shipped.values_mut() {
        current::append_file_content_catalog(entry);
    }
    // The new name uses the same file records and templates. Keep the old
    // view entry for OpenCode 1 and transcripts pinned before the rename.
    let patch_view = shipped
        .values()
        .find(|entry| entry.tool.name == "apply_patch")
        .and_then(|entry| entry.history.last())
        .expect("shipped patch view")
        .clone();
    for tool in versions::current_pin_tools().filter(|tool| tool.name == "patch") {
        let pin = SchemaPin::new(&tool.name, &tool.schema_digest, tool.semantics)
            .encode()
            .expect("current patch schema pin");
        shipped.entry(pin).or_insert_with(|| Shipped {
            tool: Definition {
                name: tool.name.clone(),
                semantics: tool.semantics,
                input_schema: tool.input_schema.clone(),
            },
            history: vec![patch_view.clone()],
        });
    }
    for (pin, entry) in &mut shipped {
        current::append_current_file_page(entry);
        current::append_shell_output_catalog(entry);
        current::move_to_current_catalog(entry);
        current::append_declaration_spacing(entry);
        current::append_bash_detail_output(entry);
        if current_bash_pins.contains_key(pin) {
            // The new argument help changes the manifest bytes, but not the pin or template.
            let mut manifest = entry.history.last().unwrap().clone();
            manifest.template_revision += 1;
            entry.history.push(manifest);
        }
        // Clients may have cached the argument-help revision without the warning.
        current::append_bash_shortened_notice(entry);
        current::append_edit_unavailable_diff(entry);
        if current_bash_pins.contains_key(pin) && offers_runon(&entry.tool.input_schema) {
            // The help of `runon` changed again, but not the pin or template.
            let mut manifest = entry.history.last().unwrap().clone();
            manifest.template_revision += 1;
            entry.history.push(manifest);
        }
    }
    shipped
});

fn offers_runon(schema: &Value) -> bool {
    schema["properties"].get("runon").is_some()
}

fn current_bash_view_pins() -> BTreeMap<String, &'static CatalogTool> {
    let mut pins = BTreeMap::new();
    for tool in versions::current_pin_tools().filter(|tool| tool.name == "bash") {
        let pin = SchemaPin::new(&tool.name, &tool.schema_digest, tool.semantics)
            .encode()
            .expect("current bash schema pin");
        pins.entry(pin).or_insert(tool);
    }
    pins
}

pub(crate) fn has_bash_tail(pin: &str) -> bool {
    SHIPPED
        .get(pin)
        .or_else(|| versioned_source(pin).map(|(entry, ..)| entry))
        .is_some_and(|entry| entry.tool.name == "bash" && entry.tool.semantics == BASH_SEMANTICS)
}

pub(crate) fn view(pin: &str) -> Option<Cow<'static, ViewManifest>> {
    if let Some(view) = read_side::view(pin) {
        return Some(Cow::Borrowed(view));
    }
    static VIEWS: LazyLock<BTreeMap<String, ViewManifest>> = LazyLock::new(|| {
        SHIPPED
            .keys()
            .chain(VERSIONED_VIEW_PINS.iter())
            .filter_map(|pin| build_view(pin).map(|view| (pin.clone(), view)))
            .collect()
    });
    VIEWS
        .get(pin)
        .map(Cow::Borrowed)
        .or_else(|| build_view(pin).map(Cow::Owned))
}

fn build_view(pin: &str) -> Option<ViewManifest> {
    if let Some(shipped) = SHIPPED.get(pin) {
        return Some(shipped.history.last()?.clone().with_tool(ViewTool::new(
            &shipped.tool.name,
            shipped.tool.input_schema.clone(),
            shipped.tool.semantics,
        )));
    }
    let (shipped, schema, major) = versioned_source(pin)?;
    // Minor and patch are catalog metadata, not part of a view's identity.
    let tool = ViewTool::new_versioned(
        &shipped.tool.name,
        schema.clone(),
        ToolVersion::new(major, 0, 0),
    );
    let mut manifest = shipped.history.last()?.clone().with_tool(tool);
    if shipped.tool.name == "edit" && schema["properties"].get("patch").is_some() {
        current::use_hashline_edit_templates(&mut manifest);
    }
    Some(manifest)
}

fn versioned_source(encoded: &str) -> Option<(&'static Shipped, &'static Value, u64)> {
    let pin = ToolMajorPin::parse(encoded).ok()?;
    let (entry, schema) = versioned_source_for(&pin, versions::current_pin_tools())?;
    Some((entry, schema, pin.major))
}

fn versioned_source_for<'a>(
    pin: &ToolMajorPin,
    current: impl Iterator<Item = &'a CatalogTool>,
) -> Option<(&'static Shipped, &'a Value)> {
    if let Some(tool) = current.into_iter().find(|tool| {
        tool.name == pin.tool
            && tool.schema_digest == pin.schema_digest
            && tool
                .version
                .is_some_and(|version| version.major == pin.major)
    }) {
        let legacy = SchemaPin::new(&tool.name, &tool.schema_digest, tool.semantics)
            .encode()
            .ok()?;
        let entry = SHIPPED.get(&legacy).or_else(|| {
            // A current schema variant (such as hashline edit) can use the
            // same record template without having had its own legacy view.
            SHIPPED
                .values()
                .filter(|entry| entry.tool.name == tool.name)
                .max_by_key(|entry| entry.tool.semantics)
        })?;
        return Some((entry, &tool.input_schema));
    }

    let entry = SHIPPED
        .iter()
        .filter(|(encoded, entry)| {
            entry.tool.name == pin.tool
                && SchemaPin::parse(encoded).is_ok_and(|legacy| {
                    legacy.schema_digest == pin.schema_digest
                        && (versions::shipped_major(encoded) == Some(pin.major)
                            || (pin.major == 1 && versions::was_bash_1_1_legacy_pin(&legacy)))
                })
        })
        .map(|(_, entry)| entry)
        .max_by_key(|entry| entry.tool.semantics)?;
    Some((entry, &entry.tool.input_schema))
}

static VERSIONED_VIEW_PINS: LazyLock<BTreeSet<String>> = LazyLock::new(|| {
    let current = versions::current_pin_tools().filter_map(|tool| {
        SHIPPED
            .values()
            .any(|entry| entry.tool.name == tool.name)
            .then(|| tool.schema_pin().encode().expect("current view pin"))
    });
    let historical = SHIPPED.keys().filter_map(|encoded| {
        let major = versions::shipped_major(encoded)?;
        let legacy = SchemaPin::parse(encoded).expect("shipped view pin");
        let pin = ToolMajorPin::new(legacy.tool, legacy.schema_digest, major)
            .encode()
            .expect("versioned view pin");
        versioned_source(&pin)?;
        Some(pin)
    });
    let before_escape = SHIPPED.keys().filter_map(|encoded| {
        let legacy = SchemaPin::parse(encoded).expect("shipped view pin");
        versions::was_bash_1_1_legacy_pin(&legacy).then(|| {
            ToolMajorPin::new(legacy.tool, legacy.schema_digest, 1)
                .encode()
                .expect("previous bash view pin")
        })
    });
    current.chain(historical).chain(before_escape).collect()
});

pub(crate) fn answer(body: Value) -> Result<Value, ErrorBody> {
    let request: ViewsRequest = serde_json::from_value(body).map_err(|_| {
        cortexkit_role_tool_provider::errors::invalid_request("pins", "expected pins array")
    })?;
    request.validate()?;
    let views = request
        .pins
        .iter()
        .map(|pin| {
            (
                pin.clone(),
                view(pin)
                    .map(|view| ViewEntry::Manifest(view.into_owned()))
                    .or_else(|| notices::view(pin).map(ViewEntry::Notice))
                    .unwrap_or(ViewEntry::Unknown),
            )
        })
        .collect();
    let reply = ViewsReply::new(views);
    reply.validate_for(&request)?;
    Ok(serde_json::to_value(reply).expect("view response"))
}

/// The management route serializes this same answer value without an envelope.
/// Definitions are immutable for a process; a catalog revision ships on restart.
pub(crate) fn bus_snapshot() -> &'static [(String, Vec<u8>)] {
    static SNAPSHOT: LazyLock<Vec<(String, Vec<u8>)>> = LazyLock::new(|| {
        SHIPPED
            .keys()
            .chain(notice_view_pins())
            .chain(VERSIONED_VIEW_PINS.iter())
            .chain(read_side::pins())
            .map(|pin| {
                let reply = answer(serde_json::json!({"pins":[pin]})).expect("shipped pin request");
                (
                    pin.clone(),
                    serde_json::to_vec(&reply).expect("view response"),
                )
            })
            .collect()
    });
    &SNAPSHOT
}

pub(crate) fn notice_view_pins() -> impl Iterator<Item = &'static String> {
    notices::view_pins()
}

/// Every pin with a tool view: the published history, the current catalog's
/// versioned pins, and the read-side views.
#[cfg(test)]
pub(super) fn tool_view_pins() -> impl Iterator<Item = &'static String> {
    SHIPPED
        .keys()
        .chain(VERSIONED_VIEW_PINS.iter())
        .chain(read_side::pins())
}

/// A read-side view pin the current catalog serves for `tool`.
#[cfg(test)]
pub(super) fn read_side_pin(tool: &str) -> Option<&'static String> {
    read_side::pin_for(tool)
}

// Only the read-side sample recorder calls this, and it runs on Unix only.
#[cfg(all(test, unix))]
pub(super) fn is_read_side_pin(pin: &str) -> bool {
    read_side::view(pin).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortexkit_role_tool_provider::{catalog::schema_digest, views::ViewChange};
    use serde_json::json;
    use sha2::{Digest, Sha256};

    #[test]
    fn pipeline_review_view_lookups_do_not_allocate_after_warmup() {
        let legacy = SHIPPED.keys().next().unwrap();
        let versioned = VERSIONED_VIEW_PINS.iter().next().unwrap();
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

    fn assert_template_digests(template: &Value, expected: [&str; 2]) {
        for (slot, digest) in ["row", "page"].into_iter().zip(expected) {
            let canonical =
                cortexkit_role_tool_display::canonical_body(template[slot].as_object().unwrap())
                    .unwrap();
            assert_eq!(format!("{:x}", Sha256::digest(canonical)), digest, "{slot}");
        }
    }

    #[test]
    fn versioned_views_select_shipped_history_but_refuse_unknown_digests_and_majors() {
        let legacy =
            "tp1:apply_patch:fa62c9797e5d14436714f5630d15815d2adc1185023a3dcba3f3ed20fc9f0548:1";
        let old = SchemaPin::parse(legacy).unwrap();
        let pin = ToolMajorPin::new(&old.tool, &old.schema_digest, 1);
        let schema = json!({"type":"object", "properties":{"different": {"type":"string"}}});
        let newer = CatalogTool::new(&old.tool, schema_digest(&schema).unwrap(), 1, schema)
            .with_version(ToolVersion::new(1, 1, 0));
        assert_ne!(newer.schema_digest, pin.schema_digest);
        let (entry, schema) = versioned_source_for(&pin, std::iter::once(&newer)).unwrap();
        assert!(std::ptr::eq(entry, &SHIPPED[legacy]));
        assert_eq!(*schema, SHIPPED[legacy].tool.input_schema);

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
            ("row", include_str!("tool_views/patch.row.ui")),
            ("page", include_str!("tool_views/patch.page.ui")),
        ] {
            assert_eq!(
                current.template[slot]["catalog"]["digest"],
                current::CATALOG_DIGEST
            );
            assert_eq!(
                current.template[slot]["source"],
                json!(current::separate_declarations(source))
            );
        }
        assert!(!current.template.to_string().contains("apply_patch"));
        assert!(bus_snapshot().iter().any(|(pin, _)| pin == &new_pin));
    }

    #[test]
    fn versioned_views_include_the_current_hashline_edit_schema() {
        let hashline = versions::current_pin_tools()
            .find(|tool| {
                tool.name == "edit" && tool.input_schema["properties"].get("patch").is_some()
            })
            .unwrap();
        let pin = hashline.schema_pin().encode().unwrap();
        assert!(VERSIONED_VIEW_PINS.contains(&pin));
        let view = view(&pin).unwrap();
        assert_eq!(view.template_revision, 13);
        assert!(view.check_pin(&pin).unwrap());
        assert_eq!(
            view.tool.as_ref().unwrap().input_schema,
            hashline.input_schema
        );
    }

    #[test]
    fn every_shipped_pin_remains_servable() {
        let baseline: BTreeMap<String, Shipped> = serde_json::from_str(include_str!(
            "../../../aft/tests/fixtures/tool_views/shipped-v1.json"
        ))
        .unwrap();
        assert!(!baseline.is_empty());
        let pins: Vec<_> = baseline.keys().collect();
        let answer = answer(json!({"pins":pins})).unwrap();
        for (pin, kept) in baseline {
            assert_ne!(
                answer["views"][&pin], "unknown",
                "served pin disappeared: {pin}"
            );
            let fetched: ViewManifest =
                serde_json::from_value(answer["views"][&pin].clone()).unwrap();
            assert_eq!(
                answer["views"][&pin]["tool"],
                serde_json::to_value(&kept.tool).unwrap(),
                "first served definition changed for {pin}"
            );
            for old in kept.history {
                let catalog_refresh = &SHIPPED[&pin].history[0];
                assert_ne!(
                    catalog_refresh.template, old.template,
                    "catalog refresh must change the published template bytes for {pin}"
                );
                assert_eq!(catalog_refresh.template_revision, old.template_revision + 1);
                assert_eq!(
                    fetched.compare_with_kept(&old),
                    ViewChange::NewerTemplate,
                    "changed template must be accepted as a newer revision for {pin}"
                );
                let mut expected_template = old.template;
                for slot in ["row", "page"] {
                    expected_template[slot]["catalog"]["digest"] =
                        catalog_refresh.template[slot]["catalog"]["digest"].clone();
                }
                assert_eq!(
                    catalog_refresh.template, expected_template,
                    "template changed: {pin}"
                );
            }
        }
    }

    #[test]
    fn each_stored_definition_recomputes_its_literal_pin() {
        for (pin, entry) in SHIPPED.iter() {
            let digest = schema_digest(&entry.tool.input_schema).unwrap();
            assert_eq!(
                SchemaPin::new(&entry.tool.name, digest, entry.tool.semantics)
                    .encode()
                    .unwrap(),
                *pin
            );
            for pair in entry.history.windows(2) {
                assert_eq!(
                    pair[1].compare_with_kept(&pair[0]),
                    ViewChange::NewerTemplate
                );
            }
        }
    }

    fn assert_page_revision(new: &ViewManifest, old: &ViewManifest) {
        assert_eq!(new.template_revision, old.template_revision + 1);
        assert_eq!(new.record_schema, old.record_schema);
        let mut expected = old.template.clone();
        assert_ne!(new.template["page"]["source"], expected["page"]["source"]);
        expected["page"]["source"] = new.template["page"]["source"].clone();
        assert_eq!(new.template, expected);
    }

    #[test]
    fn latest_views_use_the_current_catalog_and_preserve_the_record_schema() {
        assert_eq!(
            current::CATALOG_DIGEST,
            occipital_registry::view::tool_catalog_digest()
        );
        let current_bash_pins = current_bash_view_pins();
        for (pin, entry) in SHIPPED.iter() {
            let mut history = entry.history.as_slice();
            if current_bash_pins.contains_key(pin) && offers_runon(&entry.tool.input_schema) {
                let (help, previous) = history.split_last().unwrap();
                let shortened = previous.last().unwrap();
                assert_eq!(help.template_revision, shortened.template_revision + 1);
                assert_eq!(help.record_schema, shortened.record_schema);
                assert_eq!(help.template, shortened.template);
                history = previous;
            }
            if entry.tool.name == "bash" {
                let (shortened, previous) = history.split_last().unwrap();
                assert_page_revision(shortened, previous.last().unwrap());
                history = previous;
            }
            if entry.tool.name == "edit" {
                let (unavailable, previous) = history.split_last().unwrap();
                let kept = previous.last().unwrap();
                assert_page_revision(unavailable, kept);
                assert_eq!(kept.template_revision, 11);
                // The line about the missing diff is the only change.
                assert_eq!(
                    unavailable.template["page"]["source"],
                    kept.template["page"]["source"].as_str().unwrap().replace(
                        "The full diff is no longer kept. This shows the changes the agent asked for.",
                        "The full diff isn’t available. This shows the changes the Fonso asked for.",
                    )
                );
                history = previous;
            }
            if current_bash_pins.contains_key(pin) {
                let (help, previous) = history.split_last().unwrap();
                let retained = previous.last().unwrap();
                assert_eq!(help.template_revision, retained.template_revision + 1);
                assert_eq!(help.record_schema, retained.record_schema);
                assert_eq!(help.template, retained.template);
                history = previous;
            }
            if entry.tool.name == "bash" {
                let (retained, previous) = history.split_last().unwrap();
                assert_page_revision(retained, previous.last().unwrap());
                history = previous;
            }
            let (spaced, history) = history.split_last().unwrap();
            let (latest, history) = history.split_last().unwrap();
            assert_eq!(spaced.template_revision, latest.template_revision + 1);
            assert_eq!(spaced.record_schema, latest.record_schema);
            let mut expected = latest.template.clone();
            for slot in ["row", "page"] {
                expected[slot]["source"] = json!(current::separate_declarations(
                    latest.template[slot]["source"].as_str().unwrap()
                ));
            }
            assert_eq!(spaced.template, expected, "{pin}");
            let (previous, mut history) = history.split_last().unwrap();
            assert_eq!(latest.template_revision, previous.template_revision + 1);
            assert_eq!(latest.record_schema, previous.record_schema);
            let mut expected = previous.template.clone();
            for slot in ["row", "page"] {
                assert_eq!(
                    expected[slot]["catalog"]["digest"],
                    current::SHELL_OUTPUT_CATALOG_DIGEST
                );
                current::redeclare(&mut expected[slot], current::CATALOG_DIGEST);
                expected[slot]["source"] = latest.template[slot]["source"].clone();
            }
            assert_eq!(latest.template, expected, "{pin}");
            let before_shell_output = history.last().unwrap();
            assert_eq!(
                previous.template_revision,
                before_shell_output.template_revision + 1
            );
            assert_eq!(previous.record_schema, before_shell_output.record_schema);
            let mut expected = before_shell_output.template.clone();
            for slot in ["row", "page"] {
                assert_eq!(
                    expected[slot]["catalog"]["digest"],
                    current::FILE_CONTENT_CATALOG_DIGEST
                );
                current::redeclare(&mut expected[slot], current::SHELL_OUTPUT_CATALOG_DIGEST);
            }
            if entry.tool.name == "bash" {
                let source = &previous.template["page"]["source"];
                assert!(source.as_str().unwrap().contains("<ShellOutput task="));
                expected["page"]["source"] = source.clone();
            }
            assert_eq!(previous.template, expected, "{pin}");
            if entry.tool.name == "patch" {
                // The patch alias first shipped with the be97546e catalog, at revision 8.
                let [catalog, previous] = history else {
                    panic!("expected revisions 8 and 9 for {pin}");
                };
                assert_eq!(catalog.template_revision, 8);
                assert_eq!(previous.template_revision, 9);
                continue;
            }
            let previous = before_shell_output;
            let view = view(pin).unwrap();
            let mut schema = if entry.tool.name == "bash" {
                crate::subc::rich_ui::records::bash_schema()
            } else {
                crate::subc::rich_ui::records::files_schema()
            };
            let properties = &entry.tool.input_schema["properties"];
            let revision_step = match (
                properties.get("escape_sandbox").is_some(),
                properties.get("runon").is_some(),
            ) {
                (true, true) => 4,
                (true, false) => 3,
                (false, _) if pin == BASH_REMOTE_REQUIRED_DESCRIPTION_PIN => 3,
                (false, _) if pin == BASH_LOCAL_REQUIRED_DESCRIPTION_PIN => 2,
                _ => 1,
            };
            if has_bash_tail(pin) {
                assert_eq!(previous.template_revision, 5 + revision_step);
                schema.revision = 2;
                schema.completion_fields.insert(
                    "tail".into(),
                    cortexkit_role_tool_display::FieldKind::TextLines,
                );
            } else if matches!(entry.tool.name.as_str(), "write" | "apply_patch") {
                assert_eq!(previous.template_revision, 9);
            } else if entry.tool.name == "edit" {
                assert_eq!(previous.template_revision, 8);
            } else if entry.tool.name == "bash" {
                assert_eq!(previous.template_revision, 7);
            } else {
                assert_eq!(previous.template_revision, 6);
            }
            assert_eq!(view.record_schema, schema);
            assert!(view.check_pin(pin).unwrap());
            assert_eq!(
                serde_json::to_value(view.tool.as_ref().unwrap()).unwrap(),
                json!({"name":entry.tool.name,"input_schema":entry.tool.input_schema,"semantics":entry.tool.semantics})
            );
            let revised_page = match entry.tool.name.as_str() {
                "write" => Some(include_str!("tool_views/write-rev8.page.ui")),
                "apply_patch" => Some(include_str!("tool_views/patch-rev8.page.ui")),
                _ => None,
            };
            if let Some(old_page) = revised_page {
                history = &history[..history.len() - 1];
                let catalog = history.last().unwrap();
                assert_eq!(catalog.template_revision + 1, previous.template_revision);
                assert_eq!(catalog.record_schema, previous.record_schema);
                assert_eq!(catalog.template["page"]["source"], old_page);
                let mut expected = catalog.template.clone();
                assert_ne!(
                    expected["page"]["source"],
                    previous.template["page"]["source"]
                );
                expected["page"]["source"] = previous.template["page"]["source"].clone();
                assert_eq!(previous.template, expected);
            }
            // Moving onto the file content catalog changed only the digest on
            // each template, plus the page sources for write and patch.
            let [.., published, catalog] = history else {
                panic!("expected a catalog revision for {pin}");
            };
            assert_eq!(published.template_revision + 1, catalog.template_revision);
            assert_eq!(published.record_schema, catalog.record_schema);
            for (slot, profile) in [("row", "tool_row"), ("page", "tool_page")] {
                let template = &catalog.template[slot];
                let mut prior = published.template[slot].clone();
                assert_eq!(prior["catalog"]["digest"], current::PREVIOUS_CATALOG_DIGEST);
                prior["catalog"]["digest"] = json!(current::FILE_CONTENT_CATALOG_DIGEST);
                if slot == "page" && matches!(entry.tool.name.as_str(), "write" | "apply_patch") {
                    assert_ne!(prior["source"], template["source"]);
                    prior["source"] = template["source"].clone();
                }
                assert_eq!(*template, prior);
                assert_eq!(template["schema"], "occipital.template/1");
                assert_eq!(template["profile"], profile);
                assert_eq!(
                    template["catalog"],
                    json!({
                        "version": "1.1",
                        "digest": current::FILE_CONTENT_CATALOG_DIGEST
                    })
                );
                assert_eq!(template["reads"], json!([]));
                assert!(
                    cortexkit_role_tool_display::canonical_body(template.as_object().unwrap())
                        .unwrap()
                        .len()
                        <= 131_072
                );
            }
            let page = view.template["page"]["source"].as_str().unwrap();
            assert!(page.contains(match entry.tool.name.as_str() {
                "edit" => "view.detail.hunks",
                "write" => "<FileContent path={input.path} text={view.detail.savedText} />",
                "apply_patch" => "view.detail.files",
                _ => "view.output ??",
            }));
            let (revision4_row, revision5_row, old_page, revision6_digests) =
                match entry.tool.name.as_str() {
                    "apply_patch" => (
                        "3ec957da89287b0d7abaef752ddd79a862bb83c74f0fc0b7eb11af193e73193d",
                        "5cdbbdd92a8368d6bc9780a9b7095bb92e67c621c005f20db689032f8b8748de",
                        "58f52d34e95b95f474281175d3790627a4f9263e87a078b8b1fefef80116688b",
                        [
                            "3935e630ec4560c99011e92c0dc671884d135745d1e48caa6e6dfa412f29e117",
                            "80bee778aa09fe4f46265ac524b58faccc5d6a984e69d02bed9800c638d3fd3c",
                        ],
                    ),
                    "edit" => (
                        "0fea838e52c7f79185fa7892f1605fd6be7b2c4e97ec93e9c0543ef95807f531",
                        "7c5c2d1cbaacfafc3f7c9730fd25e3ef72a733780a0be53c78bec817c3faa72f",
                        "3a457fd30d60ca7acc5bab258da9786bc309a44190d5454795f2b80a870332d7",
                        [
                            "a9915208a13dfc3f3179d032dda81166cab3a671b6aa3334ac76cd1a1c691dea",
                            "10470cbaa31b4649c264a0eacd88ee129913adbc9e676a2c1103d099becc1cf8",
                        ],
                    ),
                    "write" => (
                        "0fea838e52c7f79185fa7892f1605fd6be7b2c4e97ec93e9c0543ef95807f531",
                        "7c5c2d1cbaacfafc3f7c9730fd25e3ef72a733780a0be53c78bec817c3faa72f",
                        "3422ad764d8aea87c95e6f6b38e21bf10096d27ef72bedb07a9f4276b8fa23fd",
                        [
                            "a9915208a13dfc3f3179d032dda81166cab3a671b6aa3334ac76cd1a1c691dea",
                            "d2c7c781c2532a56b26b0ad329b45b5f3da85b635c1414b161b44a36dc0b8532",
                        ],
                    ),
                    "bash" => continue, // Covered by the tail-pin compatibility test.
                    name => panic!("missing template digests for {name}"),
                };
            let [.., revision4, revision5, revision6, revision7, _] = history else {
                panic!("expected revisions 4 through 8 for {pin}");
            };
            assert_eq!(revision4.template_revision, 4);
            assert_eq!(revision5.template_revision, 5);
            assert_eq!(revision6.template_revision, 6);
            assert_template_digests(&revision4.template, [revision4_row, old_page]);
            assert_template_digests(&revision5.template, [revision5_row, old_page]);
            assert_template_digests(&revision6.template, revision6_digests);
            // Revision 7 keeps the page it had on the previous catalog.
            assert_eq!(revision7.template_revision, 7);
            assert_eq!(
                revision7.template["page"]["catalog"]["digest"],
                current::PREVIOUS_CATALOG_DIGEST
            );
            assert_eq!(
                revision7.template["page"]["source"],
                match entry.tool.name.as_str() {
                    "edit" => include_str!("tool_views/edit-clipped.page.ui"),
                    "write" => include_str!("tool_views/write-rev7.page.ui"),
                    _ => include_str!("tool_views/patch-rev7.page.ui"),
                }
            );
        }
    }

    #[test]
    fn bash_views_keep_current_and_historical_pins_without_changing_record_schemas() {
        use crate::subc::tool_provider::{tools_for_session, CatalogPreset};

        // The canonical template hashes include the declared catalog digest.
        let legacy_template_digests = [
            "291990ef28f5790ab9d2d21fea9a0d5c620f6bebb9c66a3cda9a92d11cf3b924",
            "e8d1495e42c90404af114aaa5e369d1e57e24571174798dd974589c3a07e173a",
        ];
        let tail_template_digests = [
            "291990ef28f5790ab9d2d21fea9a0d5c620f6bebb9c66a3cda9a92d11cf3b924",
            "448495cc4f693bb622f407532eabddae4fdfc55a249de00eec08ab13eef2a658",
        ];
        let current_row = "1a2a68046bc6c164df66ec44b26680b7f250904b46bedf6df78f775491b359c5";

        let base: BTreeMap<String, Shipped> = serde_json::from_str(include_str!(
            "../../../aft/tests/fixtures/tool_views/shipped-v1.json"
        ))
        .unwrap();
        let sample: Value = serde_json::from_str(include_str!(
            "../../../aft/tests/fixtures/tool_views/phone-reader-tool-tail-v3/02-views.json"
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
                    VERSIONED_VIEW_PINS.contains(versioned_pin),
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
            assert_template_digests(&SHIPPED[&old].history[1].template, legacy_template_digests);
            assert_template_digests(&SHIPPED[&pin].history[0].template, tail_template_digests);
            assert_template_digests(
                &SHIPPED[&old].history[2].template,
                [
                    current_row,
                    "fa4592e03878999977e09fc5a181b4d2b2317a3443b7e592d1b86c5b04eb7324",
                ],
            );
            assert_template_digests(
                &SHIPPED[&pin].history[1].template,
                [
                    current_row,
                    "a697eb2d225a8c13069b63ed0b599ae7bc5fad276e5f585ecc8d8ab56d2f298a",
                ],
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
}

#[cfg(test)]
#[path = "tool_views_bus_tests.rs"]
mod bus_tests;
