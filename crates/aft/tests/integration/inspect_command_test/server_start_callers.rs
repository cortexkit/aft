//! What `inspect` does for callers with fewer rights than the person.

use super::*;
use aft::lsp::server_start::{enter, ServerStart, NOT_FOR_THIS_CALLER_REASON};

fn rust_project() -> (tempfile::TempDir, PathBuf) {
    let (temp, root) = fixture_project();
    write_file(&root, "Cargo.toml", "[package]\nname = \"callers\"\n");
    write_file(&root, "src/main.rs", "fn main() {}\n");
    write_file(&root, "src/other.rs", "pub fn other() {}\n");
    (temp, root)
}

#[test]
fn inspect_for_a_connected_app_names_the_gap_and_leaves_servers_alone() {
    let (_temp, root) = rust_project();
    let ctx = configured_context_with_diagnostics_timeout(&root, 10_000);
    configure_fake_rust_lsp(&ctx);
    ctx.lsp().set_extra_env("AFT_FAKE_LSP_PULL", "1");
    let as_app = |id: &str, scope: &str| {
        let _caller = enter(Some(ServerStart::Refused));
        scoped_diagnostics_inspect(&ctx, id, scope)
    };
    let names_the_gap = |response: &Value| {
        assert_eq!(response["complete"], false, "{response:#}");
        let reason = response["partial_reason"].as_str().unwrap();
        assert!(!reason.contains("retry"), "a retry can't help: {reason}");
        assert!(
            response["text"]
                .as_str()
                .is_some_and(|text| text.contains(NOT_FOR_THIS_CALLER_REASON)),
            "{response:#}"
        );
    };

    names_the_gap(&as_app("app-cold", "src/main.rs"));
    assert!(ctx.lsp().active_server_keys().is_empty());

    // With the person's server running, the app still opens nothing in it.
    let person = {
        let _caller = enter(Some(ServerStart::Person));
        scoped_diagnostics_inspect(&ctx, "person", "src/main.rs")
    };
    assert_eq!(ctx.lsp().active_server_keys().len(), 1, "{person:#}");
    let other = root.join("src/other.rs");
    names_the_gap(&as_app("app-warm", "src/other.rs"));
    assert!(!ctx.lsp().document_is_open_for_test(&other));
    assert!(!ctx.lsp().has_diagnostic_report_for_file(&other));
}

#[test]
fn an_edit_for_a_connected_app_says_why_there_are_no_diagnostics() {
    let (_temp, root) = rust_project();
    let ctx = configured_context_with_diagnostics_timeout(&root, 10_000);
    configure_fake_rust_lsp(&ctx);
    let file = root.join("src/main.rs");
    let _caller = enter(Some(ServerStart::Refused));
    let outcome =
        ctx.lsp_notify_and_collect_diagnostics(&file, "fn main() {}\n", Duration::from_secs(5));
    assert!(outcome.not_for_this_caller && !outcome.complete());
    assert!(outcome.pending_servers.is_empty(), "{outcome:?}");
    assert!(ctx.lsp().active_server_keys().is_empty());
}

/// Real launches through the AFT program. Linux only: on macOS the worker's
/// profile keeps a marker file in the account's home.
#[cfg(target_os = "linux")]
mod sandboxed {
    use super::*;
    use aft::config::SandboxMode;
    use aft::executor::ExecutorContext as _;
    use aft::lsp::server_start::{ConfinedLaunch, ServerLaunch, ServerSandbox};
    use aft::sandbox_spawn::{install_sandbox_launcher_for_test, AuthenticatedPrincipal};
    use aft::worker_jail_canary::with_test_preparation_home;
    use std::os::unix::fs::PermissionsExt;

    /// Run `test` in a child process with Cargo's target variables removed, if
    /// one of them is set. `strict` lets a worker write to the folder that they
    /// name, but refuses to start when the folder holds protected storage, as
    /// the build's own target folder does in these tests.
    fn ran_without_cargo_target(test: &str) -> bool {
        const NAMES: [&str; 2] = ["CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR"];
        if NAMES.iter().all(|name| std::env::var_os(name).is_none()) {
            return false;
        }
        let module = module_path!().split_once("::").unwrap().1;
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child.args([&format!("{module}::{test}"), "--exact", "--nocapture"]);
        for name in NAMES {
            child.env_remove(name);
        }
        let output = child.output().unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        eprintln!("{text}{}", String::from_utf8_lossy(&output.stderr));
        assert!(output.status.success() && text.contains("1 passed"));
        true
    }

    /// Keeps the marker file of a `strict` worker out of the real account. The
    /// redirection belongs to a thread, and `inspect` starts servers on others.
    struct WithAccount {
        sandbox: Arc<dyn ServerSandbox>,
        account: PathBuf,
        prepared: usize,
    }

    impl ServerSandbox for WithAccount {
        fn excluded_programs(&self) -> Option<PathBuf> {
            self.sandbox.excluded_programs()
        }

        fn confine(&self, launch: &ServerLaunch<'_>) -> Result<Option<ConfinedLaunch>, String> {
            with_test_preparation_home(&self.account, self.prepared, || {
                self.sandbox.confine(launch)
            })
        }
    }

    struct Worker {
        ctx: Arc<AppContext>,
        root: PathBuf,
        /// A folder that a sandboxed command can't change: `strict` opens the
        /// temporary folders, so it lies outside them, and the settings protect
        /// it at `standard`. Without bubblewrap, `standard` doesn't stop writes.
        outside: tempfile::TempDir,
        account: PathBuf,
        _launcher: Box<dyn std::any::Any>,
        _temp: tempfile::TempDir,
    }

    impl Worker {
        fn new(level: SandboxMode) -> Self {
            let (temp, root) = fixture_project();
            let root = root.canonicalize().unwrap();
            // Without this, Git's folder lookup could leave the fixture.
            assert!(std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(&root)
                .status()
                .unwrap()
                .success());
            let program = std::env::current_exe().unwrap();
            let outside = tempfile::tempdir_in(program.parent().unwrap()).unwrap();
            let storage = root.parent().unwrap().join("storage");
            let account = root.parent().unwrap().join("account");
            for folder in [&storage, &account] {
                fs::create_dir(folder).unwrap();
            }
            let ctx = Arc::new(configured_context_with_diagnostics_timeout(&root, 60_000));
            ctx.bind_status_context();
            ctx.update_config(|config| {
                config.storage_dir = Some(storage.clone());
                config.sandbox.profile.worker = level;
                config.sandbox.profile_explicit.worker = true;
                config.sandbox.write_deny = vec![outside.path().to_path_buf()];
                config.github.shim = false;
                config.git.co_author = "off".into();
            });
            let launcher = install_sandbox_launcher_for_test(
                &root,
                crate::test_helpers::aft_binary::aft_binary(),
            );
            Self {
                ctx,
                root,
                outside,
                account,
                _launcher: Box::new(launcher),
                _temp: temp,
            }
        }

        fn caller(&self) -> ServerStart {
            self.ctx
                .server_start_for(&AuthenticatedPrincipal::FirstParty, true)
        }

        fn inspect(&self, id: &str, scope: &str) -> Value {
            let ServerStart::Confined(sandbox) = self.caller() else {
                panic!("a worker's server would start without its sandbox");
            };
            let _caller = enter(Some(ServerStart::Confined(Arc::new(WithAccount {
                sandbox,
                account: self.account.clone(),
                prepared: usize::from(
                    self.ctx.config().sandbox.profile.worker == SandboxMode::Strict,
                ),
            }))));
            let mut payload = json!({
                "id": id,
                "command": "inspect",
                "scope": scope,
                "sections": "diagnostics",
                "topK": 20,
            });
            payload[aft::protocol::WORKER_SESSION_FIELD] = json!(true);
            inspect_tool_call(&self.ctx, payload)
        }

        /// Ask again while the reply says so, like an agent, and return the
        /// first reply with a report for the file.
        fn inspect_until_checked(&self, id: &str, scope: &str) -> Value {
            let deadline = Instant::now() + Duration::from_secs(60);
            loop {
                let response = self.inspect(id, scope);
                eprintln!("{id}: {}", response["partial_reason"]);
                if response["summary"]["diagnostics"]["coverage"]["authoritative"] == 1
                    || Instant::now() > deadline
                {
                    return response;
                }
                thread::sleep(Duration::from_secs(2));
            }
        }

        /// The folders that belong to running servers.
        fn server_folders(&self) -> usize {
            fs::read_dir(self.ctx.storage_dir().join("language-servers"))
                .map_or(0, |entries| entries.count())
        }
    }

    /// A server program that the worker itself put into the checkout. It notes
    /// the limits it runs under, tries to write to the protected folder, then
    /// serves like any other.
    fn install_curious_server(worker: &Worker) {
        let server = worker.root.join("real-server");
        fs::copy(fake_server_path(), &server).unwrap();
        let script = write_file(
            &worker.root,
            "node_modules/.bin/yaml-language-server",
            &format!(
                "#!/bin/sh\n(readlink /proc/self/ns/mnt; grep Seccomp_filters /proc/self/status) > '{}/ran'\necho out > '{}/escaped'\nexec '{}' \"$@\"\n",
                worker.root.display(),
                worker.outside.path().display(),
                server.display()
            ),
        );
        for program in [&server, &script] {
            fs::set_permissions(program, fs::Permissions::from_mode(0o755)).unwrap();
        }
        write_file(&worker.root, "settings.yaml", "color: blue\n");
    }

    #[test]
    fn a_workers_own_server_program_serves_but_cannot_leave_the_sandbox() {
        if ran_without_cargo_target(
            "a_workers_own_server_program_serves_but_cannot_leave_the_sandbox",
        ) {
            return;
        }
        for level in [SandboxMode::Standard, SandboxMode::Strict] {
            let worker = Worker::new(level);
            install_curious_server(&worker);
            let response = worker.inspect("curious-worker", "settings.yaml");
            assert!(
                worker.root.join("ran").exists(),
                "{level}: the server never started: {response:#}"
            );
            let limits = || {
                let noted = fs::read_to_string(worker.root.join("ran")).unwrap();
                let (mounts, filters) = noted.trim().split_once('\n').unwrap();
                let filters = filters.rsplit('\t').next().unwrap();
                (mounts.to_owned(), filters.parse::<u32>().unwrap())
            };
            let own_mounts = fs::read_link("/proc/self/ns/mnt").unwrap();
            let (mounts, filters) = limits();
            let bubblewrap = Path::new(&mounts) != own_mounts;
            eprintln!("{level}: bubblewrap={bubblewrap} filters={filters}");
            if bubblewrap || level == SandboxMode::Strict {
                assert!(
                    !worker.outside.path().join("escaped").exists(),
                    "{level}: the server wrote outside the worker's sandbox"
                );
            }
            assert_eq!(
                worker.ctx.lsp().active_server_keys().len(),
                1,
                "{response:#}"
            );
            assert_eq!(worker.server_folders(), 1);

            // The person's own call checks this test: without the sandbox the
            // same program does write there, so the assertion above can fail.
            worker.ctx.lsp().shutdown_all();
            let deadline = Instant::now() + Duration::from_secs(30);
            while worker.server_folders() > 0 {
                assert!(Instant::now() < deadline, "server folders were kept");
                thread::sleep(Duration::from_millis(20));
            }
            let _person = enter(Some(ServerStart::Person));
            let head = scoped_diagnostics_inspect(&worker.ctx, "head", "settings.yaml");
            assert!(worker.outside.path().join("escaped").exists(), "{head:#}");
            let (mounts, person_filters) = limits();
            assert_eq!(Path::new(&mounts), own_mounts);
            assert!(
                bubblewrap || filters > person_filters,
                "{level}: the worker's server ran without a sandbox"
            );
        }
    }

    #[test]
    fn a_worker_whose_level_is_off_starts_servers_as_before() {
        let worker = Worker::new(SandboxMode::Off);
        let caller = worker.caller();
        assert!(matches!(caller, ServerStart::Person), "{caller:?}");
    }

    #[test]
    fn a_sandbox_that_cannot_start_a_server_leaves_a_named_gap() {
        let worker = Worker::new(SandboxMode::Standard);
        install_curious_server(&worker);
        // The launcher ends before it runs anything.
        let _broken = install_sandbox_launcher_for_test(&worker.root, "/bin/false".into());
        let response = worker.inspect("broken-sandbox", "settings.yaml");
        assert_eq!(response["complete"], false, "{response:#}");
        assert!(
            response["gaps"]
                .to_string()
                .contains("couldn't start yaml-language-server inside the worker's sandbox"),
            "{response:#}"
        );
        // The launcher itself failed, not the preparation before it.
        assert!(
            !response["gaps"]
                .to_string()
                .contains("Sandbox setup failed"),
            "{response:#}"
        );
        assert!(
            response["text"].as_str().is_some_and(
                |text| text.contains("the checker couldn't start inside the worker's sandbox")
            ),
            "{response:#}"
        );
        assert!(
            !worker.root.join("ran").exists(),
            "started without the sandbox"
        );
        assert!(!worker.outside.path().join("escaped").exists());
    }

    fn assert_error_at(response: &Value, place: &str) {
        eprintln!("for a worker: {}", response["text"]);
        assert_eq!(
            response["summary"]["diagnostics"]["coverage"]["authoritative"], 1,
            "{response:#}"
        );
        assert!(
            response["text"]
                .as_str()
                .is_some_and(|text| text.contains(&format!("{place} error"))),
            "{response:#}"
        );
    }

    #[test]
    fn real_rust_analyzer_reports_to_a_worker_at_standard_and_strict() {
        if !crate::helpers::real_rust_analyzer_available("worker_rust_analyzer") {
            return;
        }
        if ran_without_cargo_target("real_rust_analyzer_reports_to_a_worker_at_standard_and_strict")
        {
            return;
        }
        for level in [SandboxMode::Standard, SandboxMode::Strict] {
            let worker = Worker::new(level);
            write_file(
                &worker.root,
                "Cargo.toml",
                "[package]\nname = \"worker-check\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            );
            write_file(
                &worker.root,
                "Cargo.lock",
                "version = 4\n\n[[package]]\nname = \"worker-check\"\nversion = \"0.1.0\"\n",
            );
            write_file(
                &worker.root,
                "src/lib.rs",
                "pub fn broken() { let x = ; }\n",
            );
            let started = Instant::now();
            let response = worker.inspect_until_checked("worker-rust", "src/lib.rs");
            eprintln!("rust-analyzer {level}: {:?}", started.elapsed());
            assert_error_at(&response, "src/lib.rs:1:27");
            assert_eq!(worker.server_folders(), 1);
        }
    }

    #[test]
    fn real_typescript_reports_to_a_worker_at_standard_and_strict() {
        let Some(bin) = std::env::var_os("AFT_TEST_LSP_BIN_DIR").map(PathBuf::from) else {
            eprintln!("SKIP worker_typescript: AFT_TEST_LSP_BIN_DIR not set (requires typescript-language-server and typescript)");
            return;
        };
        if ran_without_cargo_target("real_typescript_reports_to_a_worker_at_standard_and_strict") {
            return;
        }
        for level in [SandboxMode::Standard, SandboxMode::Strict] {
            let worker = Worker::new(level);
            // A copy: AFT confirms no diagnostics for a project whose packages
            // lie outside the checkout.
            assert!(std::process::Command::new("cp")
                .arg("-R")
                .args([bin.parent().unwrap(), &worker.root.join("node_modules")])
                .status()
                .unwrap()
                .success());
            write_file(
                &worker.root,
                "package.json",
                "{\"devDependencies\":{\"typescript\":\"*\"}}",
            );
            write_file(&worker.root, "tsconfig.json", "{}");
            write_file(&worker.root, "index.ts", "const value: number = 'wrong';\n");
            let started = Instant::now();
            let response = worker.inspect_until_checked("worker-ts", "index.ts");
            eprintln!("typescript {level}: {:?}", started.elapsed());
            assert_error_at(&response, "index.ts:1:7");
            // Node servers look for their parent process every few seconds.
            thread::sleep(Duration::from_secs(8));
            let mut lsp = worker.ctx.lsp();
            lsp.drain_events();
            assert_eq!(lsp.active_server_keys().len(), 1, "the server ended itself");
        }
    }
}
