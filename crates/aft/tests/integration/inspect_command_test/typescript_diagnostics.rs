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
#[test]
fn scoped_mjs_inspect_answers_with_managed_typescript() {
    use crate::helpers::{user_config, AftProcess};

    let Some(modules) = std::env::var_os("AFT_TEST_TS5_NODE_MODULES").map(PathBuf::from) else {
        eprintln!("SKIP scoped_mjs_inspect_answers_with_managed_typescript: AFT_TEST_TS5_NODE_MODULES not set");
        return;
    };
    const FILES: [&str; 3] = [
        "workers/catalog/scripts/registry-vault.mjs",
        "workers/catalog/test/registry-operator.node.mjs",
        "workers/catalog/test/set-defaults.node.mjs",
    ];
    let mut reports = Vec::new();
    for (config, check_js) in [
        (None, false),
        (Some("jsconfig.json"), false),
        (Some("jsconfig.json"), true),
        (Some("tsconfig.json"), false),
        (Some("tsconfig.json"), true),
    ] {
        let (_temp, root) = fixture_project();
        write_file(
            &root,
            "workers/catalog/package.json",
            r#"{"type":"module"}"#,
        );
        if let Some(config) = config {
            write_file(
                &root,
                &format!("workers/catalog/{config}"),
                &json!({"compilerOptions": {"allowJs": true, "checkJs": check_js}, "include": ["**/*.mjs"]}).to_string(),
            );
        }
        for file in FILES {
            write_file(
                &root,
                file,
                "/** @type {number} */\nexport const value = 'wrong';\n",
            );
        }

        let mut aft = AftProcess::spawn();
        seed_managed_typescript(aft.cache_dir(), &modules);
        let configured = aft.send(&json!({
            "id": "configure", "command": "configure", "harness": "opencode", "project_root": root,
            "config": user_config(json!({
                "indexes": {"trigram": false, "semantic": false, "callgraph": false},
                "lsp": {"auto_install": false, "disabled": ["biome", "oxlint"]},
                "inspect": {"diagnostics_timeout_ms": 15_000}
            }))
        }).to_string());
        assert_eq!(configured["success"], true, "{configured:#}");
        if configured["warnings_pending"] == true {
            aft.wait_for_configure_warnings_frame();
        }
        let response = aft.send(
            &json!({
                "id": "inspect-mjs", "command": "inspect", "scope": FILES, "sections": "diagnostics"
            })
            .to_string(),
        );
        eprintln!("config={config:?}, checkJs={check_js}: {response:#}");
        reports.push((config, check_js, response));
    }
    for (config, check_js, response) in reports {
        assert_eq!(
            response["complete"], true,
            "{config:?}, checkJs={check_js}: {response:#}"
        );
        assert_eq!(
            response["summary"]["diagnostics"]["coverage"]["authoritative"],
            FILES.len(),
            "{response:#}"
        );
        assert_eq!(
            response["summary"]["diagnostics"]["errors"],
            if check_js { FILES.len() } else { 0 },
            "{response:#}"
        );
    }
}
