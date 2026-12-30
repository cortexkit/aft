use super::*;
use std::{fs, path::Path};

#[test]
fn harness_display_matches_plugin_vectors() {
    let package = std::env::var_os("CARGO_MANIFEST_DIR").unwrap();
    let vectors = Path::new(&package).join("../../test-vectors/harness-display-v1");
    for (app, harness) in [("opencode", Harness::OpenCode), ("pi", Harness::Pi)] {
        let mut count = 0;
        for dir in fs::read_dir(vectors.join(app)).unwrap() {
            for entry in fs::read_dir(dir.unwrap().path()).unwrap() {
                let path = entry.unwrap().path();
                let case: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                let actual = project(
                    harness,
                    case["tool"].as_str().unwrap(),
                    &case["args"],
                    &case["reply"],
                    case["root"].as_str().unwrap(),
                );
                assert_eq!(
                    serde_json::to_string(&actual).unwrap(),
                    serde_json::to_string(&case["expected"]).unwrap(),
                    "{}",
                    path.display()
                );
                count += 1;
            }
        }
        assert!(count >= 25, "incomplete {app} fixture set: {count}");
    }
}

#[test]
fn harness_display_shortens_diff_before_text_and_keeps_complete_lines() {
    let line = "+ä🌱\n";
    let extra = "read me";
    let value = bound(
        json!({"details": {"diff": line.repeat(90_000), "text": extra}}),
        true,
    )
    .unwrap();
    assert!(serde_json::to_vec(&value).unwrap().len() <= MAX_BYTES);
    let diff = value["details"]["diff"].as_str().unwrap();
    assert!(!diff.is_empty());
    assert_eq!(diff.matches(line).count() * line.len(), diff.len());
    assert_eq!(value["details"]["text"], extra);
    assert_eq!(value["details"]["truncated"], true);
    assert!(bound(
        json!({"metadata": {"files": ["x".repeat(MAX_BYTES)]}}),
        false
    )
    .is_none());
}

#[test]
fn harness_display_windows_titles_are_worktree_relative() {
    let title = project(
        Harness::OpenCode,
        "read",
        &json!({"path":"d:\\PROJECT\\code\\mod.rs"}),
        &json!({"success":true}),
        "D:\\Project",
    )
    .unwrap();
    assert_eq!(title, json!({"metadata":{"title":"code\\mod.rs"}}));
}
