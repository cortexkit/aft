use super::*;

fn write_rust_workspace(outside: &Path) -> PathBuf {
    write_file(
        outside,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/side\"]\nresolver = \"2\"\n",
    );
    write_file(
        outside,
        "crates/side/Cargo.toml",
        "[package]\nname = \"side\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(outside, "crates/side/src/lib.rs", "pub fn side() {}\n")
}

#[test]
fn scoped_diagnostics_distinguishes_external_rust_workspace_from_missing_manifest() {
    let (_temp, root) = fixture_project();
    let outside = root.with_file_name("sibling-checkout");
    let file = write_rust_workspace(&outside);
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
        Some("PARTIAL: Rust wasn't checked for errors (outside this session's project folder; AFT runs the Rust checker only inside it)."),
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
fn scoped_diagnostics_starts_external_typescript_but_not_rust() {
    let (_temp, root) = fixture_project();
    let outside = root.with_file_name("sibling-checkout");
    let rust = write_rust_workspace(&outside);
    write_file(&outside, "tsconfig.json", "{\"include\":[\"*.ts\"]}\n");
    let typescript = write_file(&outside, "side.ts", "export const side = 1;\n");
    let ctx = configured_context(&root);
    configure_fake_scope_lsp(&ctx);

    let data = inspect_tool_call_outside(
        &ctx,
        json!({
            "id": "inspect-external-ts-and-rust",
            "command": "inspect",
            "sections": "diagnostics",
            "scope": [rust, typescript],
        }),
    );
    assert_eq!(data["success"], true, "{data:#}");
    assert_eq!(data["scope_files"], 2, "{data:#}");
    assert_eq!(
        ctx.lsp().active_server_keys(),
        vec![ServerKey {
            kind: ServerKind::TypeScript(None),
            root: crate::helpers::canonicalize_like_product(&outside),
        }],
        "{data:#}"
    );
}

#[test]
fn scoped_diagnostics_explains_external_python_workspace() {
    let (_temp, root) = fixture_project();
    let outside = root.with_file_name("sibling-checkout");
    write_file(&outside, "pyproject.toml", "[project]\nname = \"side\"\n");
    let python = write_file(&outside, "side.py", "side = 1\n");
    let ctx = configured_context(&root);
    let data = inspect_tool_call_outside(
        &ctx,
        json!({
            "id": "inspect-external-python",
            "command": "inspect",
            "sections": "diagnostics",
            "scope": python,
        }),
    );
    assert_eq!(data["inspect_terminal"], "partial", "{data:#}");
    let text = data["text"].as_str().expect("rendered diagnostics");
    assert_eq!(text.lines().next(), Some("PARTIAL: Python wasn't checked for errors (outside this session's project folder; AFT runs the Python checker only inside it)."), "{text}");
    assert!(
        text.contains("- Python errors: 1 file; outside this session's project folder."),
        "{text}"
    );
    assert!(!text.contains("no project file"), "{text}");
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
