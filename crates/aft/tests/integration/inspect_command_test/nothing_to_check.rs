use super::super::*;

#[test]
fn inspect_command_empty_and_unsupported_directory() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir(root.join("docs")).unwrap();
    fs::create_dir(root.join("empty")).unwrap();
    fs::create_dir(root.join("ignored")).unwrap();
    fs::write(root.join("ignored/.gitignore"), "*\n").unwrap();
    fs::write(root.join("ignored/hidden.md"), "# Ignored\n").unwrap();
    fs::write(root.join("docs/README.md"), "# Notes\n").unwrap();
    fs::write(root.join("docs/cases.jsonl"), "{}\n").unwrap();
    let ctx = configured_context(root);

    let response = scoped_diagnostics_inspect(&ctx, "docs-only", "docs");
    let text = response["text"].as_str().unwrap();
    assert_eq!(response["complete"], false, "{response:#}");
    assert!(
        text.starts_with(
            "PARTIAL: Diagnostics: no analysis for Markdown (1 file) and Plain text (1)."
        ),
        "{text}"
    );
    assert!(
        text.contains("- Diagnostics: no analysis for Markdown (1 file) and Plain text (1)."),
        "{text}"
    );
    assert!(!text.contains("0 errors, 0 warnings"), "{text}");
    let gaps = response["gaps"].as_array().unwrap();
    assert!(
        gaps.iter()
            .any(|gap| gap["cause"]["reason_code"] == "language_unsupported"),
        "{response:#}"
    );

    let empty = scoped_diagnostics_inspect(&ctx, "empty", "empty");
    assert_eq!(empty["complete"], false, "{empty:#}");
    assert!(
        empty["text"]
            .as_str()
            .unwrap()
            .starts_with("PARTIAL: Diagnostics: no files in this scope."),
        "{empty:#}"
    );

    let ignored = scoped_diagnostics_inspect(&ctx, "ignored", "ignored");
    assert_eq!(ignored["complete"], false, "{ignored:#}");
    assert!(
        ignored["text"]
            .as_str()
            .unwrap()
            .starts_with("PARTIAL: Diagnostics: no files in this scope."),
        "{ignored:#}"
    );

    let todos = inspect_tool_call(
        &ctx,
        json!({"id":"todos", "command":"inspect", "scope":"docs", "sections":"todos"}),
    );
    assert!(
        !todos["text"]
            .as_str()
            .unwrap()
            .contains("Diagnostics: no analysis"),
        "{todos:#}"
    );
}

#[test]
fn inspect_command_supported_file_prevents_unsupported_folder_gap() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir(root.join("docs")).unwrap();
    fs::write(root.join("docs/README.md"), "# Notes\n").unwrap();
    fs::write(root.join("docs/cases.jsonl"), "{}\n").unwrap();
    fs::write(root.join("docs/example.py"), "value = 1\n").unwrap();
    let ctx = configured_context(root);
    let response = scoped_diagnostics_inspect(&ctx, "mixed", "docs");
    let text = response["text"].as_str().unwrap();
    assert!(!text.contains("no analysis for Markdown"), "{text}");
    assert!(!text.contains("no files in this scope"), "{text}");
}
