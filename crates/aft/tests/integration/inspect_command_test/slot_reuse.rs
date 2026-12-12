use super::*;

#[test]
fn file_diagnostics_reclaims_idle_slot_only_without_another_request() {
    let (_temp, root, ctx) = two_languages_one_slot();
    let yaml = scoped_diagnostics_inspect(&ctx, "warm-yaml", "settings.yaml");
    assert_eq!(yaml["summary"]["diagnostics"]["errors"], 1, "{yaml:#}");
    let root = crate::helpers::canonicalize_like_product(&root);
    let yaml = ServerKey {
        kind: ServerKind::Yaml,
        root: root.clone(),
    };
    let bash = ServerKey {
        kind: ServerKind::Bash,
        root: root.clone(),
    };
    let diagnose_bash = || {
        aft::commands::lsp_diagnostics::handle_lsp_diagnostics(
            &request(
                json!({"id":"diagnose-bash", "command":"lsp_diagnostics", "file":root.join("setup.sh"), "wait_ms":2000}),
            ),
            &ctx,
        )
    };

    let other = ctx.lsp_diagnostics_activity();
    let refused = diagnose_bash();
    assert_eq!(refused.data["complete"], false, "{refused:?}");
    assert!(
        ctx.lsp().has_client(&yaml),
        "another request still uses the manager"
    );
    drop(other);

    let checked = diagnose_bash();
    assert_eq!(checked.data["complete"], true, "{checked:?}");
    assert!(ctx.lsp().has_client(&bash));
    assert!(!ctx.lsp().has_client(&yaml));
}

#[test]
fn explicit_fixture_file_scope_starts_its_rust_server_without_include_tests() {
    let (_temp, root) = fixture_project();
    let fixture = "tests/corpus/fixture";
    write_file(
        &root,
        &format!("{fixture}/Cargo.toml"),
        "[package]\nname = 'fixture'\nversion = '0.1.0'\n",
    );
    let file = format!("{fixture}/src/lib.rs");
    write_file(&root, &file, "pub fn f() {}\n");
    let ctx = configured_context_with_diagnostics_timeout(&root, 10_000);
    ctx.lsp()
        .override_binary(ServerKind::Rust, fake_server_path());

    let response = scoped_diagnostics_inspect(&ctx, "explicit-fixture-file", &file);
    let fixture_root = crate::helpers::canonicalize_like_product(&root.join(fixture));
    assert!(
        ctx.lsp().has_client(&ServerKey {
            kind: ServerKind::Rust,
            root: fixture_root
        }),
        "{response:#}"
    );
}

#[test]
fn include_tests_sweeps_fixture_documents_under_a_scoped_directory() {
    let (_temp, root) = fixture_project();
    fs::create_dir(root.join(".git")).unwrap();
    write_file(
        &root,
        "selected/fixtures/settings.yaml",
        "color: blue\nother: red\n",
    );
    let ctx = configured_context_with_diagnostics_timeout(&root, 10_000);
    ctx.lsp()
        .override_binary(ServerKind::Yaml, fake_server_path());

    let response = inspect_tool_call(
        &ctx,
        json!({
            "id":"scoped-fixture-documents", "command":"inspect", "sections":"diagnostics",
            "scope":"selected", "includeTests":true,
        }),
    );
    let results = &response["summary"]["diagnostics"];
    assert_eq!(results["coverage"]["authoritative"], 1, "{response:#}");
    assert_eq!(results["by_producer"]["yaml"]["errors"], 1, "{response:#}");
}

#[test]
fn server_capacity_inspect_is_partial_with_producer_and_file_gaps_then_retries() {
    let temp = tempfile::tempdir().unwrap();
    let root = crate::helpers::canonicalize_like_product(temp.path());
    write_file(&root, "tsconfig.json", "{}");
    write_file(&root, "broken.ts", "export const value = BROKEN;\n");
    let native = install_content_pull_native_typescript(&root);
    let ctx = configured_context(&root);
    configure_content_pull_typescript_lsp(&ctx, native);
    ctx.update_config(|config| config.lsp_max_servers = 0);
    let refused = scoped_diagnostics_inspect(&ctx, "capacity-refused", "broken.ts");
    assert_eq!(refused["complete"], false, "{refused:#}");
    assert_eq!(refused["inspect_terminal"], "partial", "{refused:#}");
    let gaps = refused["gaps"].as_array().unwrap();
    for code in ["failed_producer", "uncovered_file"] {
        assert!(
            gaps.iter()
                .any(|gap| gap["kind"] == code || gap["code"] == code),
            "missing {code}: {refused:#}"
        );
    }
    let busy = "All language-server slots are busy.";
    assert!(gaps.iter().any(|gap| gap.to_string().contains(busy)));
    assert!(!refused["text"].as_str().unwrap().lines().any(|line| {
        line.contains("too many language servers were busy") && line.contains("Retry")
    }));
    ctx.update_config(|config| config.lsp_max_servers = 1);
    let retried = crate::helpers::inspect_retrying_cold_deadline(|| {
        scoped_diagnostics_inspect(&ctx, "capacity-retry", "broken.ts")
    });
    assert_eq!(retried["complete"], true, "{retried:#}");
    let errors = &retried["summary"]["diagnostics"]["errors"];
    assert_eq!(errors, 1, "{retried:#}");
}

#[test]
fn head_inspect_keeps_results_across_lsp_slot_reuse() {
    let (_temp, root, ctx) = two_languages_one_slot();
    let response = inspect_tool_call(
        &ctx,
        json!({
            "id": "head-inspect-slot-reuse",
            "command": "inspect",
            "sections": "diagnostics",
            "scope": ["settings.yaml", "options.yml", "setup.sh"],
        }),
    );
    assert_eq!(response["inspect_terminal"], "fresh", "{response:#}");
    let results = &response["summary"]["diagnostics"];
    assert_eq!(results["coverage"]["authoritative"], 3, "{response:#}");
    assert_eq!(results["by_producer"]["yaml"]["errors"], 2, "{response:#}");
    assert_eq!(results["by_producer"]["bash"]["errors"], 1, "{response:#}");
    assert_eq!(results["errors"], 3, "{response:#}");
    assert_yaml_was_replaced_by_bash(&ctx, &root, "head-inspect-slot-reuse");
}

#[test]
fn whole_project_head_inspect_checks_more_languages_than_the_slot_limit() {
    let (_temp, root, ctx) = two_languages_one_slot();
    let response = inspect_tool_call(
        &ctx,
        json!({"id":"whole-project-slot-reuse", "command":"inspect", "sections":"diagnostics"}),
    );
    let results = &response["summary"]["diagnostics"];
    assert_eq!(results["by_producer"]["yaml"]["errors"], 0, "{response:#}");
    assert_eq!(results["by_producer"]["bash"]["errors"], 0, "{response:#}");
    assert_eq!(results["errors"], 0, "{response:#}");
    assert_yaml_was_replaced_by_bash(&ctx, &root, "whole-project-slot-reuse");
}

fn two_languages_one_slot() -> (tempfile::TempDir, PathBuf, AppContext) {
    let (temp, root) = fixture_project();
    fs::create_dir(root.join(".git")).unwrap();
    write_file(&root, "settings.yaml", "color: blue\nother: red\n");
    write_file(&root, "options.yml", "color: green\nother: blue\n");
    write_file(&root, "setup.sh", "#!/bin/bash\necho hello\n");
    let ctx = configured_context_with_diagnostics_timeout(&root, 10_000);
    ctx.update_config(|config| config.lsp_max_servers = 1);
    {
        let mut lsp = ctx.lsp();
        for kind in [ServerKind::Bash, ServerKind::Yaml] {
            lsp.override_binary(kind, fake_server_path());
        }
    }
    (temp, root, ctx)
}

fn assert_yaml_was_replaced_by_bash(ctx: &AppContext, root: &Path, id: &str) {
    let phases = inspect_phase_log_for_request(id).unwrap();
    let started: Vec<_> = phases
        .records
        .iter()
        .filter(|record| record.entry.id.as_str() == "lsp_start" && record.terminal_error.is_none())
        .map(|record| record.entry.producer.as_deref().unwrap())
        .collect();
    assert_eq!(
        started,
        ["yaml", "bash"],
        "largest producer should start first"
    );
    let root = crate::helpers::canonicalize_like_product(root);
    let lsp = ctx.lsp();
    assert_eq!(lsp.server_count(), 1);
    assert!(!lsp.has_client(&ServerKey {
        kind: ServerKind::Yaml,
        root: root.clone()
    }));
    assert!(lsp.has_client(&ServerKey {
        kind: ServerKind::Bash,
        root
    }));
}
