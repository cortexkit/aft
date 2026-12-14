use super::helpers::AftProcess;
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::tempdir;

fn write_file(root: &Path, relative: &str, content: &str) -> PathBuf {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(&path, content).unwrap();
    path
}

fn send(aft: &mut AftProcess, request: serde_json::Value) -> serde_json::Value {
    aft.send(&request.to_string())
}

#[test]
fn outline_files_reports_unsupported_language_skips() {
    let dir = tempdir().unwrap();
    let supported = write_file(dir.path(), "src/app.ts", "export function app() {}\n");
    let unsupported = write_file(dir.path(), "notes.txt", "not outlineable\n");

    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);

    let resp = send(
        &mut aft,
        json!({
            "id": "outline-unsupported",
            "command": "outline",
            "files": [supported, unsupported],
        }),
    );

    assert_eq!(resp["success"], true, "outline should complete: {resp:?}");
    let text = resp["text"].as_str().expect("outline text");
    assert!(
        text.contains("src/\n  app.ts"),
        "supported file should render: {text}"
    );

    let skipped = resp["skipped_files"]
        .as_array()
        .expect("skipped_files array");
    assert_eq!(skipped.len(), 1, "one file should be skipped: {resp:?}");
    assert_eq!(skipped[0]["file"], "notes.txt");
    assert_eq!(skipped[0]["reason"], "unsupported_language");

    assert!(aft.shutdown().success());
}

#[test]
fn outline_directory_reports_parse_error_skips() {
    let dir = tempdir().unwrap();
    write_file(dir.path(), "src/valid.ts", "export function valid() {}\n");
    write_file(dir.path(), "src/invalid.ts", "export function broken( {\n");
    // TypeScript recovers a declaration from the invalid source, so outline
    // shows it as partial. Markdown beyond the nesting guard is a true parse
    // failure and preserves the parse_error skip coverage.
    let deep_markdown = "# Title\n\n".to_string();
    deep_markdown.push_str(&"> ".repeat(129));
    deep_markdown.push_str("x\n");
    write_file(dir.path(), "src/unparseable.md", &deep_markdown);

    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);

    let resp = send(
        &mut aft,
        json!({
            "id": "outline-parse-error",
            "command": "outline",
            "directory": dir.path(),
        }),
    );

    assert_eq!(resp["success"], true, "outline should complete: {resp:?}");
    let text = resp["text"].as_str().expect("outline text");
    assert!(
        text.contains("valid.ts"),
        "valid file should render: {text}"
    );
    assert!(
        text.contains("invalid.ts"),
        "recovered file should render as a partial outline: {text}"
    );
    assert_eq!(
        text.matches("Partial outline:").count(),
        1,
        "recovered file should have one warning: {text}"
    );
    assert_eq!(resp["complete"], false, "response: {resp:?}");
    assert_eq!(resp["gaps"][0]["code"], "partial_outline");

    let skipped = resp["skipped_files"]
        .as_array()
        .expect("skipped_files array");
    assert_eq!(skipped.len(), 1, "one file should be skipped: {resp:?}");
    assert_eq!(
        skipped[0]["file"].as_str().unwrap().replace('\\', "/"),
        "src/unparseable.md"
    );
    assert_eq!(skipped[0]["reason"], "parse_error");

    assert!(aft.shutdown().success());
}

#[test]
fn outline_directory_reports_walk_truncation() {
    let dir = tempdir().unwrap();
    for index in 0..201 {
        write_file(
            dir.path(),
            &format!("src/file_{index:03}.ts"),
            "export function item() {}\n",
        );
    }

    let mut aft = AftProcess::spawn();
    assert_eq!(aft.configure(dir.path())["success"], true);

    let resp = send(
        &mut aft,
        json!({
            "id": "outline-truncated",
            "command": "outline",
            "directory": dir.path(),
        }),
    );

    assert_eq!(resp["success"], true, "outline should complete: {resp:?}");
    assert_eq!(resp["complete"], false, "response: {resp:?}");
    assert_eq!(resp["walk_truncated"], true, "response: {resp:?}");

    assert!(aft.shutdown().success());
}
