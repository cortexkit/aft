use super::*;
use cortexkit_role_tool_provider::call::SchemaPin;
use occipital_lang::chat::{
    self, CallItem, Change, Entry, Fold, Item, ItemKind, Settings, Stretches,
};
use serde_json::Value;

#[test]
fn read_side_views_cover_every_current_pin_and_no_older_one() {
    let mut names = std::collections::BTreeSet::new();
    for tool in versions::current_pin_tools() {
        if !TOOLS.iter().any(|(name, _)| *name == tool.name) {
            continue;
        }
        names.insert(tool.name.clone());
        let pin = tool.schema_pin().encode().unwrap();
        let view = view(&pin).unwrap_or_else(|| panic!("missing read-side view {pin}"));
        assert!(view.check_pin(&pin).unwrap(), "{pin}");
        assert_eq!(view.template_revision, 1, "{pin}");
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
    assert_eq!(names.len(), TOOLS.len(), "{names:?}");
    // The names heads used before the 18 Dec tool window have no view.
    for old in ["aft_search", "aft_outline", "aft_zoom"] {
        assert!(VIEWS
            .values()
            .all(|view| view.tool.as_ref().unwrap().name != old));
    }
}

#[test]
fn read_side_templates_use_only_listed_words() {
    for view in VIEWS.values() {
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
        summary("read"),
        json!([{"verb":"Read","now":"Reading","one":"file","many":"files","same":"path",
            "kind":"read","what":{"field":"path","form":"file_name"}}])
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
}

#[test]
fn read_side_bash_kill_folds_only_confirmed_stops_as_stopped() {
    let view = view(pin_for("bash_kill").unwrap()).unwrap();
    let summary = serde_json::to_value(view.summary.as_ref().unwrap()).unwrap();
    macro_rules! record {
        ($case:literal) => {
            serde_json::from_str::<Value>(include_str!(concat!(
                "../../../../../aft/tests/fixtures/tool_views/aft-provider-views-read-side-v1/calls/",
                $case,
                "/001-record.json"
            )))
            .unwrap()
        };
    }
    let records = [
        record!("bash-kill-stopped"),
        record!("bash-kill-already-finished"),
        record!("bash-kill-not-stopped"),
    ];
    for (count, tried) in [
        (3, "Tried to stop 2 commands"),
        (4, "Tried to stop 3 commands"),
    ] {
        let mut items = Vec::new();
        let mut words = BTreeMap::new();
        for i in 0..count {
            let key = format!("kill-{i}");
            let record = records.get(i).map(|frame| &frame["arguments"]["body"]);
            words.insert(
                key.clone(),
                chat::call_words("bash_kill", Some(&summary), record, None),
            );
            items.push(Item {
                id: key.clone(),
                kind: ItemKind::Call,
                message_id: "kill-commands".into(),
                call: Some(CallItem {
                    key,
                    tool: "bash_kill".into(),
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
            panic!("expected one stretch for {count} calls: {update:?}");
        };
        assert_eq!(
            stretch.phrases,
            ["Stopped 1 command", tried],
            "{count} calls"
        );
    }
}
