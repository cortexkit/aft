use std::path::PathBuf;

use serde_json::json;
use tempfile::tempdir;

use super::helpers::{
    canonicalize_like_product, link_cached_path, user_config, warm_executable, AftProcess,
};

fn empty_path() -> std::ffi::OsString {
    std::ffi::OsString::new()
}

fn fake_server_path() -> PathBuf {
    crate::test_helpers::fake_lsp::fake_server_binary()
}

#[cfg(debug_assertions)]
#[test]
fn lsp_inspect_waits_for_initial_managed_cache_validation() {
    use crate::test_helpers::lsp_cache::record_npm_install;
    use std::{
        ffi::OsStr,
        fs, thread,
        time::{Duration, Instant},
    };

    for release_validation in [true, false] {
        let project = tempdir().unwrap();
        let file = project.path().join("main.py");
        fs::write(&file, "print(1)\n").unwrap();
        fs::write(project.path().join("pyproject.toml"), "").unwrap();
        let barrier = tempdir().unwrap();
        let signal = barrier.path().join("validating");
        let release = barrier.path().join("release");
        let mut aft = AftProcess::spawn_with_env(&[
            ("PATH", OsStr::new("")),
            (
                "AFT_TEST_LSP_CACHE_VALIDATION_DELAY_MS",
                OsStr::new("90000"),
            ),
            ("AFT_TEST_LSP_CACHE_VALIDATION_SIGNAL", signal.as_os_str()),
            ("AFT_TEST_LSP_CACHE_VALIDATION_RELEASE", release.as_os_str()),
        ]);
        let _release_on_drop = super::helpers::ReleaseOnDrop::new(&release);
        let pkg = aft.cache_dir().join("lsp-packages/pyright");
        let binary = pkg.join("node_modules/.bin").join(format!(
            "pyright-langserver{}",
            std::env::consts::EXE_SUFFIX
        ));
        fs::create_dir_all(binary.parent().unwrap()).unwrap();
        fs::copy(fake_server_path(), &binary).unwrap();
        record_npm_install(&pkg, &binary, "1.1.400");

        let configure = aft.configure(project.path());
        assert_eq!(configure["success"], true, "{configure:#}");
        let deadline = Instant::now() + Duration::from_secs(15);
        while !signal.exists() {
            assert!(Instant::now() < deadline, "cache validation did not pause");
            thread::sleep(Duration::from_millis(10));
        }

        let request = json!({"id": "inspect-cache", "command": "lsp_inspect", "file": file});
        let response = if release_validation {
            aft.send_silent(&request.to_string());
            let deadline = Instant::now() + Duration::from_millis(500);
            while let Some(frame) =
                aft.try_read_next_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                assert_ne!(
                    frame["id"], "inspect-cache",
                    "inspection returned before validation: {frame:#}"
                );
                if Instant::now() >= deadline {
                    break;
                }
            }
            fs::write(&release, "release").unwrap();
            loop {
                let frame = aft.read_next();
                if frame["id"] == "inspect-cache" {
                    break frame;
                }
            }
        } else {
            aft.send_with_timeout(&request.to_string(), Duration::from_secs(20))
        };
        assert_eq!(response["success"], true, "{response:#}");
        let timed_out = response["diagnostics_gaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|gap| gap["reason"] == "cache_validation_timeout");
        assert_eq!(timed_out, !release_validation, "{response:#}");
        assert_eq!(
            response["matching_servers"][0]["binary_source"],
            if release_validation {
                "managed_install"
            } else {
                "not_found"
            },
            "{response:#}"
        );
        fs::write(&release, "release").unwrap();
        assert!(aft.shutdown().success());
    }
}

#[test]
fn lsp_inspect_reports_no_matching_servers() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("example.foo");
    std::fs::write(&file, "content\n").unwrap();

    let mut aft = AftProcess::spawn();
    let configure = aft.configure(dir.path());
    assert_eq!(
        configure["success"], true,
        "configure failed: {configure:?}"
    );

    let resp = aft.send(
        &json!({
            "id": "inspect-none",
            "command": "lsp_inspect",
            "file": file,
        })
        .to_string(),
    );

    assert_eq!(resp["success"], true, "inspect failed: {resp:?}");
    assert_eq!(resp["extension"], "foo");
    assert_eq!(resp["matching_servers"].as_array().unwrap().len(), 0);
    assert_eq!(resp["diagnostics_count"], 0);

    let shutdown = aft.shutdown();
    assert!(shutdown.success());
}

#[test]
fn lsp_inspect_reports_missing_pyright_binary() {
    let dir = tempdir().unwrap();
    let package_dir = dir.path().join("python");
    std::fs::create_dir_all(&package_dir).unwrap();
    std::fs::write(package_dir.join("requirements.txt"), "requests\n").unwrap();
    let file = package_dir.join("__init__.py");
    std::fs::write(&file, "foo\n").unwrap();

    let path = empty_path();
    let mut aft = AftProcess::spawn_with_env(&[("PATH", path.as_os_str())]);
    let configure = aft.configure(dir.path());
    assert_eq!(
        configure["success"], true,
        "configure failed: {configure:?}"
    );

    let resp = aft.send(
        &json!({
            "id": "inspect-missing-pyright",
            "command": "lsp_inspect",
            "file": file,
        })
        .to_string(),
    );

    assert_eq!(resp["success"], true, "inspect failed: {resp:?}");
    let servers = resp["matching_servers"].as_array().unwrap();
    assert_eq!(servers.len(), 1, "response: {resp:?}");
    assert_eq!(servers[0]["id"], "python");
    assert_eq!(servers[0]["binary_name"], "pyright-langserver");
    assert_eq!(servers[0]["binary_path"], serde_json::Value::Null);
    assert_eq!(servers[0]["binary_source"], "not_found");
    // Workspace roots are reported in the product's normalized form
    // (verbatim-stripped); bare canonicalize is verbatim on Windows.
    let canonical_package_dir = crate::helpers::canonicalize_like_product(&package_dir);
    assert_eq!(
        servers[0]["workspace_root"],
        canonical_package_dir.display().to_string()
    );
    assert_eq!(servers[0]["spawn_status"], "binary_not_installed");

    let shutdown = aft.shutdown();
    assert!(shutdown.success());
}

#[test]
fn lsp_inspect_slang_server_missing_means_systemverilog_was_not_checked() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("top.sv");
    std::fs::write(&file, "module top; endmodule\n").unwrap();
    let path = empty_path();
    let mut aft = AftProcess::spawn_with_env(&[("PATH", path.as_os_str())]);
    let config = aft.configure(dir.path());
    assert_eq!(config["success"], true, "{config:#}");

    let lsp =
        aft.send(&json!({"id":"missing-slang", "command":"lsp_inspect", "file":file}).to_string());
    assert_eq!(lsp["success"], true, "{lsp:#}");
    let servers = lsp["matching_servers"].as_array().unwrap();
    assert_eq!(servers.len(), 1, "{lsp:#}");
    assert_eq!(servers[0]["id"], "slang-server");
    assert_eq!(servers[0]["binary_source"], "not_found");
    assert_eq!(servers[0]["spawn_status"], "binary_not_installed");

    let inspect = aft.send(&json!({"id":"inspect-missing-slang", "command":"inspect", "scope":file, "sections":["diagnostics"]}).to_string());
    assert_eq!(inspect["success"], true, "{inspect:#}");
    let text = inspect["text"].as_str().unwrap();
    assert!(text.contains("SystemVerilog wasn't checked for errors (no SystemVerilog language server is installed)."), "{inspect:#}");
    assert!(aft.shutdown().success());
}

#[test]
fn lsp_inspect_slang_server_push_diagnostics_reach_inspect_and_edits() {
    use std::{ffi::OsStr, fs};

    let dir = tempdir().unwrap();
    let root = dir.path().join("workspace");
    fs::create_dir_all(root.join(".slang")).unwrap();
    fs::write(root.join(".slang/server.json"), "{}").unwrap();
    let file = root.join("top.sv");
    fs::write(
        &file,
        "module top;\n  wire before_edit;\n  assign before_edit = 1;\nendmodule\n",
    )
    .unwrap();

    let bin = dir.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let binary = bin.join(format!("slang-server{}", std::env::consts::EXE_SUFFIX));
    link_cached_path(&fake_server_path(), &binary).unwrap();
    let methods = dir.path().join("methods.log");
    let mut aft = AftProcess::spawn_with_env(&[
        ("PATH", bin.as_os_str()),
        ("AFT_FAKE_LSP_UNVERSIONED_PUSH", OsStr::new("1")),
        ("AFT_FAKE_LSP_METHOD_LOG", methods.as_os_str()),
    ]);
    let config = aft.configure(&root);
    assert_eq!(config["success"], true, "{config:#}");

    let inspect = aft.send(&json!({"id":"inspect-slang", "command":"inspect", "scope":file, "sections":["diagnostics"]}).to_string());
    assert_eq!(inspect["success"], true, "{inspect:#}");
    assert_eq!(inspect["inspect_terminal"], "fresh", "{inspect:#}");
    assert_eq!(
        inspect["summary"]["diagnostics"]["errors"], 1,
        "{inspect:#}"
    );
    assert!(
        inspect["details"]["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["message"] == "test diagnostic error"),
        "{inspect:#}"
    );

    // Scoped inspect need not leave the document open. Navigation opens it
    // interactively so the edit exercises didChange rather than didOpen.
    let definition = aft.send(&json!({"id":"definition-slang", "command":"lsp_goto_definition", "file":file, "line":3, "character":10}).to_string());
    assert_eq!(definition["success"], true, "{definition:#}");
    assert_eq!(definition["definitions"][0]["line"], 1, "{definition:#}");
    let references = aft.send(&json!({"id":"references-slang", "command":"lsp_find_references", "file":file, "line":2, "character":10, "include_declaration":false}).to_string());
    assert_eq!(references["success"], true, "{references:#}");
    assert_eq!(references["references"][0]["line"], 3, "{references:#}");

    let edit = aft.send(&json!({"id":"edit-slang", "command":"edit_match", "file":file, "match":"wire before_edit;", "replacement":"wire after_edit;", "diagnostics":true, "wait_ms":2000}).to_string());
    assert_eq!(edit["success"], true, "{edit:#}");
    assert_eq!(edit["lsp_complete"], true, "{edit:#}");
    assert_eq!(
        edit["lsp_diagnostics"][0]["message"], "test diagnostic after change",
        "{edit:#}"
    );
    assert!(aft.shutdown().success());

    let methods = fs::read_to_string(methods).unwrap();
    assert!(
        methods
            .lines()
            .any(|method| method == "textDocument/didChange"),
        "{methods}"
    );
    assert!(
        !methods.lines().any(|method| matches!(
            method,
            "textDocument/diagnostic"
                | "workspace/diagnostic"
                | "textDocument/formatting"
                | "textDocument/rangeFormatting"
                | "textDocument/rangesFormatting"
                | "textDocument/onTypeFormatting"
        )),
        "{methods}"
    );
}

#[test]
fn lsp_inspect_reports_custom_server_ok_with_diagnostics() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("workspace");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("fake.toml"), "[project]\n").unwrap();
    let file = root.join("main.fake");
    std::fs::write(&file, "hello\n").unwrap();

    let fake_server = fake_server_path();
    let fake_bin_dir = dir.path().join("bin");
    std::fs::create_dir_all(&fake_bin_dir).unwrap();
    let fake_binary_name = fake_server
        .file_name()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let installed_fake_server = fake_bin_dir.join(&fake_binary_name);
    link_cached_path(&fake_server, &installed_fake_server).unwrap();
    // The fake LSP has no CLI probe; closed stdin makes its protocol loop exit.
    warm_executable(&installed_fake_server, &[]);

    let mut aft = AftProcess::spawn_with_env(&[
        ("PATH", fake_bin_dir.as_os_str()),
        ("AFT_FAKE_LSP_PULL", std::ffi::OsStr::new("1")),
    ]);
    let configure = aft.send(
        &json!({
            "id": "cfg-custom-lsp",
            "command": "configure",
            "harness": "opencode",
            "project_root": root,
            "config": user_config(serde_json::json!({
                "lsp": {
                    "servers": {
                        "fake": {
                            "extensions": ["fake"],
                            "binary": fake_binary_name,
                            "args": [],
                            "root_markers": ["fake.toml"]
                        }
                    }
                }
            }))
        })
        .to_string(),
    );
    assert_eq!(
        configure["success"], true,
        "configure failed: {configure:?}"
    );

    let resp = aft.send(
        &json!({
            "id": "inspect-custom-ok",
            "command": "lsp_inspect",
            "file": file,
        })
        .to_string(),
    );

    assert_eq!(resp["success"], true, "inspect failed: {resp:?}");
    let servers = resp["matching_servers"].as_array().unwrap();
    assert_eq!(servers.len(), 1, "response: {resp:?}");
    assert_eq!(servers[0]["id"], "fake");
    assert_eq!(servers[0]["binary_source"], "path");
    assert_eq!(servers[0]["spawn_status"], "ok");
    assert_eq!(resp["diagnostics_count"], 1);
    assert_eq!(resp["diagnostics"][0]["message"], "test pull diagnostic");

    let shutdown = aft.shutdown();
    assert!(shutdown.success());
}

#[test]
fn lsp_inspect_reports_nested_python_virtualenv_binary() {
    let dir = tempdir().unwrap();
    let backend = dir.path().join("backend");
    let file = backend.join("app").join("main.py");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(backend.join("pyproject.toml"), "[project]\nname = 'demo'\n").unwrap();
    std::fs::write(&file, "print('ok')\n").unwrap();

    let fake_server = fake_server_path();
    let virtualenv_bin = if cfg!(windows) {
        backend.join(".venv").join("Scripts")
    } else {
        backend.join(".venv").join("bin")
    };
    std::fs::create_dir_all(&virtualenv_bin).unwrap();
    let installed_server = if cfg!(windows) {
        virtualenv_bin.join("pyright-langserver.exe")
    } else {
        virtualenv_bin.join("pyright-langserver")
    };
    link_cached_path(&fake_server, &installed_server).unwrap();
    warm_executable(&installed_server, &["--stdio"]);

    let mut aft = AftProcess::spawn_with_env(&[("PATH", empty_path().as_os_str())]);
    let configure = aft.send(
        &json!({
            "id": "cfg-nested-python-lsp",
            "command": "configure",
            "harness": "opencode",
            "project_root": dir.path(),
        })
        .to_string(),
    );
    assert_eq!(
        configure["success"], true,
        "configure failed: {configure:?}"
    );

    let response = aft.send(
        &json!({
            "id": "inspect-nested-python-lsp",
            "command": "lsp_inspect",
            "file": file,
        })
        .to_string(),
    );

    assert_eq!(response["success"], true, "inspect failed: {response:?}");
    let servers = response["matching_servers"].as_array().unwrap();
    assert_eq!(servers.len(), 1, "response: {response:?}");
    assert_eq!(servers[0]["id"], "python");
    assert_eq!(servers[0]["binary_source"], "project_virtualenv");
    assert_eq!(
        servers[0]["workspace_root"],
        canonicalize_like_product(&backend).display().to_string()
    );
    // Preserve the package-visible link while normalizing its containing directory.
    let expected_server_path = canonicalize_like_product(installed_server.parent().unwrap())
        .join(installed_server.file_name().unwrap());
    assert_eq!(
        servers[0]["binary_path"],
        expected_server_path.display().to_string()
    );
    assert_eq!(servers[0]["spawn_status"], "ok");
    assert_eq!(response["diagnostics_complete"], false);
    assert_eq!(response["diagnostics_gaps"][0]["server_id"], "python");
    assert_eq!(
        response["diagnostics_gaps"][0]["reason"],
        "pull_not_supported"
    );

    let shutdown = aft.shutdown();
    assert!(shutdown.success());
}

#[test]
fn lsp_inspect_classifies_nested_python_node_modules_binary() {
    let dir = tempdir().unwrap();
    let repository = dir.path().join("repository");
    let backend = repository.join("backend");
    let file = backend.join("app").join("main.py");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(backend.join("pyproject.toml"), "[project]\nname = 'demo'\n").unwrap();
    std::fs::write(&file, "print('ok')\n").unwrap();

    let nested_bin = backend.join("node_modules").join(".bin");
    std::fs::create_dir_all(&nested_bin).unwrap();
    let installed_server = if cfg!(windows) {
        nested_bin.join("pyright-langserver.exe")
    } else {
        nested_bin.join("pyright-langserver")
    };
    link_cached_path(&fake_server_path(), &installed_server).unwrap();
    warm_executable(&installed_server, &["--stdio"]);

    let mut aft = AftProcess::spawn_with_env(&[
        ("AFT_FAKE_LSP_PULL", std::ffi::OsStr::new("1")),
        ("PATH", empty_path().as_os_str()),
    ]);
    let configure = aft.send(
        &json!({
            "id": "cfg-nested-python-node-lsp",
            "command": "configure",
            "harness": "opencode",
            "project_root": repository,
        })
        .to_string(),
    );
    assert_eq!(
        configure["success"], true,
        "configure failed: {configure:?}"
    );

    let response = aft.send(
        &json!({
            "id": "inspect-nested-python-node-lsp",
            "command": "lsp_inspect",
            "file": file,
        })
        .to_string(),
    );

    assert_eq!(response["success"], true, "inspect failed: {response:?}");
    let server = &response["matching_servers"][0];
    assert_eq!(server["binary_source"], "project_node_modules");
    assert_eq!(
        server["workspace_root"],
        canonicalize_like_product(&backend).display().to_string()
    );
    // The resolved target is shared; the resolver should report the package path.
    let expected_server_path = canonicalize_like_product(installed_server.parent().unwrap())
        .join(installed_server.file_name().unwrap());
    assert_eq!(
        server["binary_path"],
        expected_server_path.display().to_string()
    );
    assert_eq!(server["spawn_status"], "ok");

    let shutdown = aft.shutdown();
    assert!(shutdown.success());
}

#[test]
fn lsp_inspect_classifies_non_python_binary_against_project_root() {
    inspect_non_python_binary_against_project_root(
        "typescript",
        "typescript-language-server",
        true,
    );
    // Preserve the nested-workspace case: a nonshared server still resolves
    // and classifies its executable from the configured repository root.
    inspect_non_python_binary_against_project_root(
        "fixture-non-python",
        "fixture-language-server",
        false,
    );
}

fn inspect_non_python_binary_against_project_root(
    server_id: &str,
    binary_name: &str,
    shared_repository_root: bool,
) {
    let dir = tempdir().unwrap();
    let repository = dir.path().join("repository");
    let package = repository.join("packages").join("app");
    let file = package.join("main.ts");
    std::fs::create_dir_all(&package).unwrap();
    std::fs::write(package.join("package.json"), "{\"name\":\"app\"}\n").unwrap();
    std::fs::write(&file, "export const value = 1;\n").unwrap();

    let fake_server = fake_server_path();
    let project_bin = repository.join("node_modules").join(".bin");
    std::fs::create_dir_all(&project_bin).unwrap();
    let installed_server = if cfg!(windows) {
        project_bin.join(format!("{binary_name}.exe"))
    } else {
        project_bin.join(binary_name)
    };
    link_cached_path(&fake_server, &installed_server).unwrap();
    warm_executable(&installed_server, &["--stdio"]);

    let mut lsp = json!({"disabled": ["biome", "oxlint"]});
    if server_id != "typescript" {
        lsp["disabled"] = json!(["typescript", "biome", "oxlint"]);
        let mut servers = json!({});
        servers[server_id] = json!({
            "binary": binary_name,
            "args": ["--stdio"],
            "extensions": ["ts"],
            "root_markers": ["package.json"],
        });
        lsp["servers"] = servers;
    }
    let mut aft = AftProcess::spawn_with_env(&[("AFT_FAKE_LSP_PULL", std::ffi::OsStr::new("1"))]);
    let configure = aft.send(
        &json!({
            "id": "cfg-nested-typescript-lsp",
            "command": "configure",
            "harness": "opencode",
            "project_root": repository,
            "config": user_config(json!({"lsp": lsp})),
        })
        .to_string(),
    );
    assert_eq!(
        configure["success"], true,
        "configure failed: {configure:?}"
    );

    let response = aft.send(
        &json!({
            "id": "inspect-nested-typescript-lsp",
            "command": "lsp_inspect",
            "file": file,
        })
        .to_string(),
    );

    assert_eq!(response["success"], true, "inspect failed: {response:?}");
    let server = response["matching_servers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|server| server["id"] == server_id)
        .expect("non-Python server inspection");
    assert_eq!(server["kind"], server_id);
    assert_eq!(server["binary_source"], "project_node_modules");
    assert_eq!(
        server["workspace_root"],
        canonicalize_like_product(if shared_repository_root {
            &repository
        } else {
            &package
        })
        .display()
        .to_string()
    );
    assert_eq!(
        server["binary_path"],
        installed_server.display().to_string()
    );
    assert_eq!(server["spawn_status"], "ok");

    let shutdown = aft.shutdown();
    assert!(shutdown.success());
}

/// Opt-in because this test installs a pinned npm package and requires network/cache access.
#[test]
#[ignore = "requires npm and oxlint@1.86.0 from the network or npm cache"]
fn lsp_inspect_real_oxlint_reports_no_debugger() {
    let dir = tempdir().unwrap();
    let npm = if cfg!(windows) { "npm.cmd" } else { "npm" };
    let install = std::process::Command::new(npm)
        .args([
            "install",
            "--no-audit",
            "--no-fund",
            "--save-dev",
            "oxlint@1.86.0",
        ])
        .current_dir(dir.path())
        .output()
        .expect("npm is required for the real Oxlint test");
    assert!(
        install.status.success(),
        "Oxlint install failed: {}",
        String::from_utf8_lossy(&install.stderr)
    );
    std::fs::write(
        dir.path().join(".oxlintrc.json"),
        r#"{"rules":{"no-debugger":"error"}}"#,
    )
    .unwrap();
    let file = dir.path().join("a.ts");
    std::fs::write(&file, "export {};\ndebugger;\n").unwrap();
    let mut aft = AftProcess::spawn();
    let configure = aft.send(
        &json!({
            "id": "cfg-oxlint", "command": "configure", "harness": "opencode",
            "project_root": dir.path(),
            "config": user_config(json!({"lsp": {"disabled": ["typescript"]}}))
        })
        .to_string(),
    );
    assert_eq!(configure["success"], true, "{configure:?}");
    let inspect = json!({
        "id": "inspect-oxlint", "command": "lsp_inspect", "file": file
    })
    .to_string();
    let mut response = aft.send(&inspect);
    // Oxlint publishes diagnostics asynchronously rather than supporting pull.
    // Give its initial didOpen report a bounded window to reach AFT's event queue.
    for _ in 0..20 {
        if response["diagnostics_count"].as_u64().unwrap_or(0) > 0 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        response = aft.send(&inspect);
    }
    assert_eq!(response["success"], true, "{response:?}");
    assert!(
        response["diagnostics_count"].as_u64().unwrap_or(0) > 0,
        "{response:?}"
    );
    assert!(response.to_string().contains("no-debugger"), "{response:?}");
    assert!(aft.shutdown().success());
}
