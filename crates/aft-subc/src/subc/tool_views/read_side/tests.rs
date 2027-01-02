use std::collections::BTreeMap;

use super::super::{
    checker::{evaluate, read_side::assert_picture_page},
    read_side_pin as pin_for, served, versions, view, ViewManifest,
};
use super::*;
use cortexkit_role_tool_provider::{call::SchemaPin, views::ViewChange};
use occipital_lang::chat;
use occipital_lang::Profile;
use serde_json::Value;

const BASH_STATUS_V1_PIN: &str =
    "tp2:bash_status:d6a69ca626fb7e4e733a2e253e23deec542462ec598c417265f2846303c16f1c:1";

#[test]
fn read_side_views_cover_every_current_pin_but_no_tp1_pin() {
    let mut names = std::collections::BTreeSet::new();
    for tool in versions::current_pin_tools() {
        if family(&tool.name).is_none() {
            continue;
        }
        names.insert(tool.name.clone());
        let pin = tool.schema_pin().encode().unwrap();
        let view = view(&pin).unwrap_or_else(|| panic!("missing read-side view {pin}"));
        assert!(view.check_pin(&pin).unwrap(), "{pin}");
        let expected_revision = match tool.name.as_str() {
            "read" => 3,
            "outline" | "zoom" | "bash_kill" => 2,
            _ => 1,
        };
        assert!(view.template_revision >= expected_revision, "{pin}");
        assert_eq!(view.record_schema, registry::schema(&tool.name).unwrap());
        view.summary
            .as_ref()
            .unwrap()
            .validate_for(&view.record_schema)
            .unwrap_or_else(|error| panic!("{pin}: {error:?}"));
        // The pin form calls made before these views shipped keep the plain view.
        let legacy = SchemaPin::new(&tool.name, &tool.schema_digest, tool.semantics)
            .encode()
            .unwrap();
        assert!(super::super::view(&legacy).is_none(), "{legacy}");
    }
    assert_eq!(names.len(), FAMILIES.len(), "{names:?}");
    // The names heads used before the 18 Dec tool window have no view.
    for old in ["aft_search", "aft_outline", "aft_zoom"] {
        assert!(served::VIEWS
            .read_side
            .values()
            .all(|view| view.tool.as_ref().unwrap().name != old));
    }
}

#[test]
fn bash_status_minor_bump_keeps_the_old_row_view_and_publishes_the_new_pin() {
    let current = pin_for("bash_status").unwrap();
    assert_ne!(current, BASH_STATUS_V1_PIN);
    let reply = super::super::answer(json!({"pins":[current, BASH_STATUS_V1_PIN]})).unwrap();
    let previous = &reply["views"][BASH_STATUS_V1_PIN];
    let mut next = reply["views"][current].clone();
    let next_properties = next["tool"]["input_schema"]["properties"]
        .as_object_mut()
        .unwrap();
    assert_eq!(
        next_properties.remove("extend_timeout").unwrap()["type"],
        "integer"
    );
    assert_eq!(
        next_properties["outputMode"]["description"],
        "For a PTY task: `screen` (the default), `raw` or `both`. For any other running command, `raw` without offsets shows the latest 8 KiB of its output, with credentials masked."
    );
    next_properties.get_mut("outputMode").unwrap()["description"] =
        previous["tool"]["input_schema"]["properties"]["outputMode"]["description"].clone();
    assert!(
        next["template_revision"].as_u64().unwrap()
            > previous["template_revision"].as_u64().unwrap()
    );
    next["template_revision"] = previous["template_revision"].clone();
    assert_eq!(*previous, next);
}

#[test]
fn read_side_templates_use_only_listed_words() {
    for view in served::VIEWS.read_side.values() {
        for slot in ["row", "page"] {
            let source = view.template[slot]["source"].as_str().unwrap();
            assert!(
                !source.contains("$W{")
                    && !source.contains("$ICON")
                    && !source.contains("$SUBTITLE"),
                "{source}"
            );
        }
    }
    let summary = |tool: &str| serde_json::to_value(summary(tool)).unwrap();
    assert_eq!(
        summary("read")[3],
        json!({"when":{"field":"readKind","is":["text","document","picture","binary"]},
            "verb":"Read","now":"Reading","one":"file","many":"files","same":"path",
            "kind":"read","what":{"field":"path","form":"file_name"}})
    );
    assert_eq!(
        summary("grep"),
        json!([{"verb":"Searched","now":"Searching","kind":"read",
            "what":{"field":"pattern","form":"text"}}])
    );
    assert_eq!(
        summary("bash_status"),
        json!([{"verb":"Checked on","now":"Checking on","one":"command","many":"commands",
            "same":"taskId","kind":"housekeeping","what":{"field":"description","form":"text"}}])
    );
    assert_eq!(summary("bash_watch")[0]["verb"], "Waited for");
    assert_eq!(summary("bash_kill")[0]["now"], "Stopping");
    assert_eq!(summary("bash_kill")[1]["now"], "Stopping");
}

#[test]
fn read_side_picture_pages_keep_the_previous_view_and_only_replace_the_reply_for_pictures() {
    const OUTPUT: &str = "Read image attachment (image/png, 4×3, 107 bytes).";
    const IDS: [&str; 2] = [
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
    ];
    let record = fixture("read-picture", "001-record.json");
    let media = json!([
        {"id": IDS[0], "mime": "image/png", "bytes": 107, "width": 4, "height": 3},
        {"id": IDS[1], "mime": "image/jpeg", "bytes": 220, "width": 8, "height": 6}
    ]);
    let historical: BTreeMap<String, ViewManifest> = serde_json::from_str(include_str!(
        "../../../../../aft/tests/fixtures/tool_views/read-before-picture.json"
    ))
    .unwrap();
    for (pin, kept) in &historical {
        let current = view(pin).unwrap();
        assert_eq!(kept.template_revision, 2);
        assert_eq!(current.compare_with_kept(kept), ViewChange::NewerTemplate);
        assert!(current.record_schema.is_growth_of(&kept.record_schema));

        let mut sample = json!({
            "input": fixture("read-picture", "input.json"),
            "record": record["arguments"]["body"],
            "output": OUTPUT,
        });
        let draw = |manifest: &ViewManifest, slot: &str, sample: &Value, profile| {
            evaluate(
                pin,
                &manifest.template[slot],
                &manifest.record_schema,
                &manifest.tool.as_ref().unwrap().input_schema,
                sample,
                profile,
            )
        };
        let page = |manifest: &ViewManifest, sample: &Value| {
            draw(manifest, "page", sample, Profile::ToolPage)
        };
        let same_row = |sample: &Value| {
            assert_eq!(
                draw(current, "row", sample, Profile::ToolRow).blocks,
                draw(kept, "row", sample, Profile::ToolRow).blocks
            );
        };

        same_row(&sample);
        let without_media = page(current, &sample);
        assert_picture_page(&without_media, &[], OUTPUT);
        assert_eq!(without_media.blocks, page(kept, &sample).blocks);

        sample["media"] = media.clone();
        assert_picture_page(&page(current, &sample), &IDS, OUTPUT);
        assert_picture_page(&page(kept, &sample), &[], OUTPUT);

        sample["record"]["readKind"] = json!("text");
        sample["output"] = json!("text file contents");
        same_row(&sample);
        let text_page = page(current, &sample);
        assert_picture_page(&text_page, &[], "text file contents");
        assert_eq!(text_page.blocks, page(kept, &sample).blocks);
    }
}

#[test]
fn read_side_bash_kill_describes_only_confirmed_stops_as_stopped() {
    for (case, expected) in [
        (Some("bash-kill-stopped"), "Stopped"),
        (Some("bash-kill-already-finished"), "Tried to stop"),
        (Some("bash-kill-not-stopped"), "Tried to stop"),
        (None, "Tried to stop"),
    ] {
        let frame = case.map(|case| fixture(case, "001-record.json"));
        let words = call_words(
            "bash_kill",
            frame.as_ref().map(|frame| &frame["arguments"]["body"]),
        );
        assert_eq!(words.verb, expected, "{case:?}");
        assert_eq!(words.one.as_deref(), Some("command"), "{case:?}");
        assert_eq!(words.many.as_deref(), Some("commands"), "{case:?}");
    }
}

#[test]
fn read_side_call_words_match_recorded_outcomes() {
    let mut mismatches = Vec::new();
    let command = Some(("command", "commands"));
    let file = Some(("file", "files"));
    let folder = Some(("folder", "folders"));
    for (case, verb, objects) in [
        ("bash-kill-already-finished", "Tried to stop", command),
        ("bash-kill-not-stopped", "Tried to stop", command),
        ("bash-kill-stopped", "Stopped", command),
        ("bash-status-exit-0", "Checked on", command),
        ("bash-status-exit-101", "Checked on", command),
        ("bash-status-not-found", "Checked on", command),
        ("bash-status-running", "Checked on", command),
        ("bash-status-stopped", "Checked on", command),
        ("bash-watch-exit-0", "Waited for", command),
        ("bash-watch-still-running", "Waited for", command),
        ("bash-watch-timed-out", "Waited for", command),
        ("glob-files", "Searched", None),
        ("glob-no-files", "Searched", None),
        ("grep-matches", "Searched", None),
        ("grep-no-matches", "Searched", None),
        ("outline-file", "Read", file),
        ("outline-files", "Listed", folder),
        ("outline-folder", "Listed", folder),
        ("outline-not-found", "Tried to read", file),
        ("read-failed", "Tried to read", file),
        ("read-file", "Read", file),
        ("read-folder", "Listed", folder),
        ("read-issue", "Read", Some(("issue", "issues"))),
        ("read-lines", "Read", file),
        ("read-not-allowed", "Tried to read", file),
        ("read-not-found", "Tried to read", file),
        ("read-one-line", "Read", file),
        ("read-picture", "Read", file),
        (
            "read-pull-request",
            "Read",
            Some(("pull request", "pull requests")),
        ),
        ("search-no-results", "Searched", None),
        ("search-results", "Searched", None),
        ("zoom-symbols", "Read", file),
    ] {
        let frame = fixture(case, "001-record.json");
        let meta = fixture(case, "case.json");
        let tool = meta["tool"].as_str().unwrap();
        let actual = call_words(tool, Some(&frame["arguments"]["body"]));
        let actual = (
            actual.verb.as_str(),
            actual.one.as_deref(),
            actual.many.as_deref(),
        );
        let expected = (
            verb,
            objects.map(|(one, _)| one),
            objects.map(|(_, many)| many),
        );
        if actual != expected {
            mismatches.push(format!("{case}: expected {expected:?}; got {actual:?}"));
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[test]
fn read_side_call_words_describe_missing_records_and_failed_zoom_as_attempts() {
    for tool in ["read", "outline", "zoom"] {
        let words = call_words(tool, None);
        assert_eq!(words.verb, "Tried to read", "{tool}");
        assert_eq!(words.one.as_deref(), Some("file"), "{tool}");
        assert_eq!(words.many.as_deref(), Some("files"), "{tool}");
    }
    let failed_zoom = json!({"outcome":"error", "path":"src/display.rs", "targetCount":1});
    let words = call_words("zoom", Some(&failed_zoom));
    assert_eq!(words.verb, "Tried to read");
    assert_eq!(words.one.as_deref(), Some("file"));
    assert_eq!(words.many.as_deref(), Some("files"));
}

fn fixture(case: &str, file: &str) -> Value {
    let path = crate::test_support::manifest_dir()
        .join("../aft/tests/fixtures/tool_views/aft-provider-views-read-side-v1/calls")
        .join(case)
        .join(file);
    let bytes = std::fs::read(&path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
    serde_json::from_slice(&bytes).unwrap()
}

fn call_words(tool: &str, record: Option<&Value>) -> chat::Words {
    let view = view(pin_for(tool).unwrap()).unwrap();
    let summary = serde_json::to_value(view.summary.as_ref().unwrap()).unwrap();
    chat::call_words(tool, Some(&summary), record, None)
}
