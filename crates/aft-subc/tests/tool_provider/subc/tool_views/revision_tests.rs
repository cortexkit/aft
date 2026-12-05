use std::{collections::BTreeMap, path::Path};

use cortexkit_role_tool_provider::views::{ViewChange, ViewTool};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::*;

const BASH_DIGEST: &str = "b1b9c46c6f578a6ac0c77a012009ac52df08218edf3bb96814a661a08f185629";
const BASELINE: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/src/subc/tool_views/published_fingerprints.json"
));
const REGENERATE: &str =
    "cargo test -p aft-subc --test tool_provider --features test-hooks regenerate_tool_view_fingerprints -- --ignored";

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
struct Fingerprint {
    template_revision: u64,
    fields: BTreeMap<String, String>,
}

type Fingerprints = BTreeMap<String, Fingerprint>;

fn fingerprint(view: &Value) -> Fingerprint {
    let fields = if view.get("notice").is_some() {
        vec![
            ("template", &view["template"]),
            ("notice.data_schema", &view["notice"]["data_schema"]),
        ]
    } else {
        vec![
            ("template", &view["template"]),
            ("record_schema", &view["record_schema"]),
            ("tool", &view["tool"]),
        ]
    };
    Fingerprint {
        template_revision: view["template_revision"].as_u64().unwrap(),
        fields: fields
            .into_iter()
            .map(|(field, value)| {
                let body = cortexkit_role_tool_display::canonical_body(value.as_object().unwrap())
                    .expect("canonical view field");
                (field.into(), format!("{:x}", Sha256::digest(body)))
            })
            .collect(),
    }
}

fn published_fingerprints() -> Fingerprints {
    bus_snapshot()
        .iter()
        .map(|(pin, bytes)| {
            let reply: Value = serde_json::from_slice(bytes).unwrap();
            (pin.clone(), fingerprint(&reply["views"][pin]))
        })
        .collect()
}

fn check_revisions(kept: &Fingerprints, current: &Fingerprints) {
    let mut errors = Vec::new();
    for (pin, old) in kept {
        let Some(new) = current.get(pin) else {
            continue;
        };
        if new.template_revision < old.template_revision {
            errors.push(format!(
                "{pin}: template_revision fell from {} to {}",
                old.template_revision, new.template_revision
            ));
        } else if new.template_revision == old.template_revision {
            for (field, hash) in &new.fields {
                if old.fields.get(field) != Some(hash) {
                    let field = if field == "tool" {
                        "tool (wire metadata, including input schema descriptions)"
                    } else {
                        field
                    };
                    errors.push(format!(
                        "{pin}: {field} changed at template_revision {}; bump template_revision",
                        old.template_revision
                    ));
                }
            }
        }
    }
    assert!(errors.is_empty(), "{}", errors.join("\n"));
}

#[test]
fn published_views_require_a_revision_bump_for_changed_content() {
    let kept: Fingerprints = serde_json::from_str(BASELINE).unwrap();
    let current = published_fingerprints();
    check_revisions(&kept, &current);
    let update: BTreeSet<_> = kept
        .keys()
        .chain(current.keys())
        .filter(|&pin| kept.get(pin) != current.get(pin))
        .collect();
    assert!(
        update.is_empty(),
        "refresh the fingerprints for {update:?}: {REGENERATE}"
    );
}

#[test]
#[ignore = "explicit fixture regeneration after bumping a view revision or adding a view"]
fn regenerate_tool_view_fingerprints() {
    let kept = serde_json::from_str(BASELINE).unwrap();
    let current = published_fingerprints();
    check_revisions(&kept, &current);
    let path = Path::new(crate::test_support::manifest_dir())
        .join("src/subc/tool_views/published_fingerprints.json");
    std::fs::write(
        path,
        format!("{}\n", serde_json::to_string_pretty(&current).unwrap()),
    )
    .unwrap();
}

#[test]
fn remote_bash_wire_views_can_replace_kept_declarations() {
    // These pins were published before the runon description documented Windows memory.
    let mut kept: ViewManifest = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/src/subc/tool_views/kept_remote_bash.json"
    )))
    .unwrap();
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
                "{pin}: {change:?} at template_revision {} (kept {}); tool.input_schema.properties.runon.description changed, bump template_revision",
                fetched.template_revision, kept.template_revision
            ));
        }
    }
    assert!(errors.is_empty(), "{}", errors.join("\n"));
}
