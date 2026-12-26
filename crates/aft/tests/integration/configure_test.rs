use std::fs;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

#[cfg(unix)]
use super::helpers::link_cached_executable;
#[cfg(unix)]
use super::helpers::warm_executable;
use super::helpers::{user_config, AftProcess};

fn empty_path() -> std::ffi::OsString {
    std::ffi::OsString::new()
}

fn configure_with_search_index_and_storage(aft: &mut AftProcess, root: &Path, storage: &Path) {
    let configure = aft.send(
        &json!({
            "id": "cfg-search-index-storage",
            "command": "configure",
            "harness": "opencode",
            "project_root": root,
            "storage_dir": storage,
            "config": user_config(serde_json::json!({
                "indexes": { "trigram": true, "semantic": false }
            })),
        })
        .to_string(),
    );
    assert_eq!(
        configure["success"], true,
        "configure should succeed: {configure:?}"
    );
}

fn grep_marker(aft: &mut AftProcess, pattern: &str) -> Value {
    aft.send(
        &json!({
            "id": "grep-marker",
            "command": "grep",
            "pattern": pattern,
        })
        .to_string(),
    )
}

fn wait_for_ready_grep<F>(
    aft: &mut AftProcess,
    label: &str,
    pattern: &str,
    mut predicate: F,
) -> Value
where
    F: FnMut(&Value) -> bool,
{
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut last_response = None;
    while Instant::now() < deadline {
        let response = grep_marker(aft, pattern);
        assert_eq!(
            response["success"], true,
            "grep should succeed while waiting for {label}: {response:?}"
        );
        if response["index_status"] == "Ready" && predicate(&response) {
            return response;
        }
        last_response = Some(response);
        thread::sleep(Duration::from_millis(50));
    }

    panic!("timed out waiting for {label}; last response: {last_response:?}");
}

fn warning_with_kind<'a>(
    configure: &'a serde_json::Value,
    kind: &str,
    key: &str,
    value: &str,
) -> Option<&'a serde_json::Value> {
    configure["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|warning| {
            warning["kind"] == kind
                && warning.get(key).and_then(|entry| entry.as_str()) == Some(value)
        })
}

#[test]
fn configure_accepts_tier_validate_on_edit() {
    let dir = tempfile::tempdir().unwrap();
    let mut aft = AftProcess::spawn();

    let configure = aft.send(
        &json!({
            "id": "cfg-validate-tier",
            "command": "configure",
            "harness": "opencode",
            "project_root": dir.path(),
            "config": user_config(serde_json::json!({ "validate_on_edit": "syntax" })),
        })
        .to_string(),
    );
    assert_eq!(
        configure["success"], true,
        "configure should accept tier validate_on_edit: {configure:?}"
    );
    assert!(
        configure["warnings"].as_array().is_some(),
        "configure responses should always include warnings: {configure:?}"
    );

    let status = aft.send(r#"{"id":"status-validate-tier","command":"status"}"#);
    assert_eq!(status["success"], true, "status should succeed: {status:?}");
    assert_eq!(status["features"]["validate_on_edit"], "syntax");

    let shutdown = aft.shutdown();
    assert!(shutdown.success());
}

#[test]
fn configure_cold_reuse_rebuilds_search_index_when_ignore_rules_change() {
    let dir = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("src")).unwrap();
    fs::write(
        dir.path().join("src/secret.rs"),
        r#"fn secret() { println!("cold_ignore_marker"); }
"#,
    )
    .unwrap();

    let mut first = AftProcess::spawn();
    configure_with_search_index_and_storage(&mut first, dir.path(), storage.path());
    wait_for_ready_grep(
        &mut first,
        "initial cold indexed secret",
        "cold_ignore_marker",
        |response| response["total_matches"] == 1,
    );
    let shutdown = first.shutdown();
    assert!(shutdown.success());

    fs::write(dir.path().join(".aftignore"), "src/secret.rs\n").unwrap();

    let mut second = AftProcess::spawn();
    configure_with_search_index_and_storage(&mut second, dir.path(), storage.path());
    wait_for_ready_grep(
        &mut second,
        "ignored secret after cold cache reuse",
        "cold_ignore_marker",
        |response| response["total_matches"] == 0,
    );

    let shutdown = second.shutdown();
    assert!(shutdown.success());
}

#[test]
fn configure_warnings_frame_after_main_response() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("app.ts"), "const x = 1;\n").unwrap();
    let path = empty_path();
    let mut aft = AftProcess::spawn_with_env(&[("PATH", path.as_os_str())]);

    let configure = aft.send(
        &json!({
            "id": "cfg-warning-order",
            "command": "configure",
            "harness": "opencode",
            "project_root": dir.path(),
        })
        .to_string(),
    );

    assert_eq!(configure["id"], "cfg-warning-order");
    assert_eq!(configure["success"], true);
    assert_eq!(configure["warnings"], json!([]));
    assert_eq!(configure["warnings_pending"], true);
    let frame = aft.wait_for_configure_warnings_frame();
    assert!(warning_with_kind(
        &frame,
        "lsp_binary_missing",
        "binary",
        "typescript-language-server"
    )
    .is_some());

    let shutdown = aft.shutdown();
    assert!(shutdown.success());
}

#[cfg(debug_assertions)]
#[test]
fn configure_waits_for_cache_validation_only_in_warning_work() {
    use crate::test_helpers::lsp_cache::{binary_sha256, record_npm_install};
    use std::ffi::OsStr;
    use std::time::{SystemTime, UNIX_EPOCH};

    let project = tempfile::tempdir().unwrap();
    fs::write(project.path().join("app.ts"), "export const value = 1;").unwrap();
    fs::write(project.path().join("build.zig"), "pub fn build() void {}\n").unwrap();
    let executable = |name| {
        if cfg!(windows) {
            format!("{name}.exe")
        } else {
            format!("{name}")
        }
    };
    let seed_binary = |bin: &Path| {
        fs::create_dir_all(bin.parent().unwrap()).unwrap();
        fs::write(bin, b"#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(bin, fs::Permissions::from_mode(0o755)).unwrap();
        }
    };

    for corrupt in [false, true] {
        let barrier = tempfile::tempdir().unwrap();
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
        let cache = aft.cache_dir();
        fs::write(
            cache.join("last-lsp-autoinstall.json"),
            json!({"lastRunMs": SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis()})
                .to_string(),
        )
        .unwrap();
        let npm = cache.join("lsp-packages/typescript-language-server");
        let npm_bin = npm
            .join("node_modules/.bin")
            .join(executable("typescript-language-server"));
        seed_binary(&npm_bin);
        record_npm_install(&npm, &npm_bin, "4.3.4");

        let github = cache.join("lsp-binaries/zls");
        let github_bin = github.join("bin").join(executable("zls"));
        seed_binary(&github_bin);
        let digest = binary_sha256(&github_bin);
        fs::write(
            github.join(".aft-installed"),
            json!({
                "version": "0.13.0", "installedAt": "2026-01-01T00:00:00Z", "layout": "standalone",
                "sha256": digest, "binarySha256": digest,
                "smoke": { "binarySha256": digest, "verdict": "passed" },
            })
            .to_string(),
        )
        .unwrap();
        if corrupt {
            fs::write(&npm_bin, b"changed npm bin").unwrap();
            fs::write(&github_bin, b"changed GitHub bin").unwrap();
        }

        let reply = aft.send_with_timeout(
            &json!({
                "id": "validate-cache",
                "command": "configure",
                "harness": "opencode",
                "project_root": project.path(),
            })
            .to_string(),
            Duration::from_secs(30),
        );
        assert_eq!(reply["success"], true, "{reply:#}");
        assert_eq!(reply["warnings"], json!([]));
        assert_eq!(reply["warnings_pending"], true);

        let deadline = Instant::now() + Duration::from_secs(15);
        while !signal.exists() {
            assert!(
                Instant::now() < deadline,
                "cache validation never entered its barrier"
            );
            thread::sleep(Duration::from_millis(10));
        }
        fs::write(&release, "release").unwrap();
        let frame = aft.wait_for_configure_warnings_frame();
        for binary in ["typescript-language-server", "zls"] {
            assert_eq!(
                warning_with_kind(&frame, "lsp_binary_missing", "binary", binary).is_some(),
                corrupt,
                "{binary}: {frame:#}",
            );
        }
        assert!(aft.shutdown().success());
    }
}

#[test]
fn configure_delivers_only_held_missing_lsp_warning_after_install_fails() {
    use std::{
        ffi::OsStr,
        io::{BufRead, BufReader, Write},
        net::TcpListener,
    };

    let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    proxy.set_nonblocking(true).unwrap();
    let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    fs::write(
        project.path().join("main.tex"),
        "\\documentclass{article}\n",
    )
    .unwrap();
    fs::write(project.path().join(".texlabroot"), "").unwrap();
    let mut aft = AftProcess::spawn_with_env(&[
        ("PATH", OsStr::new("")),
        ("AFT_STORAGE_DIR", storage.path().as_os_str()),
        ("RUST_LOG", OsStr::new("warn")),
        ("AFT_TEST_DISABLE_LSP_AUTO_INSTALL", OsStr::new("0")),
        ("HTTP_PROXY", OsStr::new(&proxy_url)),
        ("HTTPS_PROXY", OsStr::new(&proxy_url)),
        ("http_proxy", OsStr::new(&proxy_url)),
        ("https_proxy", OsStr::new(&proxy_url)),
        ("NO_PROXY", OsStr::new("")),
        ("no_proxy", OsStr::new("")),
    ]);
    let configure = |id| {
        json!({
            "id": id,
            "command": "configure",
            "harness": "opencode",
            "session_id": "ses_texlab",
            "project_root": project.path(),
            "config": user_config(json!({"lsp": {"servers": {"texlab": {"binary": "texlab"}}}})),
        })
        .to_string()
    };
    let reply = aft.send(&configure("configure-texlab"));
    assert_eq!(reply["success"], true, "{reply:#}");

    let deadline = Instant::now() + Duration::from_secs(15);
    let mut connection = loop {
        match proxy.accept() {
            Ok((connection, _)) => break connection,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(
                    Instant::now() < deadline,
                    "install did not connect to the fixture"
                );
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("proxy accept failed: {error}"),
        }
    };
    // On Windows an accepted socket inherits the listener's non-blocking mode,
    // so the read below would fail with WouldBlock if the request line hasn't
    // arrived yet. Read it in blocking mode, bounded by the read timeout.
    connection.set_nonblocking(false).unwrap();
    connection
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut line = String::new();
    BufReader::new(&connection).read_line(&mut line).unwrap();
    assert!(line.starts_with("CONNECT api.github.com:443 "), "{line:?}");
    let first = aft.wait_for_configure_warnings_frame();
    assert!(
        warning_with_kind(&first, "lsp_binary_missing", "binary", "texlab").is_none(),
        "{first:#}"
    );

    connection
        .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        .unwrap();
    drop(connection);
    // Positive wait: a loaded Windows runner can take well over 5 s to report
    // the failed install. Once the warning arrives, keep reading briefly to
    // catch a duplicate.
    let mut warnings = Vec::new();
    let mut deadline = Instant::now() + Duration::from_secs(60);
    while let Some(frame) =
        aft.try_read_next_timeout(deadline.saturating_duration_since(Instant::now()))
    {
        match frame["type"].as_str() {
            Some("status_changed") => {}
            Some("configure_warnings") => {
                let before = warnings.len();
                warnings.extend(frame["warnings"].as_array().unwrap().iter().cloned());
                if before == 0 && !warnings.is_empty() {
                    deadline = Instant::now() + Duration::from_secs(2);
                }
            }
            _ => panic!("unexpected push after install failure: {frame:#}"),
        }
        if Instant::now() >= deadline {
            break;
        }
    }
    assert_eq!(warnings.len(), 1, "{warnings:#?}");
    assert_eq!(warnings[0]["kind"], "lsp_binary_missing", "{warnings:#?}");
    assert_eq!(warnings[0]["binary"], "texlab");
    assert_eq!(warnings[0]["server"], "texlab");

    let repeat = aft.send(&configure("configure-texlab-again"));
    assert_eq!(repeat["success"], true, "{repeat:#}");
    assert_eq!(repeat["warnings_pending"], false, "{repeat:#}");
    let log_file = storage
        .path()
        .join("logs")
        .join(format!("aft-{}.log", aft.pid()));
    assert!(aft.shutdown().success());
    let log = fs::read_to_string(log_file).unwrap();
    let failures = log
        .lines()
        .filter(|line| {
            line.contains(" WARN  aft.lsp:") && line.contains("[lsp] install failed server=texlab ")
        })
        .collect::<Vec<_>>();
    assert_eq!(failures.len(), 1, "{failures:#?}");
    let root = aft_base::path_identity::canonicalize_normalized(project.path());
    assert!(
        // The log format escapes a backslash in a message once more.
        failures[0].contains(&format!("root={:?}", root.to_string_lossy()).replace('\\', r"\\")),
        "{failures:#?}"
    );
    assert!(
        failures[0].contains(r#"reason="error sending request"#),
        "{failures:#?}"
    );
}

#[test]
fn configure_delivers_held_missing_lsp_warning_only_if_peer_install_leaves_no_binary() {
    use crate::test_helpers::lsp_cache::record_npm_install;

    for (success, rebind) in [(false, false), (true, false), (false, true)] {
        let project = tempfile::tempdir().unwrap();
        fs::write(project.path().join("main.py"), "print(1)\n").unwrap();
        fs::write(project.path().join("pyproject.toml"), "").unwrap();
        let path = empty_path();
        let mut aft = AftProcess::spawn_with_env(&[("PATH", path.as_os_str())]);
        let pkg = aft.cache_dir().join("lsp-packages/pyright");
        fs::create_dir_all(&pkg).unwrap();
        let peer = fs::File::create(pkg.join(".aft-installing.guard")).unwrap();
        peer.lock().unwrap();

        let reply = aft.configure(project.path());
        assert_eq!(reply["success"], true, "{reply:#}");
        let frame = aft.wait_for_configure_warnings_frame();
        assert!(
            warning_with_kind(&frame, "lsp_binary_missing", "binary", "pyright-langserver")
                .is_none(),
            "{frame:#}"
        );
        if rebind {
            let reply = aft.configure(project.path());
            assert_eq!(reply["success"], true, "{reply:#}");
            assert_eq!(
                reply["warnings_pending"], false,
                "expected an equivalent rebind: {reply:#}"
            );
        }

        if success {
            let binary = pkg.join("node_modules/.bin").join(format!(
                "pyright-langserver{}",
                std::env::consts::EXE_SUFFIX
            ));
            fs::create_dir_all(binary.parent().unwrap()).unwrap();
            fs::copy(crate::test_helpers::fake_lsp::fake_server_binary(), &binary).unwrap();
            record_npm_install(&pkg, &binary, "1.1.400");
        }
        drop(peer);

        let expected = usize::from(!success && !rebind);
        let matching = collect_lsp_binary_warnings(&mut aft, "pyright-langserver", expected);
        assert_eq!(
            matching.len(),
            expected,
            "success={success}, rebind={rebind}: {matching:#?}"
        );
        if let Some(warning) = matching.first() {
            assert_eq!(
                *warning,
                json!({
                    "kind": "lsp_binary_missing",
                    "server": "pyright-langserver",
                    "binary": "pyright-langserver",
                    "hint": "Install: `npm install -g pyright`",
                })
            );
        }
        assert!(aft.shutdown().success());
    }
}

/// Collects `lsp_binary_missing` warnings for `binary`. When `expected` is
/// zero this is a negative check and reads for a short window. When a warning
/// is expected, it waits up to 30 s for it (a busy Windows arm64 runner has
/// taken more than 3 s to deliver it), then keeps reading for the short window
/// so a duplicate would still be caught.
fn collect_lsp_binary_warnings(aft: &mut AftProcess, binary: &str, expected: usize) -> Vec<Value> {
    const QUIET: Duration = Duration::from_secs(3);
    let mut matching = Vec::new();
    let mut deadline = Instant::now()
        + if expected == 0 {
            QUIET
        } else {
            Duration::from_secs(30)
        };
    let mut settled = expected == 0;
    while let Some(frame) =
        aft.try_read_next_timeout(deadline.saturating_duration_since(Instant::now()))
    {
        if frame["type"] == "configure_warnings" {
            let warnings = frame["warnings"].as_array().unwrap();
            matching.extend(
                warnings
                    .iter()
                    .filter(|warning| {
                        warning["kind"] == "lsp_binary_missing" && warning["binary"] == binary
                    })
                    .cloned(),
            );
        }
        if !settled && matching.len() >= expected {
            settled = true;
            deadline = Instant::now() + QUIET;
        }
        if Instant::now() >= deadline {
            break;
        }
    }
    matching
}

#[test]
fn configure_warns_for_missing_formatter_and_checker_tools() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("app.ts"), "const x = 1;\n").unwrap();
    std::fs::write(dir.path().join("biome.json"), "{}\n").unwrap();

    let path = empty_path();
    let mut aft = AftProcess::spawn_with_env(&[
        ("PATH", path.as_os_str()),
        ("AFT_DISABLE_WELL_KNOWN_LOOKUP", std::ffi::OsStr::new("1")),
    ]);

    let configure = aft.send(
        &json!({
            "id": "cfg-missing-format-check",
            "command": "configure",
            "harness": "opencode",
            "project_root": dir.path(),
            "config": user_config(serde_json::json!({
                "format_on_edit": true,
                "validate_on_edit": "syntax"
            }))
        })
        .to_string(),
    );

    assert_eq!(
        configure["success"], true,
        "configure should succeed: {configure:?}"
    );
    // Warnings are now produced asynchronously after configure returns.
    let configure = aft.merge_configure_warnings(configure);
    let formatter = warning_with_kind(&configure, "formatter_not_installed", "tool", "biome")
        .expect("missing formatter warning");
    assert_eq!(formatter["language"], "typescript");
    assert!(formatter["hint"]
        .as_str()
        .unwrap()
        .contains("bun add -d --workspace-root @biomejs/biome"));

    let checker = warning_with_kind(&configure, "checker_not_installed", "tool", "biome")
        .expect("missing checker warning");
    assert_eq!(checker["language"], "typescript");

    let shutdown = aft.shutdown();
    assert!(shutdown.success());
}

#[cfg(unix)]
#[test]
fn configure_ruff_warning_checks_existence_without_executing_project_binary() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("app.py"), "x = 1\n").unwrap();
    std::fs::write(dir.path().join("ruff.toml"), "line-length = 88\n").unwrap();
    let bin_dir = dir.path().join("node_modules/.bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let canary = dir.path().join("ruff-configure-canary");
    let ruff = bin_dir.join("ruff");
    link_cached_executable(
        &ruff,
        b"#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then printf executed > \"$RUFF_CANARY\"; printf 'ruff 0.1.1\\n'; fi\n",
    )
    .unwrap();
    // The `--version` branch writes the canary, so use the inert probe mode
    // and leave the test's later assertion about AFT's version check intact.
    warm_executable(&ruff, &["--warmup"]);

    let path = empty_path();
    let mut aft = AftProcess::spawn_with_env(&[
        ("PATH", path.as_os_str()),
        ("AFT_DISABLE_WELL_KNOWN_LOOKUP", std::ffi::OsStr::new("1")),
        ("RUFF_CANARY", canary.as_os_str()),
    ]);

    let configure = aft.send(
        &json!({
            "id": "cfg-ruff-existence-only",
            "command": "configure",
            "harness": "opencode",
            "project_root": dir.path(),
            "config": user_config(serde_json::json!({ "format_on_edit": true }))
        })
        .to_string(),
    );
    assert_eq!(
        configure["success"], true,
        "configure should succeed: {configure:?}"
    );

    // Merge the deferred configure warnings; this drains the queued warning data
    // and completes the formatter-availability check before the assertions.
    let configure = aft.merge_configure_warnings(configure);
    assert!(
        warning_with_kind(&configure, "formatter_not_installed", "tool", "ruff").is_none(),
        "an existing project-local Ruff binary should not be reported missing: {configure:?}"
    );
    assert!(
        !canary.exists(),
        "configure/warm warning detection must not execute project-local Ruff"
    );

    let shutdown = aft.shutdown();
    assert!(shutdown.success());
}

#[test]
fn configure_skips_formatter_warnings_when_format_on_edit_disabled() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("app.ts"), "const x = 1;\n").unwrap();
    std::fs::write(dir.path().join("biome.json"), "{}\n").unwrap();

    let path = empty_path();
    let mut aft = AftProcess::spawn_with_env(&[("PATH", path.as_os_str())]);

    let configure = aft.send(
        &json!({
            "id": "cfg-no-format-warnings",
            "command": "configure",
            "harness": "opencode",
            "project_root": dir.path(),
            "config": user_config(serde_json::json!({ "format_on_edit": false }))
        })
        .to_string(),
    );

    assert_eq!(
        configure["success"], true,
        "configure should succeed: {configure:?}"
    );
    let configure = aft.merge_configure_warnings(configure);
    assert!(
        warning_with_kind(&configure, "formatter_not_installed", "tool", "biome").is_none(),
        "format_on_edit:false should suppress formatter warnings: {configure:?}"
    );
    assert!(
        warning_with_kind(&configure, "checker_not_installed", "tool", "biome").is_none(),
        "validate_on_edit:off should suppress checker warnings: {configure:?}"
    );

    let shutdown = aft.shutdown();
    assert!(shutdown.success());
}

#[test]
fn configure_warns_for_missing_explicit_tsgo_checker() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("app.ts"), "const x = 1;\n").unwrap();

    let path = empty_path();
    let mut aft = AftProcess::spawn_with_env(&[("PATH", path.as_os_str())]);

    let configure = aft.send(
        &json!({
            "id": "cfg-missing-tsgo",
            "command": "configure",
            "harness": "opencode",
            "project_root": dir.path(),
            "config": user_config(serde_json::json!({
                "checker": {
                    "typescript": "tsgo"
                }
            }))
        })
        .to_string(),
    );

    assert_eq!(
        configure["success"], true,
        "configure should succeed: {configure:?}"
    );
    let configure = aft.merge_configure_warnings(configure);
    let checker = warning_with_kind(&configure, "checker_not_installed", "tool", "tsgo")
        .expect("missing tsgo warning");
    assert_eq!(checker["language"], "typescript");
    assert!(checker["hint"]
        .as_str()
        .unwrap()
        .contains("@typescript/native-preview"));

    let shutdown = aft.shutdown();
    assert!(shutdown.success());
}

#[test]
fn configure_only_warns_for_languages_present() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("app.ts"), "const x = 1;\n").unwrap();
    std::fs::write(dir.path().join("pyrightconfig.json"), "{}\n").unwrap();

    let path = empty_path();
    let mut aft = AftProcess::spawn_with_env(&[("PATH", path.as_os_str())]);

    let configure = aft.send(
        &json!({
            "id": "cfg-language-present",
            "command": "configure",
            "harness": "opencode",
            "project_root": dir.path()
        })
        .to_string(),
    );

    assert_eq!(
        configure["success"], true,
        "configure should succeed: {configure:?}"
    );
    assert!(
        warning_with_kind(&configure, "checker_not_installed", "tool", "pyright").is_none(),
        "should not warn about Python checker without Python files: {configure:?}"
    );

    let shutdown = aft.shutdown();
    assert!(shutdown.success());
}

#[test]
fn configure_warns_for_missing_builtin_and_custom_lsp_binaries() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("script.sh"), "echo hi\n").unwrap();

    let path = empty_path();
    let mut aft = AftProcess::spawn_with_env(&[("PATH", path.as_os_str())]);

    let configure = aft.send(
        &json!({
            "id": "cfg-missing-lsp",
            "command": "configure",
            "harness": "opencode",
            "project_root": dir.path(),
            "config": user_config(serde_json::json!({
                "lsp": {
                    "servers": {
                        "tinymist": {
                            "extensions": ["typ"],
                            "binary": "tinymist",
                            "args": [],
                            "root_markers": ["typst.toml"]
                        }
                    }
                }
            }))
        })
        .to_string(),
    );

    assert_eq!(
        configure["success"], true,
        "configure should succeed: {configure:?}"
    );
    let configure = aft.merge_configure_warnings(configure);
    let bash = warning_with_kind(
        &configure,
        "lsp_binary_missing",
        "binary",
        "bash-language-server",
    )
    .expect("missing built-in bash LSP warning");
    assert_eq!(bash["server"], "bash-language-server");
    assert!(bash["hint"]
        .as_str()
        .unwrap()
        .contains("npm install -g bash-language-server"));

    let custom = warning_with_kind(&configure, "lsp_binary_missing", "binary", "tinymist")
        .expect("missing custom LSP warning");
    assert_eq!(custom["server"], "tinymist");

    let shutdown = aft.shutdown();
    assert!(shutdown.success());
}

#[test]
fn configure_finds_pyright_in_nested_workspace_virtualenv() {
    let dir = tempfile::tempdir().unwrap();
    let backend = dir.path().join("backend");
    std::fs::create_dir_all(backend.join("app")).unwrap();
    std::fs::write(backend.join("pyproject.toml"), "[project]\nname = 'demo'\n").unwrap();
    std::fs::write(backend.join("app").join("main.py"), "print('ok')\n").unwrap();
    let virtualenv_bin = if cfg!(windows) {
        backend.join(".venv").join("Scripts")
    } else {
        backend.join(".venv").join("bin")
    };
    std::fs::create_dir_all(&virtualenv_bin).unwrap();
    let binary = if cfg!(windows) {
        virtualenv_bin.join("pyright-langserver.exe")
    } else {
        virtualenv_bin.join("pyright-langserver")
    };
    std::fs::write(binary, []).unwrap();

    let path = empty_path();
    let mut aft = AftProcess::spawn_with_env(&[("PATH", path.as_os_str())]);
    let configure = aft.send(
        &json!({
            "id": "cfg-nested-python-lsp",
            "command": "configure",
            "harness": "opencode",
            "project_root": dir.path(),
            "config": user_config(json!({
                "lsp": {
                    "auto_install": false,
                    "servers": {"python": {"binary": "pyright-langserver", "root_markers": ["pyproject.toml"]}}
                }
            })),
        })
        .to_string(),
    );

    assert_eq!(
        configure["success"], true,
        "configure failed: {configure:?}"
    );
    let configure = aft.merge_configure_warnings(configure);
    assert!(
        warning_with_kind(
            &configure,
            "lsp_binary_missing",
            "binary",
            "pyright-langserver",
        )
        .is_none(),
        "nested virtualenv binary should suppress the missing warning: {configure:?}"
    );

    let shutdown = aft.shutdown();
    assert!(shutdown.success());
}

#[test]
fn configure_deduplicates_nested_python_builtin_override() {
    let dir = tempfile::tempdir().unwrap();
    let backend = dir.path().join("backend");
    std::fs::create_dir_all(backend.join("app")).unwrap();
    std::fs::write(backend.join("pyproject.toml"), "[project]\nname = 'demo'\n").unwrap();
    std::fs::write(backend.join("app").join("main.py"), "print('ok')\n").unwrap();
    let virtualenv_bin = if cfg!(windows) {
        backend.join(".venv").join("Scripts")
    } else {
        backend.join(".venv").join("bin")
    };
    std::fs::create_dir_all(&virtualenv_bin).unwrap();
    let binary_name = "nested-pyright";
    let binary = if cfg!(windows) {
        virtualenv_bin.join(format!("{binary_name}.exe"))
    } else {
        virtualenv_bin.join(binary_name)
    };
    std::fs::write(binary, []).unwrap();

    let path = empty_path();
    let mut aft = AftProcess::spawn_with_env(&[("PATH", path.as_os_str())]);
    let configure = aft.send(
        &json!({
            "id": "cfg-nested-python-override",
            "command": "configure",
            "harness": "opencode",
            "project_root": dir.path(),
            "config": user_config(serde_json::json!({
                "lsp": {
                    "auto_install": false,
                    "servers": {
                        "python": {
                            "binary": binary_name,
                            "root_markers": ["pyproject.toml"]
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
    let configure = aft.merge_configure_warnings(configure);
    assert!(
        warning_with_kind(&configure, "lsp_binary_missing", "binary", binary_name,).is_none(),
        "file-driven resolution should deduplicate the raw override: {configure:?}"
    );

    let shutdown = aft.shutdown();
    assert!(shutdown.success());
}

#[test]
fn configure_does_not_warn_for_file_discovered_non_auto_installable_lsp() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("Program.cs"), "class Program {}\n").unwrap();
    std::fs::write(dir.path().join("app.ts"), "const x = 1;\n").unwrap();

    let path = empty_path();
    let mut aft = AftProcess::spawn_with_env(&[("PATH", path.as_os_str())]);

    let configure = aft.send(
        &json!({
            "id": "cfg-no-roslyn-warning",
            "command": "configure",
            "harness": "opencode",
            "project_root": dir.path(),
        })
        .to_string(),
    );

    assert_eq!(
        configure["success"], true,
        "configure should succeed: {configure:?}"
    );
    let configure = aft.merge_configure_warnings(configure);
    assert!(warning_with_kind(
        &configure,
        "lsp_binary_missing",
        "binary",
        "typescript-language-server"
    )
    .is_some());
    assert!(
        warning_with_kind(
            &configure,
            "lsp_binary_missing",
            "binary",
            "roslyn-language-server"
        )
        .is_none(),
        "should not warn for non-auto-installable file-discovered LSP: {configure:?}"
    );

    let (shutdown, stderr) = aft.stderr_output();
    assert!(shutdown.success());
    // The phases every shutdown logs; the index store adds no flush phase
    // of its own.
    for phase in [
        "begin graceful_stdin=true",
        "pending_responses_drained",
        "runtime_cleanup_start",
        "runtime_cleanup_done",
        "complete",
    ] {
        assert!(
            stderr.contains(&format!("shutdown phase={phase}")),
            "empty-PATH configure missed shutdown phase {phase}; stderr:\n{stderr}"
        );
    }
}

#[test]
fn configure_warns_for_file_discovered_auto_installable_lsp() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("app.ts"), "const x = 1;\n").unwrap();

    let path = empty_path();
    let mut aft = AftProcess::spawn_with_env(&[("PATH", path.as_os_str())]);

    let configure = aft.send(
        &json!({
            "id": "cfg-typescript-lsp-warning",
            "command": "configure",
            "harness": "opencode",
            "project_root": dir.path(),
        })
        .to_string(),
    );

    assert_eq!(
        configure["success"], true,
        "configure should succeed: {configure:?}"
    );
    let configure = aft.merge_configure_warnings(configure);
    let warning = warning_with_kind(
        &configure,
        "lsp_binary_missing",
        "binary",
        "typescript-language-server",
    )
    .expect("missing TypeScript LSP warning");
    assert_eq!(warning["server"], "typescript-language-server");

    let shutdown = aft.shutdown();
    assert!(shutdown.success());
}

#[test]
fn configure_warns_for_custom_lsp_when_auto_install_is_off() {
    let dir = tempfile::tempdir().unwrap();

    let path = empty_path();
    let mut aft = AftProcess::spawn_with_env(&[("PATH", path.as_os_str())]);

    let configure = aft.send(
        &json!({
            "id": "cfg-custom-lsp-warning",
            "command": "configure",
            "harness": "opencode",
            "project_root": dir.path(),
            "config": user_config(serde_json::json!({
                "lsp": {
                    "auto_install": false,
                    "servers": {
                        "custom-thing": {
                            "extensions": ["thing"],
                            "binary": "nonexistent-binary",
                            "args": [],
                            "root_markers": [".git"]
                        }
                    }
                }
            }))
        })
        .to_string(),
    );

    assert_eq!(
        configure["success"], true,
        "configure should succeed: {configure:?}"
    );
    let configure = aft.merge_configure_warnings(configure);
    let warning = warning_with_kind(
        &configure,
        "lsp_binary_missing",
        "binary",
        "nonexistent-binary",
    )
    .expect("missing custom LSP warning");
    assert_eq!(warning["server"], "custom-thing");

    let shutdown = aft.shutdown();
    assert!(shutdown.success());
}

#[test]
fn configure_skips_builtin_lsp_warnings_when_auto_install_disabled() {
    // Disabling automatic installation suppresses warnings for built-ins but
    // still reports explicitly configured servers that cannot be found.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("app.ts"), "const x = 1;\n").unwrap();

    let path = empty_path();
    let mut aft = AftProcess::spawn_with_env(&[("PATH", path.as_os_str())]);

    let configure = aft.send(
        &json!({
            "id": "cfg-auto-install-off",
            "command": "configure",
            "harness": "opencode",
            "project_root": dir.path(),
            "config": user_config(json!({"lsp": {
                "auto_install": false,
                "servers": {"explicit": {"extensions": ["xyz"], "binary": "aft-test-missing-lsp"}}
            }})),
        })
        .to_string(),
    );

    assert_eq!(
        configure["success"], true,
        "configure should succeed: {configure:?}"
    );
    let configure = aft.merge_configure_warnings(configure);
    let missing: Vec<_> = configure["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|warning| warning["kind"] == "lsp_binary_missing")
        .map(|warning| warning["binary"].as_str().unwrap())
        .collect();
    assert_eq!(missing, ["aft-test-missing-lsp"], "{configure:#}");

    let shutdown = aft.shutdown();
    assert!(shutdown.success());
}

#[test]
fn configure_warnings_wait_consumes_pending_frame_before_reading_stdout() {
    let mut aft = AftProcess::spawn();

    // Deterministic regression for the macOS CI race: when a push frame lands
    // on stdout before the matching configure response, `send()` queues it in
    // the helper. The later warnings wait must consume that queued frame first,
    // not block waiting for another line that will never arrive.
    aft.queue_pending_frame_for_test(json!({
        "type": "progress",
        "message": "unrelated push frame"
    }));
    aft.queue_pending_frame_for_test(json!({
        "type": "configure_warnings",
        "warnings": [{
            "kind": "lsp_binary_missing",
            "server": "custom-thing",
            "binary": "nonexistent-binary"
        }]
    }));

    let configure = aft.merge_configure_warnings(json!({
        "id": "cfg-custom-lsp-warning",
        "success": true,
        "warnings": [],
        "warnings_pending": true
    }));

    let warning = warning_with_kind(
        &configure,
        "lsp_binary_missing",
        "binary",
        "nonexistent-binary",
    )
    .expect("missing custom LSP warning from pending frame");
    assert_eq!(warning["server"], "custom-thing");
    assert_eq!(configure["warnings_pending"], false);

    let shutdown = aft.shutdown();
    assert!(shutdown.success());
}

#[test]
fn configure_accepts_custom_lsp_servers() {
    let dir = tempfile::tempdir().unwrap();
    let mut aft = AftProcess::spawn();

    let configure = aft.send(
        &json!({
            "id": "cfg-lsp-custom",
            "command": "configure",
            "harness": "opencode",
            "project_root": dir.path(),
            "config": user_config(serde_json::json!({
                "experimental": { "lsp_ty": true },
                "lsp": {
                    "disabled": ["Pyright"],
                    "servers": {
                        "tinymist": {
                            "extensions": ["typ"],
                            "binary": "tinymist",
                            "args": [],
                            "root_markers": [".git", "typst.toml"],
                            "env": {
                                "TINYMIST_FONT_PATHS": "/tmp/fonts"
                            },
                            "initialization_options": {
                                "exportPdf": "never"
                            },
                            "disabled": false
                        }
                    }
                }
            }))
        })
        .to_string(),
    );

    assert_eq!(
        configure["success"], true,
        "configure should accept custom lsp server config: {configure:?}"
    );

    let shutdown = aft.shutdown();
    assert!(shutdown.success());
}

/// A partial override of a built-in server (omitting extensions/binary to
/// inherit them) must be accepted — previously the whole `lsp` config section
/// was silently dropped when these were required.
#[test]
fn configure_accepts_partial_builtin_lsp_override() {
    let dir = tempfile::tempdir().unwrap();
    let mut aft = AftProcess::spawn();

    let configure = aft.send(
        &json!({
            "id": "cfg-lsp-partial",
            "command": "configure",
            "harness": "opencode",
            "project_root": dir.path(),
            "config": user_config(serde_json::json!({
                "lsp": {
                    "servers": {
                        "rust": {
                            "args": ["--extra-flag"]
                        }
                    }
                }
            }))
        })
        .to_string(),
    );

    assert_eq!(
        configure["success"], true,
        "partial override should configure: {configure:#}"
    );

    let shutdown = aft.shutdown();
    assert!(shutdown.success());
}

/// Configure's project applicability walk runs on its own thread. Holding the
/// walk at entry while waiting for configure's reply proves that the reply does
/// not depend on the walk completing.
#[test]
fn configure_answers_before_the_language_server_applicability_walk() {
    let temp_dir = tempfile::tempdir().expect("create fixture");
    let project = temp_dir.path().join("project");
    fs::create_dir_all(project.join("src")).expect("create project");
    fs::write(project.join("src/main.rs"), "fn main() {}\n").expect("write source");
    let signal = temp_dir.path().join("walk-started");
    let release = temp_dir.path().join("release-walk");
    let mut aft = AftProcess::spawn_with_env(&[
        (
            "AFT_TEST_APPLICABILITY_WALK_DELAY_MS",
            std::ffi::OsStr::new("120000"),
        ),
        ("AFT_TEST_APPLICABILITY_WALK_SIGNAL", signal.as_os_str()),
        ("AFT_TEST_APPLICABILITY_WALK_RELEASE", release.as_os_str()),
    ]);

    let request = json!({
        "id": "cfg-applicability-walk",
        "command": "configure",
        "harness": "opencode",
        "project_root": project,
        "config": user_config(json!({
            "indexes": { "trigram": false, "semantic": false, "callgraph": false }
        })),
    })
    .to_string();
    thread::scope(|scope| {
        let configure = scope.spawn(|| aft.send_with_timeout(&request, Duration::from_secs(30)));
        let deadline = Instant::now() + Duration::from_secs(30);
        while !signal.exists() {
            assert!(
                Instant::now() < deadline,
                "the applicability walk never started after configure"
            );
            thread::sleep(Duration::from_millis(20));
        }

        let configure = configure.join().expect("configure request thread panicked");
        assert_eq!(
            configure["success"], true,
            "configure failed: {configure:#}"
        );
        fs::write(&release, b"release").expect("release applicability walk");
    });
    let shutdown = aft.shutdown();
    assert!(shutdown.success());
}
