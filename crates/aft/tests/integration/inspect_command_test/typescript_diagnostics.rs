use super::*;

#[test]
fn scoped_typescript_sync_clean_file_is_authoritative() {
    let (_temp, root, file) = external_typescript_fixture();
    std::fs::write(file, "export const clean: number = 1;\n").unwrap();
    let ctx = configured_context(&root);
    configure_fake_rust_and_typescript_lsp(&ctx);
    ctx.lsp()
        .set_extra_env("AFT_FAKE_LSP_TYPESCRIPT_SYNC", "clean");

    let response = crate::helpers::inspect_retrying_cold_deadline(|| {
        scoped_diagnostics_inspect(&ctx, "ts-sync-clean", "broken.ts")
    });
    assert_eq!(
        response["summary"]["diagnostics"]["errors"], 0,
        "{response:#}"
    );
    assert_eq!(
        response["summary"]["diagnostics"]["coverage"]["authoritative"], 1,
        "{response:#}"
    );
    assert!(uncovered_files(&response).is_empty(), "{response:#}");
}

#[cfg(unix)]
fn seed_managed_typescript(cache: &Path, modules: &Path) {
    use crate::test_helpers::lsp_cache::record_npm_install;
    use std::os::unix::fs::symlink;

    for (package, bin) in [
        ("typescript", "tsserver"),
        ("typescript-language-server", "typescript-language-server"),
    ] {
        let cached = cache.join("lsp-packages").join(package);
        let cached_modules = cached.join("node_modules");
        fs::create_dir_all(cached_modules.join(".bin")).unwrap();
        let installed = modules.join(package).canonicalize().unwrap();
        let binary = cached_modules.join(".bin").join(bin);
        symlink(
            modules.join(".bin").join(bin).canonicalize().unwrap(),
            &binary,
        )
        .unwrap();
        symlink(&installed, cached_modules.join(package)).unwrap();
        let manifest: Value =
            serde_json::from_slice(&fs::read(installed.join("package.json")).unwrap()).unwrap();
        record_npm_install(&cached, &binary, manifest["version"].as_str().unwrap());
    }
}

#[cfg(unix)]
const MODULES: [&str; 3] = [
    "workers/catalog/scripts/registry-vault.mjs",
    "workers/catalog/test/registry-operator.node.mjs",
    "workers/catalog/test/set-defaults.node.mjs",
];

#[cfg(unix)]
const WRONG_TYPE: &str = "/** @type {number} */\nexport const value = 'wrong';\n";

#[cfg(unix)]
fn managed_ts5_modules() -> Option<PathBuf> {
    let modules = std::env::var_os("AFT_TEST_TS5_NODE_MODULES").map(PathBuf::from);
    if modules.is_none() {
        eprintln!("SKIP real TypeScript diagnostics: AFT_TEST_TS5_NODE_MODULES not set");
    }
    modules
}

#[cfg(unix)]
fn configure_managed_typescript(aft: &mut crate::helpers::AftProcess, modules: &Path, root: &Path) {
    use crate::helpers::user_config;

    seed_managed_typescript(aft.cache_dir(), modules);
    let configured = aft.send(
        &json!({
            "id": "configure", "command": "configure", "harness": "opencode", "project_root": root,
            "config": user_config(json!({
                "indexes": {"trigram": false, "semantic": false, "callgraph": false},
                "lsp": {"auto_install": false, "disabled": ["biome", "oxlint"]},
                "inspect": {"diagnostics_timeout_ms": 15_000}
            }))
        })
        .to_string(),
    );
    assert_eq!(configured["success"], true, "{configured:#}");
    if configured["warnings_pending"] == true {
        aft.wait_for_configure_warnings_frame();
    }
}

#[cfg(unix)]
fn inspect_managed_typescript(
    aft: &mut crate::helpers::AftProcess,
    scope: impl serde::Serialize,
) -> Value {
    let response = aft.send(
        &json!({
            "id": "inspect-typescript", "command": "inspect", "scope": scope, "sections": "diagnostics"
        })
        .to_string(),
    );
    assert_eq!(response["success"], true, "{response:#}");
    response
}

#[cfg(unix)]
fn inspect_with_managed_typescript(
    modules: &Path,
    root: &Path,
    temp_root: &Path,
    scope: impl serde::Serialize,
) -> Value {
    let mut aft = crate::helpers::AftProcess::spawn_with_env(&[("TMPDIR", temp_root.as_os_str())]);
    configure_managed_typescript(&mut aft, modules, root);
    first_managed_typescript_answer(&mut aft, scope)
}

/// A loaded machine can be too slow for the server's first answers. The reply
/// then asks for another try, so give it one.
#[cfg(unix)]
fn first_managed_typescript_answer(
    aft: &mut crate::helpers::AftProcess,
    scope: impl serde::Serialize,
) -> Value {
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let response = inspect_managed_typescript(aft, &scope);
        if !response.to_string().contains("typescript_sync_timeout") || Instant::now() >= deadline {
            return response;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[cfg(unix)]
#[test]
fn scoped_typescript_inspect_sees_external_declaration_creation() {
    let Some(modules) = managed_ts5_modules() else {
        return;
    };
    let mut failures = Vec::new();
    for declarations in [1, 15_000] {
        let (temp, root) = fixture_project();
        write_file(
            &root,
            "tsconfig.json",
            r#"{"include":["src/**/*.ts","types/*.d.ts"]}"#,
        );
        write_file(
            &root,
            "src/a.ts",
            "export const value = GENERATED_GLOBAL;\n",
        );
        fs::create_dir(root.join("types")).unwrap();
        let mut aft = crate::helpers::AftProcess::spawn_with_real_watcher_env(&[(
            "TMPDIR",
            temp.path().as_os_str(),
        )]);
        configure_managed_typescript(&mut aft, &modules, &root);

        let before = first_managed_typescript_answer(&mut aft, "src/a.ts");
        assert_managed_typescript(&before);
        assert_eq!(before["complete"], true, "{before:#}");
        assert_eq!(before["summary"]["diagnostics"]["errors"], 1, "{before:#}");
        assert!(
            before["text"]
                .as_str()
                .unwrap()
                .contains("Cannot find name 'GENERATED_GLOBAL'"),
            "{before:#}"
        );

        let mut generated = String::from("declare const GENERATED_GLOBAL: string;\n");
        for i in 1..declarations {
            use std::fmt::Write as _;
            writeln!(generated, "declare const OTHER_GLOBAL_{i}: number;").unwrap();
        }
        fs::write(root.join("types/env.d.ts"), generated).unwrap();

        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let after = inspect_managed_typescript(&mut aft, "src/a.ts");
            if after["complete"] == true {
                let diagnostics = &after["summary"]["diagnostics"];
                if diagnostics["errors"] != 0 || diagnostics["coverage"]["authoritative"] != 1 {
                    failures.push(format!(
                        "{declarations} declaration(s): FRESH without an authoritative clean report: {after:#}"
                    ));
                }
                break;
            }
            assert!(
                Instant::now() < deadline,
                "{declarations} declaration(s): never FRESH: {after:#}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[cfg(unix)]
fn write_catalog(root: &Path) {
    write_file(root, "workers/catalog/package.json", r#"{"type":"module"}"#);
    for file in MODULES {
        write_file(root, file, WRONG_TYPE);
    }
}

#[cfg(unix)]
fn assert_managed_typescript(response: &Value) {
    assert!(
        response["lsp_runtime_notes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .any(|note| note.contains("AFT cache fallback")),
        "expected the managed TypeScript SDK: {response:#}"
    );
}

#[cfg(unix)]
fn assert_module_coverage(response: &Value, errors: usize) {
    assert_managed_typescript(response);
    assert_eq!(response["complete"], true, "{response:#}");
    assert_eq!(
        response["summary"]["diagnostics"]["coverage"]["authoritative"],
        MODULES.len(),
        "{response:#}"
    );
    assert_eq!(
        response["summary"]["diagnostics"]["errors"], errors,
        "{response:#}"
    );
}

#[cfg(unix)]
#[test]
fn scoped_mjs_inspect_answers_with_managed_typescript() {
    let Some(modules) = managed_ts5_modules() else {
        return;
    };
    for (config, check_js) in [
        (None, false),
        (Some("jsconfig.json"), false),
        (Some("jsconfig.json"), true),
        (Some("tsconfig.json"), false),
        (Some("tsconfig.json"), true),
    ] {
        let (temp, root) = fixture_project();
        write_catalog(&root);
        if let Some(config) = config {
            write_file(
                &root,
                &format!("workers/catalog/{config}"),
                &json!({"compilerOptions": {"allowJs": true, "checkJs": check_js}, "include": ["**/*.mjs"]}).to_string(),
            );
        }
        let response = inspect_with_managed_typescript(&modules, &root, temp.path(), MODULES);
        eprintln!("config={config:?}, checkJs={check_js}");
        assert_module_coverage(&response, if check_js { MODULES.len() } else { 0 });
    }
}

#[cfg(unix)]
#[test]
fn scoped_mjs_inspect_uses_package_jsconfig_before_root_tsconfig() {
    let Some(modules) = managed_ts5_modules() else {
        return;
    };
    let (temp, root) = fixture_project();
    write_catalog(&root);
    write_file(&root, "tsconfig.json", r#"{"include":["src/**/*.ts"]}"#);
    write_file(&root, "src/index.ts", "export const value = 1;\n");
    write_file(
        &root,
        "workers/catalog/jsconfig.json",
        r#"{"compilerOptions":{"checkJs":true},"include":["**/*.mjs"]}"#,
    );
    let response = inspect_with_managed_typescript(&modules, &root, temp.path(), MODULES);
    assert_module_coverage(&response, MODULES.len());
}

#[cfg(unix)]
#[test]
fn scoped_mjs_inspect_does_not_use_tsconfig_above_external_workspace() {
    let Some(modules) = managed_ts5_modules() else {
        return;
    };
    let (temp, root) = fixture_project();
    let external = temp.path().join("side-checkout");
    write_catalog(&external);
    write_file(
        temp.path(),
        "tsconfig.json",
        r#"{"include":["src/**/*.ts"]}"#,
    );
    write_file(temp.path(), "src/index.ts", "export const value = 1;\n");
    write_file(
        &external,
        MODULES[1],
        &format!("// @ts-check\n{WRONG_TYPE}"),
    );
    let response = inspect_with_managed_typescript(
        &modules,
        &root,
        temp.path(),
        MODULES.map(|file| external.join(file)),
    );
    assert_module_coverage(&response, 1);
}

#[cfg(unix)]
#[test]
fn scoped_mjs_inspect_names_its_own_workspace_config_exclusion() {
    let Some(modules) = managed_ts5_modules() else {
        return;
    };
    let (temp, root) = fixture_project();
    let external = temp.path().join("side-checkout");
    write_catalog(&external);
    write_file(
        &external,
        "workers/catalog/jsconfig.json",
        r#"{"include":["scripts"]}"#,
    );
    let response =
        inspect_with_managed_typescript(&modules, &root, temp.path(), external.join(MODULES[1]));
    assert_eq!(response["complete"], false, "{response:#}");
    assert_eq!(
        response["text"]
            .as_str()
            .and_then(|text| text.lines().next()),
        Some("PARTIAL: Files weren't checked for errors (their tsconfig excludes them)."),
        "{response:#}"
    );
    assert!(
        !response["text"].as_str().unwrap().contains("Retry"),
        "{response:#}"
    );
    assert!(
        !response["partial_reason"]
            .as_str()
            .unwrap()
            .contains("retry"),
        "{response:#}"
    );
}
