use super::*;
use crate::inspect::test_support::{
    set_after_typescript_reply_for_test, set_next_typescript_probe_time_for_test,
    DiagnosticsFixture,
};
use crate::lsp::manager::{expected_server_keys_for_file, settled_lsp};
use crate::parser::SymbolCache;
use std::io::Write;
use std::os::unix::fs::symlink;
use std::sync::RwLock;

fn pinned_ts5_modules(test: &str) -> Option<PathBuf> {
    let modules = std::env::var_os("AFT_TEST_TS5_NODE_MODULES").map(PathBuf::from);
    if modules.is_none() {
        assert!(
            std::env::var_os("AFT_TEST_REQUIRE_TS5").is_none(),
            "AFT_TEST_REQUIRE_TS5 is set but AFT_TEST_TS5_NODE_MODULES is missing; run scripts/install-typescript-test-servers.sh"
        );
        let _ = writeln!(
            std::io::stderr().lock(),
            "SKIP {test}: pinned ts5/node_modules not configured"
        );
    }
    modules
}

#[test]
fn scoped_typescript_refreshes_after_install_and_type_generation() {
    let Some(modules) =
        pinned_ts5_modules("scoped_typescript_refreshes_after_install_and_type_generation")
    else {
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

    let ts = ScopedTypescript::start(&root, &file, &modules);
    let before = ts.inspect();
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
    let after = ts.inspect();
    assert_eq!(after["coverage"]["authoritative"], 1, "{after:#}");
    assert_eq!(
        after["errors"], 0,
        "stale TypeScript diagnostics: {after:#}"
    );

    let reread_epoch = ts.refresh_epoch();
    assert_eq!(ts.inspect()["errors"], 0);
    assert_eq!(
        ts.refresh_epoch(),
        reread_epoch,
        "unchanged inputs must not trigger another project reload"
    );
}

#[test]
fn scoped_typescript_refreshes_a_nested_config_with_generated_worker_types() {
    let Some(modules) = pinned_ts5_modules(
        "scoped_typescript_refreshes_a_nested_config_with_generated_worker_types",
    ) else {
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    link_sdk(&root, &modules);
    let worker = root.join("workers/models");
    let tests = worker.join("test");
    let generated = worker.join("generated");
    std::fs::create_dir_all(&tests).unwrap();
    std::fs::create_dir(&generated).unwrap();
    // TypeScript resolves inherited `types` from the consuming config in test/.
    std::fs::write(
        worker.join("tsconfig.worker.json"),
        r#"{
            "compilerOptions":{"lib":["ES2022"],"types":["../generated/worker-configuration.d.ts"]},
            "watchOptions":{"excludeDirectories":["**"],"excludeFiles":["**/*.d.ts"]}
        }"#,
    )
    .unwrap();
    std::fs::write(
        tests.join("tsconfig.json"),
        r#"{"extends":"../tsconfig.worker.json","include":["*.ts"]}"#,
    )
    .unwrap();
    let file = tests.join("fleet-keys.test.ts");
    std::fs::write(
        &file,
        "declare const env: Env;\nexport const state = [new TextEncoder(), env.MODELS_DB];\n",
    )
    .unwrap();
    let ts = ScopedTypescript::start(&root, &file, &modules);
    let before = ts.inspect();
    assert_eq!(before["coverage"]["authoritative"], 1, "{before:#}");
    assert!(
        before
            .to_string()
            .contains("Cannot find name 'TextEncoder'"),
        "{before:#}"
    );
    let before_generation = ts.refresh_epoch();

    std::fs::write(
        generated.join("worker-configuration.d.ts"),
        "declare class TextEncoder {}\ninterface Env { MODELS_DB: string; }\n",
    )
    .unwrap();
    let after = ts.inspect();
    assert_eq!(after["coverage"]["authoritative"], 1, "{after:#}");
    assert_eq!(after["errors"], 0, "{after:#}");
    let refreshed = ts.refresh_epoch();
    assert!(
        refreshed > before_generation,
        "the generated types must refresh the project"
    );

    std::fs::write(
        &file,
        "declare const env: Env;\nexport const state: number = env.MODELS_DB;\nexport const encoder = new TextEncoder();\n",
    )
    .unwrap();
    let edited = ts.inspect();
    assert_eq!(edited["coverage"]["authoritative"], 1, "{edited:#}");
    assert_eq!(edited["errors"], 1, "{edited:#}");
    assert!(edited.to_string().contains("not assignable"), "{edited:#}");
    assert_eq!(
        ts.refresh_epoch(),
        refreshed,
        "editing the document does not change project inputs"
    );
}

#[test]
fn scoped_typescript_handles_bom_in_owning_and_extended_configs() {
    let Some(modules) =
        pinned_ts5_modules("scoped_typescript_handles_bom_in_owning_and_extended_configs")
    else {
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    link_sdk(&root, &modules);
    std::fs::create_dir(root.join("configs")).unwrap();
    std::fs::create_dir(root.join("generated")).unwrap();
    std::fs::write(
        root.join("tsconfig.json"),
        "\u{feff}{\"extends\":\"./configs/base.json\",\"include\":[\"*.ts\",],}",
    )
    .unwrap();
    std::fs::write(
        root.join("configs/base.json"),
        concat!(
            "\u{feff}",
            r#"{
                "compilerOptions":{"lib":["ES2022",],"types":["./generated/runtime.d.ts",],},
                "watchOptions":{"excludeDirectories":["**"],"excludeFiles":["**/*.d.ts"]},
            }"#,
        ),
    )
    .unwrap();
    let file = root.join("index.ts");
    std::fs::write(&file, "export const name = (req: Request) => req.name;\n").unwrap();
    let ts = ScopedTypescript::start(&root, &file, &modules);
    let before = ts.inspect();
    assert_eq!(before["coverage"]["authoritative"], 1, "{before:#}");
    assert!(
        before.to_string().contains("Cannot find name 'Request'"),
        "{before:#}"
    );
    let epoch = ts.refresh_epoch();

    std::fs::write(
        root.join("generated/runtime.d.ts"),
        "interface Request { name: string; }\n",
    )
    .unwrap();
    let after = ts.inspect();
    assert_eq!(after["coverage"]["authoritative"], 1, "{after:#}");
    assert_eq!(after["errors"], 0, "{after:#}");
    assert!(
        ts.refresh_epoch() > epoch,
        "the inherited declaration must be tracked"
    );
}

#[test]
fn scoped_typescript_reuses_config_with_unicode_whitespace() {
    let Some(modules) =
        pinned_ts5_modules("scoped_typescript_reuses_config_with_unicode_whitespace")
    else {
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    link_sdk(&root, &modules);
    std::fs::write(
        root.join("tsconfig.json"),
        "{\u{a0}\"compilerOptions\":{\"strict\":true},\"include\":[\"index.ts\"]}",
    )
    .unwrap();
    let file = root.join("index.ts");
    std::fs::write(&file, "export function print(value) { return value; }\n").unwrap();
    let ts = ScopedTypescript::start(&root, &file, &modules);
    let first = ts.inspect();
    assert_eq!(first["coverage"]["authoritative"], 1, "{first:#}");
    assert!(
        first.to_string().contains("implicitly has an 'any' type"),
        "{first:#}"
    );
    let epoch = ts.refresh_epoch();

    let second = ts.inspect();
    assert_eq!(second["coverage"]["authoritative"], 1, "{second:#}");
    assert_eq!(second["errors"], 1, "{second:#}");
    assert_eq!(
        ts.refresh_epoch(),
        epoch,
        "Unicode whitespace should not make this config opaque"
    );
}

#[test]
fn scoped_typescript_reloads_for_types_in_an_opaque_extended_config() {
    let Some(modules) =
        pinned_ts5_modules("scoped_typescript_reloads_for_types_in_an_opaque_extended_config")
    else {
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    link_sdk(&root, &modules);
    std::fs::create_dir(root.join("configs")).unwrap();
    std::fs::create_dir(root.join("generated")).unwrap();
    std::fs::write(
        root.join("tsconfig.json"),
        r#"{"extends":"./configs/base.json","include":["*.ts"]}"#,
    )
    .unwrap();
    // tsserver reads UTF-16LE. The input probe cannot extract paths from it.
    let parent = r#"{
        "compilerOptions":{"lib":["ES2022"],"types":["./generated/runtime.d.ts"]},
        "watchOptions":{"excludeDirectories":["**"],"excludeFiles":["**/*.d.ts"]}
    }"#;
    let parent = std::iter::once(0xfeffu16)
        .chain(parent.encode_utf16())
        .flat_map(u16::to_le_bytes)
        .collect::<Vec<_>>();
    std::fs::write(root.join("configs/base.json"), parent).unwrap();
    let file = root.join("index.ts");
    std::fs::write(&file, "export const name = (req: Request) => req.name;\n").unwrap();
    let ts = ScopedTypescript::start(&root, &file, &modules);
    let before = ts.inspect();
    assert_eq!(before["coverage"]["authoritative"], 1, "{before:#}");
    assert!(
        before.to_string().contains("Cannot find name 'Request'"),
        "{before:#}"
    );
    let epoch = ts.refresh_epoch();

    std::fs::write(
        root.join("generated/runtime.d.ts"),
        "interface Request { name: string; }\n",
    )
    .unwrap();
    let after = ts.inspect();
    assert_eq!(after["coverage"]["authoritative"], 1, "{after:#}");
    assert_eq!(after["errors"], 0, "{after:#}");
    let refreshed = ts.refresh_epoch();
    assert!(
        refreshed > epoch,
        "an opaque parent must not be a reload baseline"
    );

    let unchanged = ts.inspect();
    assert_eq!(unchanged["coverage"]["authoritative"], 1, "{unchanged:#}");
    assert_eq!(unchanged["errors"], 0, "{unchanged:#}");
    assert!(
        ts.refresh_epoch() > refreshed,
        "opaque inputs require a reload on every warm inspect"
    );
}

#[test]
fn scoped_typescript_4_refreshes_warm_project_after_type_generation() {
    check_warm_typescript_4_refresh(
        "scoped_typescript_4_refreshes_warm_project_after_type_generation",
        false,
    );
}

#[test]
fn scoped_typescript_refreshes_a_configured_server_with_an_unknown_sdk_version() {
    check_warm_typescript_4_refresh(
        "scoped_typescript_refreshes_a_configured_server_with_an_unknown_sdk_version",
        true,
    );
}

fn check_warm_typescript_4_refresh(test: &str, configured: bool) {
    let Some(bridge) = pinned_ts5_modules(test) else {
        return;
    };
    let Some(ts4) = std::env::var_os("AFT_TEST_TS4_NODE_MODULES").map(PathBuf::from) else {
        let _ = writeln!(
            std::io::stderr().lock(),
            "SKIP {test}: pinned ts4/node_modules not configured"
        );
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    link_sdk(&root, &ts4);
    std::fs::write(
        root.join("tsconfig.json"),
        r#"{"compilerOptions":{"lib":["ES2022"]},"include":["*.ts"],"watchOptions":{"excludeDirectories":["**"],"excludeFiles":["**/*.d.ts"]}}"#,
    )
    .unwrap();
    let file = root.join("index.ts");
    std::fs::write(&file, "export const name = (req: Request) => req.name;\n").unwrap();
    let ts = if configured {
        let server = crate::config::UserServerDef {
            id: "typescript".into(),
            binary: bridge
                .join(".bin/typescript-language-server")
                .to_str()
                .unwrap()
                .into(),
            args: vec!["--stdio".into()],
            initialization_options: Some(serde_json::json!({
                "tsserver": {"path": ts4.join("typescript/lib/tsserver.js")}
            })),
            ..Default::default()
        };
        ScopedTypescript::with_config(
            &root,
            &file,
            &bridge,
            Config {
                lsp_servers: vec![server],
                ..Config::default()
            },
        )
    } else {
        ScopedTypescript::new(&root, &file, &bridge)
    };
    let version = (!configured).then(|| "4.9.5".into());
    assert_eq!(ts.key.kind, ServerKind::TypeScript(version));
    let started = settled_lsp(&mut ts.ctx.lsp(), |lsp| {
        lsp.ensure_server_for_file(&file, &ts.snapshot.config)
    });
    assert!(started.contains(&ts.key), "{started:?}");
    let before = ts.inspect();
    assert_eq!(before["coverage"]["authoritative"], 1, "{before:#}");
    assert_eq!(before["errors"], 1, "{before:#}");
    assert!(
        before.to_string().contains("Cannot find name 'Request'"),
        "{before:#}"
    );

    ts.open(&file);
    let epoch = ts.refresh_epoch();
    std::fs::write(
        root.join("worker-configuration.d.ts"),
        "interface Request { name: string; }\n",
    )
    .unwrap();
    let after = ts.inspect();
    assert_eq!(after["coverage"]["authoritative"], 1, "{after:#}");
    assert_eq!(after["errors"], 0, "{after:#}");
    assert!(
        ts.refresh_epoch() > epoch,
        "the warm TypeScript project must reload"
    );
}

#[test]
fn scoped_typescript_does_not_reload_unchanged_large_install() {
    let Some(modules) =
        pinned_ts5_modules("scoped_typescript_does_not_reload_unchanged_large_install")
    else {
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let install = root.join("node_modules");
    std::fs::create_dir(&install).unwrap();
    symlink(modules.join("typescript"), install.join("typescript")).unwrap();
    for i in 0..4_999 {
        let name = if i < 5 {
            format!("@scope{i:04}")
        } else {
            format!("package{i:04}")
        };
        std::fs::create_dir(install.join(name)).unwrap();
    }
    std::fs::write(root.join("tsconfig.json"), r#"{"include":["index.ts"]}"#).unwrap();
    let file = root.join("index.ts");
    std::fs::write(&file, "export const value = 42;\n").unwrap();

    let ts = ScopedTypescript::start(&root, &file, &modules);
    assert_eq!(ts.key.kind, ServerKind::TypeScript(Some("5.9.3".into())));
    let inspect = || {
        // Check the production entry and metadata limits, not how long CI
        // takes to schedule two directory walks on a loaded runner.
        set_next_typescript_probe_time_for_test(Duration::from_secs(5));
        ts.inspect()
    };
    let first = inspect();
    assert_eq!(first["coverage"]["authoritative"], 1, "{first:#}");
    let epoch = ts.refresh_epoch();
    assert!(
        epoch > 0,
        "the first inspect must establish a refreshed baseline"
    );
    let second = inspect();
    assert_eq!(
        ts.refresh_epoch(),
        epoch,
        "unchanged inputs with 5,000 direct module entries must not trigger a second reload: {second:#}"
    );
    assert_eq!(second["coverage"]["authoritative"], 1, "{second:#}");
    assert_eq!(second["errors"], 0, "{second:#}");
}

#[test]
fn scoped_typescript_keeps_authority_with_many_literal_source_files() {
    let Some(modules) =
        pinned_ts5_modules("scoped_typescript_keeps_authority_with_many_literal_source_files")
    else {
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    link_sdk(&root, &modules);
    std::fs::create_dir(root.join("src")).unwrap();
    std::fs::create_dir(root.join("generated")).unwrap();
    let file = root.join("src/file-0.ts");
    let mut files = Vec::new();
    for i in 0..600 {
        let name = format!("src/file-{i}.ts");
        std::fs::write(
            root.join(&name),
            "export const value: Env = { ready: true };\n",
        )
        .unwrap();
        files.push(name);
    }
    let declaration = "generated/worker-configuration.d.ts";
    std::fs::write(
        root.join(declaration),
        "interface Env { ready: boolean; }\n",
    )
    .unwrap();
    files.push(declaration.to_owned());
    std::fs::write(
        root.join("tsconfig.json"),
        serde_json::json!({ "files": files }).to_string(),
    )
    .unwrap();

    let ts = ScopedTypescript::start(&root, &file, &modules);
    let first = ts.inspect();
    let epoch = ts.refresh_epoch();
    let second = ts.inspect();
    assert_eq!(second["coverage"]["authoritative"], 1, "{second:#}");
    assert_eq!(second["errors"], 0, "{second:#}");
    assert_eq!(first["coverage"]["authoritative"], 1, "{first:#}");
    assert!(
        epoch > 0,
        "the already-open project must establish a baseline"
    );
    assert_eq!(
        ts.refresh_epoch(),
        epoch,
        "an unchanged project must not reload"
    );
}

#[test]
fn scoped_typescript_is_incomplete_when_inputs_change_during_analysis() {
    let Some(modules) =
        pinned_ts5_modules("scoped_typescript_is_incomplete_when_inputs_change_during_analysis")
    else {
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    link_sdk(&root, &modules);
    std::fs::write(
        root.join("tsconfig.json"),
        r#"{"compilerOptions":{"lib":["ES2022"]},"include":["*.ts"],"watchOptions":{"excludeDirectories":["**"]}}"#,
    )
    .unwrap();
    let file = root.join("index.ts");
    std::fs::write(&file, "export const name = (req: Request) => req.name;\n").unwrap();
    let ts = ScopedTypescript::start(&root, &file, &modules);
    let before = ts.inspect();
    assert_eq!(before["coverage"]["authoritative"], 1, "{before:#}");
    assert_eq!(before["errors"], 1, "{before:#}");

    // Generate the declaration after tsserver replied, before inspect accepts the report.
    let declaration = root.join("worker-configuration.d.ts");
    set_after_typescript_reply_for_test(move || {
        std::fs::write(declaration, "interface Request { name: string; }\n").unwrap();
    });
    let changed = ts.inspect();
    assert_eq!(
        changed["coverage"]["authoritative"], 0,
        "inputs changed while the report was in flight: {changed:#}"
    );
    assert_eq!(changed["complete"], false, "{changed:#}");
    let after = ts.inspect();
    assert_eq!(after["coverage"]["authoritative"], 1, "{after:#}");
    assert_eq!(after["errors"], 0, "{after:#}");
}

#[test]
fn scoped_typescript_is_incomplete_when_membership_is_queued_during_analysis() {
    let Some(modules) = pinned_ts5_modules(
        "scoped_typescript_is_incomplete_when_membership_is_queued_during_analysis",
    ) else {
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    link_sdk(&root, &modules);
    let src = root.join("src");
    std::fs::create_dir(&src).unwrap();
    std::fs::write(
        root.join("tsconfig.json"),
        r#"{"include":["src"],"watchOptions":{"excludeDirectories":["**"],"excludeFiles":["**/member.ts"]}}"#,
    )
    .unwrap();
    let file = src.join("index.ts");
    std::fs::write(&file, "export { member } from './member';\n").unwrap();
    let ts = ScopedTypescript::start(&root, &file, &modules);
    let before = ts.inspect();
    assert_eq!(before["coverage"]["authoritative"], 1, "{before:#}");
    assert_eq!(before["errors"], 1, "{before:#}");
    assert!(
        before.to_string().contains("Cannot find module"),
        "{before:#}"
    );

    let member = src.join("member.ts");
    let pending = ts.ctx.lsp().pending_change_slot();
    set_after_typescript_reply_for_test(move || {
        std::fs::write(&member, "export const member = true;\n").unwrap();
        // Keep the notification queued until the inspect reader drains it.
        pending.queue_typescript_project_membership_for_test(member);
    });
    let changed = ts.inspect();
    assert_eq!(changed["coverage"]["authoritative"], 0, "{changed:#}");
    assert_eq!(changed["complete"], false, "{changed:#}");
    let after = ts.inspect();
    assert_eq!(after["coverage"]["authoritative"], 1, "{after:#}");
    assert_eq!(after["errors"], 0, "{after:#}");
}

#[test]
fn scoped_typescript_remembers_two_projects_on_one_server() {
    let Some(modules) =
        pinned_ts5_modules("scoped_typescript_remembers_two_projects_on_one_server")
    else {
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    link_sdk(&root, &modules);
    let create_project = |name| {
        let project = root.join(name);
        std::fs::create_dir(&project).unwrap();
        std::fs::write(project.join("tsconfig.json"), r#"{"include":["index.ts"]}"#).unwrap();
        let file = project.join("index.ts");
        std::fs::write(&file, "export const value = 42;\n").unwrap();
        file
    };
    let first = create_project("first");
    let second = create_project("second");
    let ts = ScopedTypescript::start(&root, &first, &modules);
    assert!(expected_server_keys_for_file(&second, &ts.snapshot.config).contains(&ts.key));
    let second_scope = JobScope::from_roots(root.clone(), vec![second]);
    assert_eq!(ts.inspect()["coverage"]["authoritative"], 1);
    assert_eq!(
        ts.inspect_scope(&second_scope)["coverage"]["authoritative"],
        1
    );
    let epoch = ts.refresh_epoch();

    assert_eq!(ts.inspect()["coverage"]["authoritative"], 1);
    assert_eq!(
        ts.inspect_scope(&second_scope)["coverage"]["authoritative"],
        1
    );
    assert_eq!(
        ts.refresh_epoch(),
        epoch,
        "alternating between verified projects must not reload the shared server"
    );
}

fn link_sdk(root: &Path, modules: &Path) {
    let install = root.join("node_modules");
    std::fs::create_dir(&install).unwrap();
    symlink(modules.join("typescript"), install.join("typescript")).unwrap();
}

struct ScopedTypescript {
    ctx: DiagnosticsFixture,
    key: ServerKey,
    snapshot: InspectSnapshot,
    scope: JobScope,
}

impl ScopedTypescript {
    fn start(root: &Path, file: &Path, modules: &Path) -> Self {
        let ts = Self::new(root, file, modules);
        // Open the file first so inspect reuses the server's existing project state.
        ts.open(file);
        ts
    }

    fn new(root: &Path, file: &Path, modules: &Path) -> Self {
        Self::with_config(root, file, modules, Config::default())
    }

    fn with_config(root: &Path, file: &Path, modules: &Path, mut config: Config) -> Self {
        config.project_root = Some(root.to_owned());
        config
            .disabled_lsp
            .extend(["biome".into(), "oxlint".into()]);
        let key = expected_server_keys_for_file(file, &config)
            .into_iter()
            .find(|key| matches!(key.kind, ServerKind::TypeScript(_)))
            .unwrap();
        let ctx = DiagnosticsFixture::default();
        if config.lsp_servers.is_empty() {
            ctx.lsp().override_binary(
                key.kind.clone(),
                modules.join(".bin/typescript-language-server"),
            );
        }
        Self {
            ctx,
            key,
            snapshot: InspectSnapshot::new(
                root.to_owned(),
                root.join(".aft"),
                Arc::new(config),
                Arc::new(RwLock::new(SymbolCache::new())),
            ),
            scope: JobScope::from_roots(root.to_owned(), vec![file.to_owned()]),
        }
    }

    fn open(&self, file: &Path) {
        let opened = settled_lsp(&mut self.ctx.lsp(), |lsp| {
            lsp.ensure_file_open(file, &self.snapshot.config)
        })
        .unwrap();
        assert!(opened.server_keys.contains(&self.key), "{opened:?}");
    }

    fn inspect(&self) -> Value {
        self.inspect_scope(&self.scope)
    }

    fn inspect_scope(&self, scope: &JobScope) -> Value {
        run_diagnostics_category(
            &self.ctx,
            &self.snapshot,
            scope,
            true,
            None,
            false,
            &[],
            &[],
            std::slice::from_ref(&self.key),
            &[],
            Some(Instant::now() + Duration::from_secs(15)),
            Vec::new(),
            true,
        )
        .payload()
        .expect("scoped diagnostics should return a payload")
        .clone()
    }

    fn refresh_epoch(&self) -> u64 {
        self.ctx
            .lsp()
            .typescript_refresh_epoch_for_test(&self.key)
            .unwrap()
    }
}
