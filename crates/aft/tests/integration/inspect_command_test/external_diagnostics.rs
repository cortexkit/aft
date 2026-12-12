use super::*;

#[test]
fn scoped_diagnostics_distinguishes_external_rust_workspace_from_missing_manifest() {
    let (_temp, root) = fixture_project();
    let outside = root.with_file_name("sibling-checkout");
    write_file(
        &outside,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/side\"]\nresolver = \"2\"\n",
    );
    write_file(
        &outside,
        "crates/side/Cargo.toml",
        "[package]\nname = \"side\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    let file = write_file(&outside, "crates/side/src/lib.rs", "pub fn side() {}\n");
    write_file(&root, "src/lib.rs", "pub fn local() {}\n");
    let ctx = configured_context(&root);

    let outside = inspect_tool_call_outside(
        &ctx,
        json!({
            "id": "inspect-outside-rust-workspace",
            "command": "inspect",
            "sections": "diagnostics",
            "scope": file,
        }),
    );
    assert_eq!(outside["inspect_terminal"], "partial", "{outside:#}");
    assert_eq!(outside["complete"], false, "{outside:#}");
    let text = outside["text"].as_str().expect("rendered diagnostics");
    assert_eq!(
        text.lines().next(),
        Some("PARTIAL: Rust wasn't checked for errors (outside this session's project folder; AFT runs language servers only inside it)."),
        "{text}"
    );
    assert!(
        text.lines()
            .any(|line| line == "- Rust errors: 1 file; outside this session's project folder."),
        "{text}"
    );
    assert!(!text.contains("no project file"), "{text}");

    let inside =
        scoped_diagnostics_inspect(&ctx, "inspect-inside-rust-missing-manifest", "src/lib.rs");
    assert_eq!(inside["inspect_terminal"], "partial", "{inside:#}");
    assert_eq!(inside["complete"], false, "{inside:#}");
    let text = inside["text"].as_str().expect("rendered diagnostics");
    assert_eq!(
        text.lines().next(),
        Some("PARTIAL: Rust wasn't checked for errors (no project file (such as Cargo.toml) was found for them)."),
        "{text}"
    );
    assert!(
        text.lines().any(|line| line
            == "- Rust errors: 1 file; no project file (such as Cargo.toml) was found for them."),
        "{text}"
    );
}

#[test]
fn scoped_diagnostics_external_directory_without_workspace_marker_counts_unchecked_files() {
    let (_temp, root) = fixture_project();
    let (_external, external_root) = fixture_project();
    let files = [
        write_file(&external_root, "first.ts", "export const first = 1;\n"),
        write_file(&external_root, "second.ts", "export const second = 2;\n"),
    ];
    let ctx = configured_context(&root);
    let response = inspect_outside(
        &ctx,
        json!({
            "id": "inspect-outside-rootless-directory",
            "command": "inspect",
            "sections": ["diagnostics"],
            "scope": external_root,
            "topK": 20,
        }),
    );
    assert_eq!(response["success"], true, "{response:#}");
    assert_eq!(response["scope_files"], 2, "{response:#}");
    assert_eq!(response["complete"], false, "{response:#}");
    assert!(
        response["summary"]["diagnostics"]["errors"].is_null(),
        "{response:#}"
    );
    for file in files {
        let file = crate::helpers::canonicalize_like_product(&file);
        assert!(
            response["gaps"].as_array().unwrap().iter().any(|gap| {
                gap["kind"] == "uncovered_file"
                    && gap["file"] == diagnostic_path(&file)
                    && gap["reason"]
                        .as_str()
                        .is_some_and(|reason| reason.contains("outside_project_root_unverified"))
                    && gap["cause"]["reason"]
                        .as_str()
                        .is_some_and(|reason| reason.contains("no workspace root marker found"))
            }),
            "{response:#}"
        );
    }
}
