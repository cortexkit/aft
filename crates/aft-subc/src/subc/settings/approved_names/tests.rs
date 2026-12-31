use super::*;
use subc_protocol::config::{ConfigLeftOut, LeftOutValue};

pub(in crate::subc::settings) fn schema() -> Schema {
    Schema::new(crate::config_live::schema::settings_declaration()).unwrap()
}

pub(in crate::subc::settings) fn view(schema: &Schema, generation: u64, user: Value) -> ConfigView {
    let tuple = schema
        .review_tuple(
            &[LayerValue::new(Layer::User, user.clone())],
            &ValidationContext::new("aft", None),
        )
        .unwrap();
    ConfigView::new(
        generation,
        tuple.effective,
        tuple.sources,
        vec![ConfigLayerSnapshot::file(
            "aft",
            ConfigLayer::User,
            "/never/read/aft.jsonc",
            Some(serde_json::to_vec(&user).unwrap()),
        )],
        ConfigStatus::Active,
    )
}

pub(in crate::subc::settings) fn row(path: &str, value: Value) -> ConfigLeftOut {
    let mut row = ConfigLeftOut::new(path, ConfigLayer::User, left_out_codes::UNKNOWN, "unknown");
    row.value = Some(LeftOutValue(value));
    row
}

#[test]
fn approved_names_apply_two_old_names_without_reading_the_file() {
    let schema = schema();
    let mut view = view(&schema, 3, json!({"memory":"lean"}));
    view.left_out = vec![
        row("/semantic_search", json!(false)),
        row("/search_index", json!(false)),
    ];
    let notes = apply(&mut view, &schema);
    assert_eq!(view.effective["indexes"]["semantic"], false);
    assert_eq!(view.effective["indexes"]["trigram"], false);
    assert_eq!(view.effective["memory"], "lean");
    assert_eq!(view.sources["/indexes/semantic"], Layer::User);
    assert!(notes
        .iter()
        .any(|note| note.contains("`semantic_search`: `indexes.semantic`")));
    assert!(notes
        .iter()
        .any(|note| note.contains("`search_index`: `indexes.trigram`")));
}

#[test]
fn approved_names_choose_the_current_name_and_ignore_bad_and_retired_values() {
    let schema = schema();
    let mut view = view(&schema, 3, json!({"indexes":{"semantic":true}}));
    view.left_out = vec![
        row("/semantic_search", json!(false)),
        row("/search_index", json!("private-marker-not-a-boolean")),
        row("/bridge", json!({"hang_threshold":25})),
        row("/views", json!({"idle_checkout_hours":9,"enabled":true})),
    ];
    let notes = apply(&mut view, &schema).join("\n");
    assert_eq!(view.effective["indexes"]["semantic"], true);
    assert_eq!(view.effective["indexes"]["trigram"], true);
    assert_eq!(view.effective["idle"]["checkout_hours"], 9);
    assert!(view.effective.pointer("/bridge/hang_threshold").is_none());
    assert!(view
        .effective
        .pointer("/views/idle_checkout_hours")
        .is_none());
    assert!(notes.contains("did not use `semantic_search`"));
    assert!(notes.contains("ignored `search_index`"));
    assert!(notes.contains(feature_config::RETIRED_HANG_THRESHOLD_NOTE));
    assert!(!notes.contains("private-marker-not-a-boolean"));
}

#[test]
fn approved_names_ignore_unapproved_and_non_user_rows_and_rows_without_values() {
    let schema = schema();
    let mut original = view(&schema, 3, json!({}));
    let user = row("/semantic_search", json!(false));
    for (status, layer, code, has_value) in [
        (ConfigStatus::Active, ConfigLayer::User, "unknown", false),
        (
            ConfigStatus::Active,
            ConfigLayer::Workspace,
            "unknown",
            true,
        ),
        (ConfigStatus::Active, ConfigLayer::Project, "unknown", true),
        (
            ConfigStatus::Active,
            ConfigLayer::User,
            "value_invalid",
            true,
        ),
        (ConfigStatus::Unstamped, ConfigLayer::User, "unknown", true),
        (
            ConfigStatus::Unknown("future".into()),
            ConfigLayer::User,
            "unknown",
            true,
        ),
    ] {
        original.status = status;
        let mut row = user.clone();
        row.layer = layer;
        row.code = code.into();
        if !has_value {
            row.value = None;
        }
        original.left_out = vec![row];
        let mut actual = original.clone();
        assert!(apply(&mut actual, &schema).is_empty());
        assert_eq!(actual, original);
    }
}

#[test]
fn approved_names_do_not_let_workspace_or_project_lift_the_users_index_limit() {
    let schema = schema();
    for (wire, layer) in [
        (ConfigLayer::Project, Layer::Project),
        (ConfigLayer::Workspace, Layer::Workspace),
    ] {
        let mut view = view(&schema, 3, json!({}));
        view.project_id = Some("project".into());
        view.layers.push(ConfigLayerSnapshot::file(
            "aft",
            wire,
            "/project/aft.jsonc",
            Some(br#"{"indexes":{"semantic":true,"callgraph":false}}"#.to_vec()),
        ));
        view.effective["indexes"]["callgraph"] = json!(false);
        view.sources.insert("/indexes/semantic".into(), layer);
        view.sources.insert("/indexes/callgraph".into(), layer);
        view.left_out = vec![row("/semantic_search", json!(false))];

        apply(&mut view, &schema);
        assert_eq!(view.effective["indexes"]["semantic"], false);
        assert_eq!(view.sources["/indexes/semantic"], Layer::User);
        assert_eq!(view.effective["indexes"]["callgraph"], false);
        assert_eq!(view.sources["/indexes/callgraph"], layer);
    }
}

#[test]
fn approved_names_that_cannot_be_translated_leave_the_settings_as_they_came() {
    let schema = schema();
    let mut view = view(&schema, 3, json!({"memory":"lean"}));
    view.layers.push(ConfigLayerSnapshot::file(
        "aft",
        ConfigLayer::Workspace,
        "/workspace/aft.jsonc",
        Some(b"{".to_vec()),
    ));
    view.left_out = vec![row("/semantic_search", json!(false))];
    let came = view.clone();

    let notes = apply(&mut view, &schema);
    assert_eq!(view, came);
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].contains("under older names"), "{notes:?}");
}
