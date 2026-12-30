use super::*;
use std::{fs, path::Path};

#[test]
fn harness_display_matches_plugin_vectors() {
    let package = std::env::var_os("CARGO_MANIFEST_DIR").unwrap();
    let vectors = Path::new(&package).join("../../test-vectors/harness-display-v1");
    let schemas: Value =
        serde_json::from_slice(&fs::read(vectors.join("pi/output-schemas.json")).unwrap()).unwrap();
    for (app, harness) in [("opencode", Harness::OpenCode), ("pi", Harness::Pi)] {
        let mut count = 0;
        let mut structured_count = 0;
        for dir in fs::read_dir(vectors.join(app)).unwrap() {
            let dir = dir.unwrap();
            if !dir.file_type().unwrap().is_dir() {
                continue;
            }
            for entry in fs::read_dir(dir.path()).unwrap() {
                let path = entry.unwrap().path();
                let case: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                let tool = case["tool"].as_str().unwrap();
                let actual = project(
                    harness,
                    tool,
                    &case["args"],
                    &case["reply"],
                    case["root"].as_str().unwrap(),
                );
                if let Some(expected) = case.get("structured") {
                    assert_eq!(harness, Harness::Pi);
                    assert_eq!(actual.as_ref(), case.get("display"), "{}", path.display());
                    assert_eq!(
                        project_structured(tool, &case["reply"], &schemas[tool]).as_ref(),
                        Some(expected),
                        "{}",
                        path.display()
                    );
                    if let Some(terminal) = case.get("terminal") {
                        let tool = terminal["tool"].as_str().unwrap();
                        assert_eq!(
                            project(
                                harness,
                                tool,
                                &Value::Null,
                                &terminal["reply"],
                                case["root"].as_str().unwrap()
                            )
                            .as_ref(),
                            terminal.get("display")
                        );
                        assert_eq!(
                            project_structured(tool, &terminal["reply"], &schemas[tool]).as_ref(),
                            terminal.get("structured")
                        );
                    }
                    structured_count += 1;
                    continue;
                }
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
        assert_eq!(structured_count, if harness == Harness::Pi { 7 } else { 0 });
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
