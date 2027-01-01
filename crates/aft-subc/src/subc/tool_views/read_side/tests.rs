use std::collections::BTreeMap;

use super::super::{
    checker::{evaluate, read_side::assert_picture_page},
    read_side_pin as pin_for, served, versions, view, ViewManifest,
};
use super::*;
use cortexkit_role_tool_provider::{call::SchemaPin, views::ViewChange};
use occipital_lang::chat::{
    self, CallItem, Change, Entry, Fold, Item, ItemKind, Settings, Stretches,
};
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
fn read_side_bash_kill_folds_only_confirmed_stops_as_stopped() {
    let records = [
        "bash-kill-stopped",
        "bash-kill-already-finished",
        "bash-kill-not-stopped",
    ]
    .map(|case| fixture(case, "001-record.json"));
    for (count, tried) in [
        (3, "Tried to stop 2 commands"),
        (4, "Tried to stop 3 commands"),
    ] {
        let calls: Vec<_> = (0..count)
            .map(|i| {
                (
                    "bash_kill",
                    records.get(i).map(|frame| &frame["arguments"]["body"]),
                )
            })
            .collect();
        assert_eq!(
            folded(&calls),
            ["Stopped 1 command", tried],
            "{count} calls"
        );
    }
}

#[test]
fn read_side_folded_lines_match_recorded_outcomes() {
    let mut mismatches = Vec::new();
    for (case, expected) in [
        ("bash-kill-already-finished", "Tried to stop 1 command"),
        ("bash-kill-not-stopped", "Tried to stop 1 command"),
        ("bash-kill-stopped", "Stopped 1 command"),
        ("bash-status-exit-0", "Checked on 1 command"),
        ("bash-status-exit-101", "Checked on 1 command"),
        ("bash-status-not-found", "Checked on 1 command"),
        ("bash-status-running", "Checked on 1 command"),
        ("bash-status-stopped", "Checked on 1 command"),
        ("bash-watch-exit-0", "Waited for 1 command"),
        ("bash-watch-still-running", "Waited for 1 command"),
        ("bash-watch-timed-out", "Waited for 1 command"),
        ("glob-files", "Searched"),
        ("glob-no-files", "Searched"),
        ("grep-matches", "Searched"),
        ("grep-no-matches", "Searched"),
        ("outline-file", "Read 1 file"),
        ("outline-files", "Listed 1 folder"),
        ("outline-folder", "Listed 1 folder"),
        ("outline-not-found", "Tried to read 1 file"),
        ("read-failed", "Tried to read 1 file"),
        ("read-file", "Read 1 file"),
        ("read-folder", "Listed 1 folder"),
        ("read-issue", "Read 1 issue"),
        ("read-lines", "Read 1 file"),
        ("read-not-allowed", "Tried to read 1 file"),
        ("read-not-found", "Tried to read 1 file"),
        ("read-one-line", "Read 1 file"),
        ("read-picture", "Read 1 file"),
        ("read-pull-request", "Read 1 pull request"),
        ("search-no-results", "Searched"),
        ("search-results", "Searched"),
        ("zoom-symbols", "Read 1 file"),
    ] {
        let frame = fixture(case, "001-record.json");
        let meta = fixture(case, "case.json");
        let tool = meta["tool"].as_str().unwrap();
        let actual = folded(&[(tool, Some(&frame["arguments"]["body"]))]);
        if actual != [expected] {
            mismatches.push(format!("{case}: expected {expected:?}; got {actual:?}"));
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[test]
fn read_side_folds_missing_records_and_failed_zoom_as_attempts() {
    for tool in ["read", "outline", "zoom"] {
        assert_eq!(folded(&[(tool, None)]), ["Tried to read 1 file"], "{tool}");
    }
    let failed_zoom = json!({"outcome":"error", "path":"src/display.rs", "targetCount":1});
    assert_eq!(
        folded(&[("zoom", Some(&failed_zoom)), ("zoom", None)]),
        ["Tried to read 2 files"]
    );
}

fn fixture(case: &str, file: &str) -> Value {
    let path = crate::test_support::manifest_dir()
        .join("../aft/tests/fixtures/tool_views/aft-provider-views-read-side-v1/calls")
        .join(case)
        .join(file);
    let bytes = std::fs::read(&path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
    serde_json::from_slice(&bytes).unwrap()
}

fn folded(calls: &[(&str, Option<&Value>)]) -> Vec<String> {
    let mut items = Vec::new();
    let mut words = BTreeMap::new();
    for (i, &(tool, record)) in calls.iter().enumerate() {
        let key = format!("call-{i}");
        let view = view(pin_for(tool).unwrap()).unwrap();
        let summary = serde_json::to_value(view.summary.as_ref().unwrap()).unwrap();
        words.insert(
            key.clone(),
            chat::call_words(tool, Some(&summary), record, None),
        );
        items.push(Item {
            id: key.clone(),
            kind: ItemKind::Call,
            message_id: "tool-calls".into(),
            call: Some(CallItem {
                key,
                tool: tool.into(),
                ..CallItem::default()
            }),
            of: None,
        });
    }
    let update = Fold::new(Settings {
        kinds: BTreeMap::new(),
        stretches: Stretches::Collapsed,
    })
    .update(Change {
        replace: Some(items),
        words,
        reaches_start: Some(true),
        ..Change::default()
    });
    let [Entry::Stretch(stretch)] = update.entries.as_slice() else {
        panic!("expected one stretch: {update:?}");
    };
    stretch.phrases.clone()
}
