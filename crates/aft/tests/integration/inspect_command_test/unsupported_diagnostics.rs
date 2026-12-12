use super::{configured_context, fixture_project, scoped_diagnostics_inspect, write_file};
use serde_json::Value;

fn assert_no_analysis(response: &Value, file: &str, language: &str, scope_files: u64) {
    assert_eq!(response["success"], true, "{response:#}");
    assert_eq!(response["scope_files"], scope_files, "{response:#}");
    assert_eq!(response["complete"], false, "{response:#}");
    assert!(response["summary"]["diagnostics"]["errors"].is_null());
    let gap = response["gaps"]
        .as_array()
        .and_then(|gaps| gaps.iter().find(|gap| gap["kind"] == "uncovered_file"))
        .unwrap_or_else(|| panic!("uncovered_file gap missing: {response:#}"));
    assert_eq!(gap["file"], file);
    assert!(gap["reason"]
        .as_str()
        .is_some_and(|reason| reason.contains("no LSP producer")));

    let text = response["text"].as_str().expect("rendered text");
    assert!(
        text.lines()
            .any(|line| line == format!("- Diagnostics: no analysis for {language} (1 file).")),
        "{text}"
    );
    assert!(!text.contains("the checker gave no answer"), "{text}");
    assert!(!text.contains("Retry"), "{text}");
}

#[test]
fn scoped_markdown_without_a_checker_is_not_retryable() {
    let (_temp, root) = fixture_project();
    let file = "docs/readme.md";
    write_file(&root, file, "# Title\n\nsome prose\n");
    let ctx = configured_context(&root);
    let response = scoped_diagnostics_inspect(&ctx, "inspect-markdown-no-checker", file);
    assert_no_analysis(&response, file, "Markdown", 1);
}

#[test]
fn scoped_ignored_markdown_without_a_checker_is_not_retryable() {
    let (_temp, root) = fixture_project();
    let file = "notes/readme.md";
    write_file(&root, ".aftignore", "/notes/\n");
    write_file(&root, file, "# Ignored notes\n");
    let ctx = configured_context(&root);
    let response = scoped_diagnostics_inspect(&ctx, "inspect-ignored-markdown-no-checker", file);
    assert_no_analysis(&response, file, "Markdown", 0);
}
