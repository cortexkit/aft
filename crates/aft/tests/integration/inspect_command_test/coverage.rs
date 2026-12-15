use super::*;

#[test]
fn scoped_diagnostics_counts_checked_script_not_yet_in_checkout_view() {
    let (_temp, root) = fixture_project();
    write_file(&root, "package.json", "{}\n");
    write_file(&root, "README.md", "# Indexed before the script is added\n");
    let ctx = configured_context(&root);
    ctx.update_config(|config| {
        config.indexes.trigram = true;
        config.inspect.categories.todos = false;
        config.inspect.categories.dead_code = false;
    });
    aft_engine::test_bridge::display_data::surfaces::serve_text_index_for_test(&ctx);
    ctx.lsp()
        .override_binary(ServerKind::Bash, fake_server_path());
    ctx.lsp().set_extra_env("AFT_FAKE_LSP_PULL", "1");
    ctx.lsp().set_extra_env("AFT_FAKE_LSP_DISABLE_PUSH", "1");
    // The test context has no file watcher, so the checkout does not list the
    // new scripts yet. Explicit diagnostics still checks them on disk.
    for path in ["check.sh", ".cortexkit/scripts/check.sh"] {
        write_file(&root, path, "#!/bin/bash\nexit 0\n");
        let response = scoped_diagnostics_inspect(&ctx, "inspect-bash-scope", path);
        let text = response["text"].as_str().unwrap_or_default();
        assert!(
            text.lines()
                .any(|line| line == "Diagnostics: checked 1 of 1 scoped file"),
            "{response:#}"
        );
        assert_eq!(response["scope_files"], 1, "{text}");
        assert!(
            text.lines().any(|line| line == "scope: 1 root, 1 file"),
            "{text}"
        );
    }
}

#[test]
fn inspect_command_tier2_cold_direct_computes_before_deadline() {
    let (_temp_dir, root) = fixture_project();
    write_file(
        &root,
        "src/lib.ts",
        "export function used() { return 1; }\nexport function unused() { return 2; }\n",
    );
    let ctx = configured_context(&root);

    // No tier2_run call: an explicit inspect now waits for a direct Tier-2
    // reuse pass and returns the fresh result when the scan finishes before the
    // direct-inspect deadline.
    let response = inspect(
        &ctx,
        json!({
            "id": "inspect-tier2-cold",
            "command": "inspect",
        }),
    );

    assert_eq!(response["success"], true, "inspect failed: {response:#}");
    assert_summary_count(&response, "unused_exports", 2);
    assert_summary_count(&response, "duplicates", 0);
    assert_summary_count(&response, "cycles", 0);
}

#[test]
fn scoped_missing_project_check_is_partial_only_if_requested() {
    let (_temp, root) = fixture_project();
    write_file(&root, "README.md", "# Fixture\n");
    let ctx = configured_context(&root);
    ctx.update_config(|config| {
        // A non-code fixture has no language server, and this context has no
        // call-graph store for TODOs. Neither should set the terminal status.
        config.inspect.categories.diagnostics = false;
        config.inspect.categories.todos = false;
    });
    ctx.inspect_manager()
        .set_automatic_tier2_refresh_allowed(false);

    let requested = inspect_tool_call(
        &ctx,
        json!({"id": "scope-duplicates", "command": "inspect", "scope": "README.md", "sections": "duplicates"}),
    );
    assert_eq!(requested["inspect_terminal"], "partial", "{requested:#}");
    assert_eq!(requested["complete"], false, "{requested:#}");
    assert_eq!(requested["summary"]["duplicates"]["complete"], false);
    assert_eq!(requested["summary"]["duplicates"]["not_computed"], true);
    assert_eq!(requested["gaps"][0]["categories"], json!(["duplicates"]));
    let text = requested["text"].as_str().unwrap();
    assert!(text.starts_with("PARTIAL:"), "{text}");
    assert!(
        text.lines().any(|line| {
            line == "- Duplicates: not checked for this scope; run aft_inspect without scope."
        }),
        "{text}"
    );

    let summary = inspect_tool_call(
        &ctx,
        json!({"id": "scope-summary", "command": "inspect", "scope": "README.md"}),
    );
    assert_eq!(summary["inspect_terminal"], "fresh", "{summary:#}");
    assert_eq!(summary["complete"], true, "{summary:#}");
}

fn assert_graph_headlines(response: &Value, suffix: bool, nonzero: bool) {
    const NOTE: &str = " (JavaScript and TypeScript only)";
    assert_eq!(response["success"], true, "{response:#}");
    let text = response["text"].as_str().unwrap();
    assert_eq!(text.lines().next(), Some("FRESH"), "{text}");
    assert_eq!(response["complete"], true, "{response:#}");
    for (name, label) in [
        ("cycles", "Import cycles"),
        ("unused_exports", "Unused exports"),
    ] {
        let count = response["summary"][name]["count"].as_u64().unwrap();
        assert_eq!(count > 0, nonzero, "{text}");
        let prefix = format!("{label}: {count}");
        let line = text
            .lines()
            .find(|line| line.starts_with(&prefix))
            .unwrap_or_else(|| panic!("missing {prefix}: {text}"));
        assert_eq!(line.ends_with(NOTE), suffix, "{line}");
    }
}

#[test]
fn graph_count_coverage_for_rust_typescript_and_mixed_corpora() {
    for (rust, typescript) in [(true, false), (false, true), (true, true)] {
        let (_temp, root) = fixture_project();
        write_file(&root, "README.md", "# Fixture\n");
        write_file(&root, "data.json", "{}\n");
        if rust {
            write_file(&root, "src/lib.rs", "pub fn greeting() {}\n");
        }
        if typescript {
            write_file(
                &root,
                "src/a.ts",
                "import './b';\nexport const unused = 1;\n",
            );
            write_file(&root, "src/b.ts", "import './a';\n");
        }
        let ctx = configured_context(&root);
        ctx.update_config(|config| {
            config.inspect.categories.diagnostics = false;
            config.inspect.categories.dead_code = false;
            config.inspect.categories.todos = false;
        });
        let sections = json!(["cycles", "unused_exports"]);
        let project = inspect_warm_event_driven(
            &ctx,
            json!({"id": "graph-coverage", "command": "inspect", "sections": sections}),
        );
        assert_graph_headlines(&project, rust, typescript);

        if rust && typescript {
            let scoped = inspect_tool_call(
                &ctx,
                json!({
                    "id": "graph-coverage-scoped", "command": "inspect", "sections": sections,
                    "scope": ["src/a.ts", "src/b.ts"],
                }),
            );
            assert_graph_headlines(&scoped, false, true);
        }
    }
}
