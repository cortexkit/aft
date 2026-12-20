use super::*;
use crate::inspect::test_support::DiagnosticsFixture;
use crate::lsp::manager::{expected_server_keys_for_file, settled_lsp};
use crate::parser::SymbolCache;
use std::io::Write;
use std::os::unix::fs::symlink;
use std::sync::RwLock;

#[test]
fn scoped_typescript_refreshes_after_install_and_type_generation() {
    let Some(modules) = std::env::var_os("AFT_TEST_TS5_NODE_MODULES").map(PathBuf::from) else {
        assert!(
            std::env::var_os("AFT_TEST_REQUIRE_TS5").is_none(),
            "AFT_TEST_REQUIRE_TS5 is set but AFT_TEST_TS5_NODE_MODULES is missing; run scripts/install-typescript-test-servers.sh"
        );
        let _ = writeln!(
            std::io::stderr().lock(),
            "SKIP scoped_typescript_refreshes_after_install_and_type_generation: pinned ts5/node_modules not configured"
        );
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let project = root.join("workers/ops");
    let scopes = root.join("node_modules/@workspace");
    let dependency = root.join("packages/access-auth");
    for dir in [project.join("src"), scopes.clone(), dependency.clone()] {
        std::fs::create_dir_all(dir).unwrap();
    }
    symlink(
        modules.join("typescript"),
        root.join("node_modules/typescript"),
    )
    .unwrap();
    std::fs::write(root.join("package.json"), r#"{"private":true}"#).unwrap();
    std::fs::write(root.join(".gitignore"), "worker-configuration.d.ts\n").unwrap();
    std::fs::write(
        dependency.join("package.json"),
        r#"{"name":"@workspace/access-auth","types":"index.d.ts"}"#,
    )
    .unwrap();
    std::fs::write(
        dependency.join("index.d.ts"),
        "export declare const auth: string;\n",
    )
    .unwrap();
    // Keep tsserver's asynchronous watches from racing the second inspect.
    // The test represents input changes neither watcher delivered.
    std::fs::write(
        project.join("tsconfig.json"),
        r#"{
            "compilerOptions":{"target":"ES2022","lib":["ES2022"],"moduleResolution":"node10"},
            "include":["src/*.ts","*.d.ts"],
            "watchOptions":{"excludeDirectories":["**"],"excludeFiles":["**/*.d.ts"]}
        }"#,
    )
    .unwrap();
    let file = project.join("src/index.ts");
    std::fs::write(
        &file,
        "import { auth } from '@workspace/access-auth';\nexport const header = (req: Request) => req.check(auth);\n",
    )
    .unwrap();

    let mut config = Config {
        project_root: Some(root.clone()),
        ..Config::default()
    };
    config
        .disabled_lsp
        .extend(["biome".into(), "oxlint".into()]);
    let key = expected_server_keys_for_file(&file, &config)
        .into_iter()
        .find(|key| matches!(key.kind, ServerKind::TypeScript(_)))
        .unwrap();
    let ctx = DiagnosticsFixture::default();
    ctx.lsp().override_binary(
        key.kind.clone(),
        modules.join(".bin/typescript-language-server"),
    );
    // A prior tool opened the document, so inspect can reuse the warm project.
    let opened = settled_lsp(&mut ctx.lsp(), |lsp| lsp.ensure_file_open(&file, &config)).unwrap();
    assert!(opened.server_keys.contains(&key), "{opened:?}");

    let snapshot = InspectSnapshot::new(
        root.clone(),
        root.join(".aft"),
        Arc::new(config),
        Arc::new(RwLock::new(SymbolCache::new())),
    );
    let scope = JobScope::from_roots(root.clone(), vec![file.clone()]);
    let inspect = || {
        run_diagnostics_category(
            &ctx,
            &snapshot,
            &scope,
            true,
            None,
            false,
            &[],
            &[],
            std::slice::from_ref(&key),
            &[],
            Some(Instant::now() + Duration::from_secs(15)),
            Vec::new(),
            true,
        )
        .payload()
        .expect("scoped diagnostics should return a payload")
        .clone()
    };
    let before = inspect();
    assert_eq!(before["coverage"]["authoritative"], 1, "{before:#}");
    assert_eq!(before["errors"], 2, "{before:#}");
    assert!(
        before.to_string().contains("Cannot find module"),
        "{before:#}"
    );
    assert!(
        before.to_string().contains("Cannot find name 'Request'"),
        "{before:#}"
    );

    symlink(dependency, scopes.join("access-auth")).unwrap();
    std::fs::write(
        project.join("worker-configuration.d.ts"),
        "interface Request { check(auth: string): string; }\n",
    )
    .unwrap();
    let after = inspect();
    assert_eq!(after["coverage"]["authoritative"], 1, "{after:#}");
    assert_eq!(
        after["errors"], 0,
        "stale TypeScript diagnostics: {after:#}"
    );

    let reread_epoch = ctx.lsp().typescript_refresh_epoch_for_test(&key).unwrap();
    assert_eq!(inspect()["errors"], 0);
    assert_eq!(
        ctx.lsp().typescript_refresh_epoch_for_test(&key),
        Some(reread_epoch),
        "unchanged inputs must not trigger another project reload"
    );
}
