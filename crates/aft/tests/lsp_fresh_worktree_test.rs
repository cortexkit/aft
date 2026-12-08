use aft::config::Config;
use aft::context::{App, AppContext};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn git(root: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn certify_typescript(ctx: &AppContext, file: &Path) -> Value {
    let request = serde_json::from_value(json!({
        "id": "certify-worktree", "command": "inspect", "scope": file,
        "sections": ["diagnostics"],
    }))
    .unwrap();
    let response = serde_json::to_value(aft::commands::inspect::handle_inspect_tool_call(
        &request, ctx,
    ))
    .unwrap();
    assert_eq!(response["success"], true, "{response:#}");
    assert_eq!(
        response["summary"]["diagnostics"]["coverage"]["authoritative"], 1,
        "request-scoped certification must cover the file: {response:#}"
    );
    assert!(
        response["gaps"]
            .as_array()
            .into_iter()
            .flatten()
            .all(|gap| gap["kind"] != "uncovered_file"),
        "the TypeScript file must have no certification gap: {response:#}"
    );
    response
}

fn seed_typescript_cache(cache: &Path, bin: &Path) -> [PathBuf; 2] {
    let modules = bin.parent().expect("npm .bin has no node_modules parent");
    [
        ("typescript", "tsserver"),
        ("typescript-language-server", "typescript-language-server"),
    ]
    .map(|(package, tool)| {
        let package_dir = cache.join("lsp-packages").join(package);
        let destination = package_dir.join("node_modules/.bin");
        std::fs::create_dir_all(&destination).unwrap();
        let name = if cfg!(windows) {
            format!("{tool}.cmd")
        } else {
            tool.into()
        };
        let target = destination.join(&name);
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(bin.join(&name).canonicalize().unwrap(), &target).unwrap();
            symlink(
                modules.join(package).canonicalize().unwrap(),
                destination.parent().unwrap().join(package),
            )
            .unwrap();
        }
        #[cfg(windows)]
        {
            // npm's cmd shim expects packages one level above .bin.
            fn copy_tree(source: &Path, target: &Path) {
                std::fs::create_dir_all(target).unwrap();
                for entry in std::fs::read_dir(source).unwrap() {
                    let entry = entry.unwrap();
                    let path = target.join(entry.file_name());
                    if entry.path().is_dir() {
                        copy_tree(&entry.path(), &path);
                    } else {
                        std::fs::copy(entry.path(), path).unwrap();
                    }
                }
            }
            std::fs::copy(bin.join(&name), &target).unwrap();
            for entry in std::fs::read_dir(modules).unwrap() {
                let entry = entry.unwrap();
                if entry.file_name() != ".bin" && entry.path().is_dir() {
                    copy_tree(
                        &entry.path(),
                        &destination.parent().unwrap().join(entry.file_name()),
                    );
                }
            }
        }
        let manifest: Value = serde_json::from_slice(
            &std::fs::read(modules.join(package).join("package.json")).unwrap(),
        )
        .unwrap();
        crate::test_helpers::lsp_cache::record_npm_install(
            &package_dir,
            &target,
            manifest["version"].as_str().unwrap(),
        );
        destination
    })
}

#[test]
fn fresh_git_worktree_produces_typescript_diagnostics_without_installing() {
    // Opt into real-server coverage with an externally installed npm bin directory.
    // Normal test runs still exercise SDK selection without network or Node.
    let Some(bin) = std::env::var_os("AFT_TEST_LSP_BIN_DIR").map(PathBuf::from) else {
        eprintln!("SKIP fresh_git_worktree_produces_typescript_diagnostics_without_installing: AFT_TEST_LSP_BIN_DIR not set (requires typescript-language-server and typescript)");
        return;
    };
    if !Command::new("node")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        eprintln!("SKIP fresh_git_worktree_produces_typescript_diagnostics_without_installing: node unavailable");
        return;
    }
    crate::test_helpers::disable_in_process_file_watcher();
    let temp = tempfile::tempdir().unwrap();
    let main = temp.path().join("main");
    let fresh = temp.path().join("fresh");
    std::fs::create_dir(&main).unwrap();
    git(&main, &["init", "-q"]);
    std::fs::write(
        main.join("package.json"),
        r#"{"devDependencies":{"typescript":"5.9.3","@biomejs/biome":"2.2.4"}}"#,
    )
    .unwrap();
    std::fs::write(main.join("tsconfig.json"), "{}").unwrap();
    std::fs::write(main.join("index.ts"), "const value: number = 'wrong';\n").unwrap();
    git(&main, &["add", "."]);
    git(
        &main,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-qm",
            "fixture",
        ],
    );
    git(&main, &["worktree", "add", "-q", fresh.to_str().unwrap()]);
    let fresh = fresh.canonicalize().unwrap();
    let file = fresh.join("index.ts");
    let mut before: Vec<_> = std::fs::read_dir(&fresh)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    let storage = temp.path().join("storage");
    let cache = temp.path().join("cache");
    let expected_folders = seed_typescript_cache(&cache, &bin);
    aft_base::platform_tls::install_default_provider();
    let app = Arc::new(
        App::new_with_lsp_installer_for_test(aft_engine::LspInstallerInputs {
            // The disable hook leaves the client unused; only cache validation runs.
            client: Default::default(),
            registry: "https://npm-fixture.invalid".parse().unwrap(),
            npm_candidates: Vec::new(),
            cache_root: cache,
            github_token: None,
            lease_window: Duration::from_secs(60),
            clock: Arc::new(|| std::time::SystemTime::now().into()),
        })
        .unwrap(),
    );
    let ctx = AppContext::from_app(
        Arc::clone(&app),
        Config {
            storage_dir: Some(storage.clone()),
            ..Config::default()
        },
    )
    .with_test_checkpoint_store();
    let configure = serde_json::from_value(json!({
        "id": "configure-worktree", "command": "configure", "harness": "opencode",
        "project_root": fresh, "storage_dir": storage,
        "config": crate::test_helpers::user_config(json!({
            "indexes": {"trigram": false, "semantic": false, "callgraph": false},
            "lsp": {"auto_install": false, "disabled": ["biome", "oxlint"]},
        })),
    }))
    .unwrap();
    let configured =
        serde_json::to_value(aft::commands::configure::handle_configure(&configure, &ctx)).unwrap();
    assert_eq!(configured["success"], true, "{configured:#}");
    let state = app.installer_state();
    let deadline = Instant::now() + Duration::from_secs(10);
    while state.snapshot().folders != expected_folders {
        assert!(
            Instant::now() < deadline,
            "cache was not published: {:?}",
            state.snapshot().folders
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    ctx.update_config(|config| config.inspect.diagnostics_timeout_ms = 15_000);
    let config = ctx.config().clone();

    // typescript-language-server pushes omit document versions. Scoped inspect
    // instead certifies sync replies against the open version, as production does.
    std::fs::write(&file, "const value: number = 1;\n").unwrap();
    ctx.lsp()
        .notify_file_changed_versioned(&file, "const value: number = 1;\n", &config)
        .unwrap();
    let before_edit = certify_typescript(&ctx, &file);
    assert_eq!(
        before_edit["summary"]["diagnostics"]["errors"], 0,
        "{before_edit:#}"
    );
    let previous_versions = ctx.lsp().snapshot_pre_edit_state(&file);
    assert_eq!(previous_versions.len(), 1);

    // Restore the committed error as a new edit, so a cached clean certificate
    // cannot satisfy the assertion about the current document.
    let content = "const value: number = 'wrong';\n";
    std::fs::write(&file, content).unwrap();
    let expected_versions = ctx
        .lsp()
        .notify_file_changed_versioned(&file, content, &config)
        .unwrap();
    assert!(
        !expected_versions.is_empty(),
        "TypeScript server should match the file"
    );
    for (key, version) in &expected_versions {
        assert!(Some(*version) > previous_versions[key].document_version_at_capture);
    }
    let response = certify_typescript(&ctx, &file);
    assert_eq!(
        response["summary"]["diagnostics"]["errors"], 1,
        "{response:#}"
    );
    let current_versions = ctx.lsp().snapshot_pre_edit_state(&file);
    for (key, version) in &expected_versions {
        assert_eq!(
            current_versions[key].document_version_at_capture,
            Some(*version)
        );
    }
    let diagnostics = response["details"]["diagnostics"].as_array().unwrap();
    assert!(
        diagnostics.iter().any(|d| d["message"]
            .as_str()
            .is_some_and(|message| message.contains("not assignable to type 'number'"))),
        "expected TS2322 certified after the edit, got {response:#}"
    );
    let notes = ctx.lsp().runtime_notes();
    assert!(
        notes
            .iter()
            .any(|n| n.contains("AFT cache fallback; not the project's pinned TypeScript")),
        "{notes:?}"
    );
    ctx.lsp().shutdown_all();
    let mut after: Vec<_> = std::fs::read_dir(&fresh)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    before.sort();
    after.sort();
    assert_eq!(before, after);
    assert!(!fresh.join("node_modules").exists());
    let status = Command::new("git")
        .current_dir(&fresh)
        .args(["status", "--porcelain", "--untracked-files=all"])
        .output()
        .unwrap();
    assert!(status.status.success());
    assert!(
        status.stdout.is_empty(),
        "worktree modified: {}",
        String::from_utf8_lossy(&status.stdout)
    );
}
