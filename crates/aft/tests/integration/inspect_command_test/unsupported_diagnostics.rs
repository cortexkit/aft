use super::{
    configured_context, fixture_project, inspect_tool_call, python_progress_fixture,
    scoped_diagnostics_inspect, write_file,
};
use serde_json::{json, Value};
use std::process::Command;

#[path = "nothing_to_check.rs"]
mod nothing_to_check;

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
    let reason = response["partial_reason"].as_str().expect("partial reason");
    assert!(!reason.contains("retry"), "{reason}");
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

#[test]
fn scoped_tracked_and_ignored_html_without_a_checker_is_not_retryable() {
    let (_temp, root) = fixture_project();
    let tracked = "index.html";
    let ignored = "generated/index.html";
    write_file(&root, ".gitignore", "/generated/\n");
    for file in [tracked, ignored] {
        write_file(&root, file, "<!doctype html><title>Example</title>\n");
    }
    for args in [["init", "--quiet"].as_slice(), &["add", "--", tracked]] {
        let output =
            crate::test_helpers::apply_hermetic_git_env(Command::new("git").current_dir(&root))
                .args(args)
                .output()
                .expect("git fixture");
        assert!(output.status.success(), "git {args:?}: {output:?}");
    }

    let ctx = configured_context(&root);
    for (file, scope_files) in [(tracked, 1), (ignored, 0)] {
        let response =
            scoped_diagnostics_inspect(&ctx, &format!("inspect-html-{scope_files}"), file);
        assert_no_analysis(&response, file, "Html", scope_files);
    }
}

#[test]
fn scoped_markdown_without_a_checker_keeps_python_findings() {
    let (temp, ctx) = python_progress_fixture(Some("finish"));
    let file = "readme.md";
    write_file(temp.path(), file, "# Title\n");
    let response = inspect_tool_call(
        &ctx,
        json!({
            "id": "inspect-python-and-markdown",
            "command": "inspect",
            "sections": "diagnostics",
            "scope": [file, "broken.py"],
        }),
    );
    assert_eq!(response["success"], true, "{response:#}");
    assert_eq!(response["complete"], false, "{response:#}");
    assert_eq!(
        response["summary"]["diagnostics"]["by_producer"]["python"]["errors"], 1,
        "{response:#}"
    );
    let text = response["text"].as_str().expect("rendered text");
    assert!(
        text.contains("- Diagnostics: no analysis for Markdown (1 file)."),
        "{text}"
    );
    assert!(!text.contains("the checker gave no answer"), "{text}");
}
