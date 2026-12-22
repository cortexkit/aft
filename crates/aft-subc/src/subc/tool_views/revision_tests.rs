use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use cortexkit_role_tool_provider::views::{ViewChange, ViewEntry, ViewTool};
use serde_json::{json, Value};

use super::{bus_snapshot, view, ToolVersion, ViewManifest};

const BASH_DIGEST: &str = "b1b9c46c6f578a6ac0c77a012009ac52df08218edf3bb96814a661a08f185629";
const BASELINE: &str = include_str!("published_manifests.json");
// Keep the regeneration filter stable when replacing the old fingerprint fixture.
const REGENERATE: &str =
    "cargo test -p aft-subc --lib regenerate_tool_view_fingerprints -- --ignored";

type Manifests = BTreeMap<String, Value>;

fn published_manifests() -> Manifests {
    bus_snapshot()
        .iter()
        .map(|(pin, bytes)| {
            let reply: Value = serde_json::from_slice(bytes).unwrap();
            let manifest = reply["views"].get(pin).expect("published view manifest");
            (pin.clone(), manifest.clone())
        })
        .collect()
}

#[derive(Debug, PartialEq, Eq)]
enum CompatibilityError {
    ToolView(ViewChange),
    NoticeRevisionNotRaised,
    ViewKindChanged,
}

fn compatibility_error(kept: &Value, fetched: &Value) -> Option<CompatibilityError> {
    if kept == fetched {
        return None;
    }
    let decode = |value: &Value| serde_json::from_value::<ViewEntry>(value.clone()).unwrap();
    match (decode(kept), decode(fetched)) {
        (ViewEntry::Manifest(kept), ViewEntry::Manifest(fetched)) => {
            match fetched.compare_with_kept(&kept) {
                ViewChange::Same | ViewChange::NewerTemplate => None,
                change => Some(CompatibilityError::ToolView(change)),
            }
        }
        (ViewEntry::Notice(kept), ViewEntry::Notice(fetched)) => {
            // The tool-view comparator does not handle notice manifests.
            (fetched.template_revision <= kept.template_revision)
                .then_some(CompatibilityError::NoticeRevisionNotRaised)
        }
        _ => Some(CompatibilityError::ViewKindChanged),
    }
}

fn check_revisions(kept: &Manifests, current: &Manifests) {
    let errors: Vec<_> = kept
        .iter()
        .filter_map(|(pin, kept)| {
            let fetched = current.get(pin)?;
            compatibility_error(kept, fetched).map(|error| {
                format!(
                    "{pin}: {error:?} (template_revision {} -> {})",
                    kept["template_revision"], fetched["template_revision"]
                )
            })
        })
        .collect();
    assert!(errors.is_empty(), "{}", errors.join("\n"));
}

#[test]
fn published_views_match_compatible_manifests() {
    let kept: Manifests = serde_json::from_str(BASELINE).unwrap();
    let current = published_manifests();
    check_revisions(&kept, &current);
    let update: BTreeSet<_> = kept
        .keys()
        .chain(current.keys())
        .filter(|&pin| kept.get(pin) != current.get(pin))
        .collect();
    assert!(
        update.is_empty(),
        "refresh the published view manifests for {update:?}: {REGENERATE}"
    );
}

#[test]
#[ignore = "explicit fixture regeneration after bumping a view revision or adding a view"]
fn regenerate_tool_view_fingerprints() {
    let kept = serde_json::from_str(BASELINE).unwrap();
    let current = published_manifests();
    check_revisions(&kept, &current);
    // The build server mounts tracked fixtures read-only.
    let path = std::env::var_os("AFT_TOOL_VIEW_MANIFESTS_OUT")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(crate::test_support::manifest_dir())
                .join("src/subc/tool_views/published_manifests.json")
        });
    std::fs::write(
        path,
        format!("{}\n", serde_json::to_string_pretty(&current).unwrap()),
    )
    .unwrap();
}

fn sample_manifest() -> Value {
    serde_json::from_str(include_str!("kept_remote_bash.json")).unwrap()
}

const CONFLICT: Option<CompatibilityError> =
    Some(CompatibilityError::ToolView(ViewChange::Conflict));

#[test]
fn template_changes_require_a_strictly_higher_revision() {
    let old = sample_manifest();
    let revision = old["template_revision"].as_u64().unwrap();
    assert_eq!(compatibility_error(&old, &old), None);

    let mut new = old.clone();
    new["template"]["row"]["source"] = json!("New row");
    assert_eq!(compatibility_error(&old, &new), CONFLICT);
    new["template_revision"] = json!(revision - 1);
    assert_eq!(
        compatibility_error(&old, &new),
        Some(CompatibilityError::ToolView(ViewChange::Stale))
    );
    new["template_revision"] = json!(revision + 1);
    assert_eq!(compatibility_error(&old, &new), None);
}

#[test]
fn record_schema_changes_require_growth_and_a_higher_template_revision() {
    let old = sample_manifest();
    let template_revision = old["template_revision"].as_u64().unwrap();
    let schema_revision = old["record_schema"]["revision"].as_u64().unwrap();
    let mut new = old.clone();
    new["record_schema"]["fields"]["duration"] = json!("integer");
    new["template_revision"] = json!(template_revision + 1);
    assert_eq!(compatibility_error(&old, &new), CONFLICT);

    new["record_schema"]["revision"] = json!(schema_revision + 1);
    assert_eq!(compatibility_error(&old, &new), None);
    new["template_revision"] = json!(template_revision);
    assert_eq!(compatibility_error(&old, &new), CONFLICT);

    new["template_revision"] = json!(template_revision + 1);
    for (member, value) in [
        ("name", json!("aft/other/1")),
        ("fields", json!({"state": "integer"})),
        ("completion_fields", json!({})),
    ] {
        let mut incompatible = new.clone();
        incompatible["record_schema"][member] = value;
        assert_eq!(
            compatibility_error(&old, &incompatible),
            CONFLICT,
            "{member}"
        );
    }
}

#[test]
fn higher_template_revision_allows_new_help_and_reads_but_not_an_older_tool_version() {
    let mut old = sample_manifest();
    let revision = old["template_revision"].as_u64().unwrap();
    old["tool"].as_object_mut().unwrap().remove("semantics");
    old["tool"]["version"] = json!(ToolVersion::new(1, 1, 0));
    let mut new = old.clone();
    new["tool"]["input_schema"]["properties"]["wait"]["description"] = json!("New help");
    assert_eq!(compatibility_error(&old, &new), CONFLICT);
    new["template_revision"] = json!(revision + 1);
    assert_eq!(compatibility_error(&old, &new), None);

    // Since tool-provider 0.15.35 a view may declare new reads in a higher
    // template revision (a view filled when it opens), but not in the same one.
    new["reads"] = json!([{"op": "new-read"}]);
    assert_eq!(compatibility_error(&old, &new), None);
    new["template_revision"] = json!(revision);
    assert_eq!(compatibility_error(&old, &new), CONFLICT);
    new["template_revision"] = json!(revision + 1);
    new["reads"] = old["reads"].clone();
    new["tool"]["version"] = json!(ToolVersion::new(1, 0, 0));
    assert_eq!(compatibility_error(&old, &new), CONFLICT);
}

#[test]
fn sdk_compares_remote_bash_views_by_pin_and_revision() {
    // A higher template revision can refresh descriptions without changing the pin.
    let mut kept: ViewManifest =
        serde_json::from_str(include_str!("kept_remote_bash.json")).unwrap();
    let schema = kept.tool.as_ref().unwrap().input_schema.clone();
    let mut errors = Vec::new();
    for (pin, major) in [
        (format!("tp1:bash:{BASH_DIGEST}:3"), None),
        (format!("tp2:bash:{BASH_DIGEST}:1"), Some(1)),
        (format!("tp2:bash:{BASH_DIGEST}:2"), Some(2)),
    ] {
        if let Some(major) = major {
            kept.tool = Some(ViewTool::new_versioned(
                "bash",
                schema.clone(),
                ToolVersion::new(major, 0, 0),
            ));
        }
        assert!(kept.check_pin(&pin).unwrap());
        let fetched = view(&pin).unwrap();
        let change = fetched.compare_with_kept(&kept);
        if change != ViewChange::NewerTemplate {
            errors.push(format!(
                "{pin}: SDK comparison was {change:?} at template_revision {} (kept {})",
                fetched.template_revision, kept.template_revision
            ));
        }
    }
    assert!(errors.is_empty(), "{}", errors.join("\n"));
}
