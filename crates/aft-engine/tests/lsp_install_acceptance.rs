#![cfg(all(unix, feature = "test-support"))]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use aft_base::executable_cache::write_executable;
use aft_base::lsp_install_state::{BindTicket, InstallerSnapshot, InstallerStateHandle};
use aft_base::subc_config::PreparedBindConfig;
use aft_engine::config::Config;
use aft_engine::config_live::{self, ConfigSources, ReloadOutcome};
use aft_engine::config_resolve::{resolve_config_onto_with_diagnostics_for_mode, ConfigMode};
use aft_engine::context::{App, AppContext};
use aft_engine::harness::Harness;
use aft_engine::lsp::manager::{ensure_file_open_unlocked, language_id_for_path, LspManager};
use aft_engine::lsp::registry::{resolve_lsp_binary, servers_for_file};
use aft_engine::test_bridge::test_storage::with_isolated_context;
use aft_engine::{LspInstallerInputs, NpmCandidate};
use aft_lsp_install::cache_paths::CachePaths;
use aft_lsp_install::digest::DigestCache;
use aft_lsp_install::http;
use aft_lsp_install::lease::PASS_WINDOW;
use aft_lsp_install::validate::NpmMetadata;
use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use serde_json::{json, Value};

const TLS: &str = "typescript-language-server";
const SDK: &str = "typescript";
const PYRIGHT: &str = "pyright";

fn now() -> DateTime<Utc> {
    "2026-03-01T00:00:00Z".parse().unwrap()
}

fn wait_until(label: &str, limit: Duration, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + limit;
    while !ready() {
        assert!(Instant::now() < deadline, "timed out waiting for {label}");
        thread::sleep(Duration::from_millis(10));
    }
}

fn await_bind(state: &InstallerStateHandle, ticket: &BindTicket) -> Arc<InstallerSnapshot> {
    let deadline = Instant::now() + Duration::from_secs(15);
    state.wait_settled(ticket, || Instant::now() < deadline);
    assert!(
        Instant::now() < deadline,
        "installer did not settle the bind"
    );
    state.snapshot()
}

fn put(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

struct Fixture {
    cache: PathBuf,
    paths: CachePaths,
    root: PathBuf,
    settings: PathBuf,
    app: Arc<App>,
    _temp: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let cache = base.join("cache");
        let root = base.join("project");
        fs::create_dir(&root).unwrap();
        aft_base::platform_tls::install_default_provider();
        let app = with_isolated_context(|| {
            App::new_with_lsp_installer_for_test(LspInstallerInputs {
                client: http::client_builder().no_proxy().build().unwrap(),
                registry: "https://127.0.0.1:1".parse().unwrap(),
                npm_candidates: vec![fixture_npm(&base.join("tool"))],
                cache_root: cache.clone(),
                github_token: None,
                lease_window: PASS_WINDOW,
                clock: Arc::new(now),
            })
            .unwrap()
        });
        Self {
            _temp: temp,
            paths: CachePaths::new(&cache),
            cache,
            root,
            settings: base.join("aft.jsonc"),
            app: Arc::new(app),
        }
    }

    fn write_settings(&self, lsp: Value) {
        put(&self.settings, &json!({"lsp": lsp}).to_string());
    }

    fn bind(&self, lsp: Value) -> (AppContext, BindTicket) {
        self.write_settings(lsp);
        let harness = Harness::Opencode;
        let prepared =
            PreparedBindConfig::read(Some(&self.settings), &self.root, &harness).unwrap();
        let mut config = Config {
            project_root: Some(self.root.clone()),
            storage_dir: Some(self.root.with_file_name("storage")),
            harness: Some(harness.clone()),
            ..Config::default()
        };
        // Configure uses the prepared tiers, but resolves defaults in the App's
        // runtime mode. The snapshot itself was prepared with daemon defaults.
        let connection = self.app.subc_connection_file();
        let diagnostics = resolve_config_onto_with_diagnostics_for_mode(
            prepared.tiers(),
            Some(&harness),
            &mut config,
            ConfigMode::from_daemon_connection(connection.as_deref()),
        );
        assert!(diagnostics.errors.is_empty(), "{:?}", diagnostics.errors);
        let ctx = AppContext::from_app(Arc::clone(&self.app), config.clone());
        config_live::stage_configure_sources(ConfigSources {
            owns_user_watch: false,
            ..ConfigSources::from_configure(
                Some(self.settings.clone()),
                &self.root,
                prepared.tiers(),
                &config,
            )
        });
        config_live::finish_configure(&ctx, true);
        self.app
            .post_lsp_install_settings(prepared.installer_read_sequence(), &config);
        let ticket = self.app.request_lsp_install(self.root.clone()).unwrap();
        (ctx, ticket)
    }

    fn seed(&self, package: &str, bin: &str, version: &str) -> PathBuf {
        let folder = self.paths.npm_bin(package);
        fs::create_dir_all(&folder).unwrap();
        let binary = folder.join(bin);
        write_executable(&binary, b"#!/bin/sh\nexit 0\n").unwrap();
        NpmMetadata {
            version: version.into(),
            installed_at: now().to_rfc3339(),
            sha256: Some(DigestCache::default().sha256(&binary).unwrap()),
        }
        .write(&self.paths.package(package))
        .unwrap();
        binary
    }

    fn wait_for_install(&self, state: &InstallerStateHandle, package: &str, version: &str) {
        wait_until(package, Duration::from_secs(10), || {
            NpmMetadata::read(&self.paths.package(package))
                .is_some_and(|meta| meta.version == version)
                && state
                    .snapshot()
                    .folders
                    .contains(&self.paths.npm_bin(package))
        });
    }
}

fn fixture_npm(tool: &Path) -> NpmCandidate {
    let npm = tool.join("node_modules/npm");
    let command = npm.join("bin/npm-cli.js");
    put(
        &npm.join("package.json"),
        r#"{"name":"npm","version":"10.1.0","bin":{"npm":"bin/npm-cli.js"}}"#,
    );
    fs::create_dir_all(command.parent().unwrap()).unwrap();
    write_executable(&command, FIXTURE_NPM.as_bytes()).unwrap();
    NpmCandidate {
        bin_dir: command.parent().unwrap().to_path_buf(),
        command,
    }
}

const FIXTURE_NPM: &str = r#"#!/bin/sh
set -eu
test "$1" = install
for request do :; done
printf '%s\n' "$request" >> install-args
while [ -e .hold-install ]; do sleep 0.02; done
mkdir -p node_modules/.bin
case "$request" in
    typescript-language-server@*)
        mkdir -p node_modules/typescript/lib
        printf '{"version":"5.8.3"}\n' > node_modules/typescript/package.json
        touch node_modules/typescript/lib/tsserver.js
        cp ../../../tool/capture-initialize.py node_modules/.bin/typescript-language-server
        ;;
    typescript@*)
        mkdir -p node_modules/typescript/lib
        printf '{"version":"%s"}\n' "${request#*@}" > node_modules/typescript/package.json
        touch node_modules/typescript/lib/tsserver.js
        printf '#!/bin/sh\nexit 0\n' > node_modules/.bin/tsserver
        chmod +x node_modules/.bin/tsserver
        ;;
    pyright@*)
        printf '#!/bin/sh\nexit 0\n' > node_modules/.bin/pyright-langserver
        chmod +x node_modules/.bin/pyright-langserver
        ;;
    bash-language-server@*)
        printf '#!/bin/sh\nexit 0\n' > node_modules/.bin/bash-language-server
        chmod +x node_modules/.bin/bash-language-server
        ;;
    *) exit 2 ;;
esac
"#;

const CAPTURE_INITIALIZE: &str = r#"#!/usr/bin/env python3
import json
import sys

reader, writer = sys.stdin.buffer, sys.stdout.buffer
while True:
    headers = {}
    for line in reader:
        if not line.strip():
            break
        key, value = line.split(b":", 1)
        headers[key.lower()] = value.strip()
    if b"content-length" not in headers:
        break
    request = json.loads(reader.read(int(headers[b"content-length"])))
    method = request.get("method")
    if method == "exit":
        break
    if "id" not in request:
        continue
    result = None
    if method == "initialize":
        with open(".initialize.json", "w") as capture:
            json.dump(request["params"]["initializationOptions"], capture)
        result = {"capabilities": {"textDocumentSync": 1}}
    body = json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}).encode()
    writer.write(b"Content-Length: %d\r\n\r\n" % len(body) + body)
    writer.flush()
"#;

#[test]
fn installer_acceptance_auto_install_off_resolves_only_valid_caches() {
    let fixture = Fixture::new();
    put(&fixture.root.join("app.ts"), "export const value = 1;");
    put(&fixture.root.join("script.sh"), "echo ok");
    let valid = fixture.seed(PYRIGHT, "pyright-langserver", "1.2.3");
    let wrong_major = fixture.seed(SDK, "tsserver", "7.0.0");
    let mismatched = fixture.seed(TLS, TLS, "4.3.4");
    fs::write(&mismatched, "changed after recording the digest").unwrap();

    let (_ctx, ticket) = fixture.bind(json!({
        "auto_install": false,
        "versions": { "bash-language-server": "1.2.3", "typescript-language-server": "4.3.4" },
    }));
    let snapshot = await_bind(&fixture.app.installer_state(), &ticket);
    assert_eq!(snapshot.folders, [fixture.paths.npm_bin(PYRIGHT)]);
    assert!(snapshot.auto_install_binaries.is_empty());
    assert!(snapshot.inflight_by_root.is_empty());
    assert_eq!(
        resolve_lsp_binary("pyright-langserver", Some(&fixture.root), &snapshot.folders),
        Some(valid),
    );
    assert!(
        wrong_major.is_file(),
        "disallowed SDK should not be published or quarantined"
    );
    assert!(
        !mismatched.exists(),
        "mismatched executable was not quarantined"
    );
    assert!(!fixture.paths.package("bash-language-server").exists());
    assert!(!fixture.cache.join("last-lsp-autoinstall.json").exists());
    assert!(!fixture.paths.package(TLS).join("install-args").exists());
}

#[test]
fn installer_acceptance_typescript_module_extensions_match_direct_selection() {
    let fixture = Fixture::new();
    let capture = fixture
        .root
        .with_file_name("tool")
        .join("capture-initialize.py");
    write_executable(&capture, CAPTURE_INITIALIZE.as_bytes()).unwrap();
    let mts = fixture.root.join("app.mts");
    put(&mts, "export const answer = 42;\n");
    let (ctx, ticket) = fixture.bind(json!({
        "disabled": ["biome", "oxlint"],
        "versions": { "typescript-language-server": "4.3.4", "typescript": "5.9.3" },
    }));
    let state = fixture.app.installer_state();
    let snapshot = await_bind(&state, &ticket);
    assert!(snapshot.folders.contains(&fixture.paths.npm_bin(TLS)));
    assert!(snapshot.folders.contains(&fixture.paths.npm_bin(SDK)));

    let config = ctx.config();
    assert!(servers_for_file(&mts, &config)
        .iter()
        .any(|server| server.kind.id_str() == "typescript"));

    put(&fixture.root.join("tsconfig.json"), "{}");
    let native = fixture.root.join("next");
    put(
        &native.join("node_modules/typescript/package.json"),
        r#"{"version":"7.0.2"}"#,
    );
    for (root, id) in [
        (&fixture.root, "typescript"),
        (&native, "typescript-native"),
    ] {
        for ext in ["ts", "mts", "cts"] {
            let file = root.join(format!("module.{ext}"));
            put(&file, "export {};\n");
            let servers = servers_for_file(&file, &config);
            let server = servers
                .iter()
                .find(|server| server.kind.id_str() == id)
                .unwrap_or_else(|| panic!("{} did not select {id}: {servers:?}", file.display()));
            assert_eq!(
                server.workspace_root_for_file_with_project_root(&file, Some(&fixture.root)),
                Some(fixture.root.clone())
            );
            assert_eq!(
                language_id_for_path(&file, None),
                "typescript",
                "{id} .{ext}"
            );
        }
    }
}

#[test]
fn installer_acceptance_typescript_sdk_wins_in_both_install_orders() {
    for (first, last) in [(TLS, SDK), (SDK, TLS)] {
        let fixture = Fixture::new();
        let capture = fixture
            .root
            .with_file_name("tool")
            .join("capture-initialize.py");
        write_executable(&capture, CAPTURE_INITIALIZE.as_bytes()).unwrap();
        let hold = fixture.paths.package(last).join(".hold-install");
        put(&hold, "");
        put(&fixture.root.join("tsconfig.json"), "{}");
        let file = fixture.root.join("app.ts");
        put(&file, "export const answer = 42;\n");

        let (ctx, _) = fixture.bind(json!({
            "disabled": ["biome", "oxlint"],
            "versions": { "typescript-language-server": "4.3.4", "typescript": "5.9.3" },
        }));
        let state = fixture.app.installer_state();
        wait_until(first, Duration::from_secs(10), || {
            !state.snapshot().folders.is_empty()
        });
        assert_eq!(state.snapshot().folders, [fixture.paths.npm_bin(first)]);
        fs::remove_file(hold).unwrap();
        wait_until(last, Duration::from_secs(10), || {
            state.snapshot().folders.len() == 2
        });
        assert!(fixture
            .paths
            .package(TLS)
            .join("node_modules/typescript/lib/tsserver.js")
            .is_file());
        assert!(!fixture.root.join("node_modules").exists());

        let manager = Mutex::new(LspManager::with_installer_state(state));
        ensure_file_open_unlocked(|| manager.lock(), &file, &ctx.config()).unwrap();
        let options: Value = serde_json::from_slice(
            &fs::read(fixture.root.join(".initialize.json")).expect("server captured initialize"),
        )
        .unwrap();
        let sdk = fixture
            .paths
            .package(SDK)
            .join("node_modules/typescript/lib/tsserver.js");
        assert_eq!(
            options["tsserver"]["path"],
            sdk.to_str().unwrap(),
            "{first} installed first"
        );
        let notes = manager.lock().runtime_notes();
        assert!(
            notes
                .iter()
                .any(|note| note.contains("TypeScript 5.9.3: AFT cache fallback")),
            "{notes:?}"
        );
        manager.lock().shutdown_all();
    }
}

#[test]
fn installer_acceptance_live_disable_ty_and_version_pin() {
    let fixture = Fixture::new();
    put(&fixture.root.join("app.ts"), "export {};");
    put(&fixture.root.join("main.py"), "print(1)");
    let pins = |pyright| {
        json!({
            "pyright": pyright, "typescript-language-server": "4.3.4", "typescript": "5.9.3",
        })
    };
    let (ctx, ticket) = fixture.bind(json!({
        "auto_install": false, "python": "ty", "versions": pins("1.2.3"),
    }));
    let state = fixture.app.installer_state();
    assert!(await_bind(&state, &ticket).folders.is_empty());

    fixture.write_settings(json!({
        "auto_install": true, "python": "ty", "disabled": ["typescript"],
        "versions": pins("1.2.3"),
    }));
    let ReloadOutcome::Reloaded {
        applied, deferred, ..
    } = config_live::reload_config_now(&ctx)
    else {
        panic!("the user file edit was not reloaded");
    };
    assert_eq!(applied, ["lsp.auto_install"]);
    assert_eq!(deferred, ["lsp.disabled"]);
    fixture.wait_for_install(&state, PYRIGHT, "1.2.3");
    let lease = fixture.cache.join("last-lsp-autoinstall.json.lock");
    wait_until("first pass to finish", Duration::from_secs(10), || {
        !lease.exists()
    });
    for package in [TLS, SDK] {
        assert!(
            !fixture.paths.package(package).exists(),
            "disabled package {package} was installed"
        );
    }

    // The injected clock has not advanced; a rebind or lease-window expiry
    // cannot account for this second pass.
    fixture.write_settings(json!({
        "auto_install": true, "python": "ty", "disabled": ["typescript"],
        "versions": pins("1.2.4"),
    }));
    let ReloadOutcome::Reloaded { applied, .. } = config_live::reload_config_now(&ctx) else {
        panic!("the version pin was not reloaded");
    };
    assert_eq!(applied, ["lsp.versions"]);
    fixture.wait_for_install(&state, PYRIGHT, "1.2.4");
    assert_eq!(
        fs::read_to_string(fixture.paths.package(PYRIGHT).join("install-args")).unwrap(),
        "pyright@1.2.3\npyright@1.2.4\n",
    );
    for package in [TLS, SDK] {
        assert!(
            !fixture.paths.package(package).exists(),
            "disabled package {package} was installed"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires outbound network and a genuine npm >= 7; run on linux,net"]
fn installer_acceptance_opt_in_live_npm_and_github() {
    let _ = env_logger::builder().is_test(true).try_init();
    let cache = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    put(&project.path().join("config.yaml"), "test: true\n");
    put(
        &project.path().join("doc.tex"),
        "\\documentclass{article}\n",
    );
    let app = App::new_with_lsp_installer_for_test(LspInstallerInputs {
        client: http::platform_client().unwrap(),
        registry: aft_lsp_install::registry::DEFAULT_REGISTRY.parse().unwrap(),
        npm_candidates: aft_lsp_install::npm_select::npm_candidates(),
        cache_root: cache.path().into(),
        github_token: None,
        lease_window: PASS_WINDOW,
        clock: Arc::new(|| std::time::SystemTime::now().into()),
    })
    .unwrap();
    app.post_lsp_install_settings(1, &Config::default());
    let ticket = app
        .request_lsp_install(project.path().canonicalize().unwrap())
        .unwrap();
    let state = app.installer_state();
    await_bind(&state, &ticket);
    let paths = CachePaths::new(cache.path());
    let npm = paths.npm_bin("yaml-language-server");
    let github = paths.github_bin("texlab");
    wait_until(
        "yaml-language-server (npm) and texlab (GitHub)",
        Duration::from_secs(240),
        || {
            let folders = &state.snapshot().folders;
            folders.contains(&npm) && folders.contains(&github)
        },
    );
    assert!(npm.join("yaml-language-server").is_file());
    assert!(github.join("texlab").is_file());
}
