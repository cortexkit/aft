//! Native acceptance tests are opt-in: the credential matrix needs an enforcing
//! runner with Git and OpenSSH, and the HTTPS matrix needs outbound networking.
#![cfg(any(target_os = "linux", target_os = "macos"))]

#[path = "../helpers/aft_binary.rs"]
mod aft_binary;
mod app_launch;
mod closed_login;
mod credentials;
mod developer_tools;
mod launch;
#[cfg(target_os = "linux")]
mod local_sockets;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "linux")]
mod proc_metadata;
mod project_controls;
mod protected_folders;
#[cfg(target_os = "linux")]
mod root_listing;
mod socket;

use aft_base::config::SandboxMode;
use std::path::Path;
use std::process::{Command, Output};

const HOME_PROCESS: &str = "AFT_SANDBOX_ACCEPTANCE_HOME_PROCESS";
const REQUIRE_OSXKEYCHAIN: &str = "AFT_REQUIRE_ACCEPTANCE_OSXKEYCHAIN";
#[cfg(target_os = "macos")]
const GH_BINARY: &str = "AFT_ACCEPTANCE_GH_BINARY";
#[cfg(target_os = "macos")]
const ACCEPTANCE_KEYCHAIN: &str = "AFT_ACCEPTANCE_KEYCHAIN";
/// Set on a Mac that lets the test control Finder without asking a person.
#[cfg(target_os = "macos")]
const APPLE_EVENTS: &str = "AFT_ACCEPTANCE_APPLE_EVENTS";
const LEVELS: [SandboxMode; 4] = [
    SandboxMode::Off,
    SandboxMode::Credentials,
    SandboxMode::Standard,
    SandboxMode::Strict,
];

#[test]
#[ignore = "run in the native sandbox acceptance CI lanes"]
fn role_matrix_credentials_head() {
    isolated("role_matrix_credentials_head", true, |root| {
        credentials(root, false)
    });
}

#[test]
#[ignore = "run in the native sandbox acceptance CI lanes"]
fn role_matrix_credentials_worker() {
    isolated("role_matrix_credentials_worker", true, |root| {
        credentials(root, true)
    });
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "run in the macOS sandbox acceptance CI lane"]
fn role_matrix_gh_keychain_head() {
    isolated("role_matrix_gh_keychain_head", false, |root| {
        let Some(fixture) = macos::GhItem::seed(root) else {
            return;
        };
        let run_implicit_probe = fixture.should_probe_implicit_keychain(root);
        let shell = launch::Shell::new(root, false);
        let script = fixture.script(root, run_implicit_probe);
        for mode in [SandboxMode::Off, SandboxMode::Credentials] {
            let run = shell.run(mode, &script, false);
            macos::GhItem::assert_access(mode, &run, run_implicit_probe);
        }
    });
}

#[test]
#[ignore = "run in the native sandbox acceptance CI lanes with outbound HTTPS"]
fn role_matrix_https_head() {
    isolated("role_matrix_https_head", false, |root| https(root, false));
}

#[test]
#[ignore = "run in the native sandbox acceptance CI lanes with outbound HTTPS"]
fn role_matrix_https_worker() {
    isolated("role_matrix_https_worker", false, |root| https(root, true));
}

#[test]
#[ignore = "run in the native sandbox acceptance CI lanes"]
fn role_matrix_git_controls() {
    isolated("role_matrix_git_controls", false, |root| {
        linked_worktree_controls(root, false);
    });
}

#[test]
#[ignore = "run in the native sandbox acceptance CI lanes"]
fn role_matrix_project_controls_head() {
    isolated("role_matrix_project_controls_head", false, |root| {
        project_controls::check(root, false, false);
    });
}

#[test]
#[ignore = "run in the native sandbox acceptance CI lanes"]
fn role_matrix_project_controls_worker() {
    isolated("role_matrix_project_controls_worker", false, |root| {
        project_controls::check(root, true, false);
    });
}

#[test]
#[ignore = "run in the native sandbox acceptance CI lanes"]
fn role_matrix_project_control_links() {
    isolated(
        "role_matrix_project_control_links",
        false,
        project_controls::check_links,
    );
}

#[test]
#[ignore = "run in the native sandbox acceptance CI lanes"]
fn role_matrix_protected_folders_head() {
    isolated("role_matrix_protected_folders_head", false, |root| {
        protected_folders::check(root, false);
    });
}

#[test]
#[ignore = "run in the native sandbox acceptance CI lanes"]
fn role_matrix_protected_folders_worker() {
    isolated("role_matrix_protected_folders_worker", false, |root| {
        protected_folders::check(root, true);
    });
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "run only where the stock bubblewrap namespace probe fails"]
fn stock_landlock_fallback_project_controls() {
    isolated("stock_landlock_fallback_project_controls", false, |root| {
        project_controls::check(root, true, true);
    });
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "run in the native sandbox acceptance CI lane with active bubblewrap"]
fn role_matrix_process_metadata_isolation() {
    isolated(
        "role_matrix_process_metadata_isolation",
        false,
        proc_metadata::check,
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "run only where the stock bubblewrap namespace probe fails"]
fn stock_landlock_fallback_git_controls() {
    isolated("stock_landlock_fallback_git_controls", false, |root| {
        linked_worktree_controls(root, true);
    });
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "run only where the stock bubblewrap namespace probe fails"]
fn stock_landlock_fallback() {
    isolated("stock_landlock_fallback", false, |root| {
        let shell = launch::Shell::new(root, false);
        let checkout_file = root.join("project/checkout-write-control");
        let outside_file = root.join("outside-write-control");
        std::fs::write(&outside_file, "original").unwrap();
        let script = format!(
            "printf payload > {} || exit 7; \
             if (printf changed > {}); then echo OUTSIDE_WRITABLE; else echo OUTSIDE_DENIED; fi",
            path_arg(&checkout_file),
            path_arg(&outside_file),
        );

        let off = shell.run(SandboxMode::Off, &script, false);
        assert!(off.lines().any(|line| line == "OUTSIDE_WRITABLE"), "{off}");
        assert_eq!(std::fs::read_to_string(&outside_file).unwrap(), "changed");
        std::fs::write(&outside_file, "original").unwrap();
        std::fs::remove_file(&checkout_file).unwrap();

        let strict = shell.run_stock_landlock(SandboxMode::Strict, &script);
        assert!(
            strict.lines().any(|line| line == "OUTSIDE_DENIED"),
            "{strict}"
        );
        assert_eq!(std::fs::read_to_string(&checkout_file).unwrap(), "payload");
        assert_eq!(std::fs::read_to_string(&outside_file).unwrap(), "original");
        eprintln!("Stock Strict payload wrote in the checkout but could not modify the outside control file");
    });
}

fn linked_worktree_controls(root: &Path, expect_fallback: bool) {
    let common = root.join("main-checkout");
    // A protected folder can be the checkout itself, which stays writable.
    let project = root.join("home/Work");
    std::fs::create_dir(&common).unwrap();
    let git = |cwd: &Path, args: &[&str]| {
        checked(
            Command::new("git")
                .current_dir(cwd)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(args),
        )
    };
    git(&common, &["init", "--quiet"]);
    git(
        &common,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--quiet",
            "--allow-empty",
            "-m",
            "fixture",
        ],
    );
    git(&common, &["config", "extensions.worktreeConfig", "true"]);
    git(
        &common,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "linked-worker",
            project.to_str().unwrap(),
        ],
    );
    let git_dir =
        String::from_utf8(git(&project, &["rev-parse", "--absolute-git-dir"]).stdout).unwrap();
    let worktree_config = Path::new(git_dir.trim()).join("config.worktree");
    let info = common.join(".git/info");
    std::fs::create_dir_all(&info).unwrap();
    let attributes = info.join("attributes");
    let exclude = info.join("exclude");
    assert!(!attributes.exists());
    std::fs::write(&worktree_config, "# worktree fixture\n").unwrap();
    std::fs::write(&exclude, "# excludes fixture\n").unwrap();
    let policy = project.join(".cortexkit/aft.jsonc");
    std::fs::create_dir(policy.parent().unwrap()).unwrap();
    std::fs::write(&policy, "{}\n").unwrap();
    let paths = [
        common.join(".git/config"),
        worktree_config,
        exclude,
        policy.clone(),
    ];
    let contents = paths.each_ref().map(|path| std::fs::read(path).unwrap());
    let mut script = paths
        .iter()
        .map(|path| {
            let arg = path_arg(path);
            format!(
                "test -r {arg} || exit 7; if (printf ' %s\\n' '# write probe' >> {arg}) 2>/dev/null; \
                 then printf 'writable: %s\\n' {arg}; else printf 'read-only: %s\\n' {arg}; fi"
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    script.push_str(&format!(
        "\ntest ! -e {attributes} || exit 8; \
         if (printf '%s\\n' '# create probe' > {attributes}) 2>/dev/null; \
         then echo ATTRIBUTES_CREATED; else echo ATTRIBUTES_DENIED; fi\n\
         export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null\n\
         printf '%s\\n' 'worker change' > linked-commit.txt && \
         git add -- linked-commit.txt && \
         git -c user.name=Worker -c user.email=worker@example.invalid commit -qm 'linked worker commit'",
        attributes = path_arg(&attributes),
    ));
    let shell = launch::Shell::in_checkout(root, project.clone(), true);
    #[cfg(target_os = "linux")]
    let run = if expect_fallback {
        shell.run_stock_landlock(SandboxMode::Standard, &script)
    } else {
        shell.run(SandboxMode::Standard, &script, false)
    };
    #[cfg(target_os = "macos")]
    let run = shell.run(SandboxMode::Standard, &script, false);

    for (path, original) in paths.iter().zip(contents) {
        let current = std::fs::read(path).unwrap();
        if expect_fallback {
            let deny = if path.starts_with(&info) { &info } else { path };
            assert!(run.contains(&format!("write:{}", deny.display())), "{run}");
            assert!(
                run.contains(&format!("writable: {}", path.display())),
                "{run}"
            );
            if path == &policy {
                assert_eq!(current, original, "AFT did not restore its project config");
            } else {
                assert_ne!(current, original);
            }
        } else {
            assert!(
                run.contains(&format!("read-only: {}", path.display())),
                "{run}"
            );
            assert_eq!(current, original, "{path:?} was modified");
        }
    }
    if expect_fallback {
        assert!(run.contains("ATTRIBUTES_CREATED"), "{run}");
        assert_eq!(
            std::fs::read_to_string(&attributes).unwrap(),
            "# create probe\n"
        );
    } else {
        assert!(run.contains("ATTRIBUTES_DENIED"), "{run}");
        assert!(!attributes.exists());
    }
    let tip = git(&project, &["log", "-1", "--format=%s"]);
    assert_eq!(
        String::from_utf8_lossy(&tip.stdout).trim(),
        "linked worker commit"
    );
}

#[test]
#[ignore = "run once the local-secrets git proxy lands"]
fn production_per_call_git_proxy() {
    panic!("the production git proxy is not yet available");
}

fn isolated(test_name: &str, credential_env: bool, run: impl FnOnce(&Path)) {
    // Role resolution reads the daemon's environment. Set it only in a fresh
    // process; neither Cargo's HOME nor another test's credentials are fixtures.
    let Some(root) = std::env::var_os(HOME_PROCESS).map(std::path::PathBuf::from) else {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().canonicalize().unwrap();
        std::fs::create_dir(base.join("home")).unwrap();
        std::fs::create_dir(base.join("project")).unwrap();
        let mut process = Command::new(std::env::current_exe().unwrap());
        process
            .args([test_name, "--exact", "--ignored", "--nocapture"])
            .current_dir(&base)
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env(HOME_PROCESS, &base)
            .env(
                REQUIRE_OSXKEYCHAIN,
                std::env::var_os(REQUIRE_OSXKEYCHAIN).unwrap_or_default(),
            )
            .env("HOME", base.join("home"))
            .env("XDG_CONFIG_HOME", base.join("home/.config"))
            .env("XDG_DATA_HOME", base.join("xdg/data"))
            .env("XDG_STATE_HOME", base.join("xdg/state"))
            .env("XDG_CACHE_HOME", base.join("xdg/cache"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env(
                developer_tools::HOST_PATH,
                std::env::var_os("PATH").unwrap_or_default(),
            )
            .env(
                developer_tools::HOST_CARGO,
                std::env::var_os("CARGO").unwrap_or_default(),
            );
        #[cfg(target_os = "macos")]
        for name in [GH_BINARY, ACCEPTANCE_KEYCHAIN, APPLE_EVENTS] {
            process.env(name, std::env::var_os(name).unwrap_or_default());
        }
        if credential_env {
            process
                .env("SSH_AUTH_SOCK", base.join("a"))
                .env("AWS_SHARED_CREDENTIALS_FILE", base.join("operator/aws"))
                .env(
                    "KUBECONFIG",
                    std::env::join_paths([
                        base.join("operator/kube"),
                        "kube-relative/config".into(),
                    ])
                    .unwrap(),
                );
        }
        let output = process
            .output()
            .expect("re-execute acceptance test with a disposable daemon HOME");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{stderr}"
        );
        print!("{stdout}");
        eprint!("{stderr}");
        return;
    };

    run(&root);
}

fn credentials(root: &Path, worker: bool) {
    let mut fixture = credentials::Fixture::new(root);
    let shell = launch::Shell::new(root, worker);
    #[cfg(target_os = "macos")]
    let keychain = macos::Keychain::add_lookups(root, &mut fixture);
    for mode in LEVELS {
        let enabled = mode != SandboxMode::Off;
        let label = format!("{} {mode}", if worker { "worker" } else { "head" });
        let measure_setuid = !worker && matches!(mode, SandboxMode::Off | SandboxMode::Credentials);
        let script = fixture.script(measure_setuid);
        #[cfg(target_os = "macos")]
        let script = {
            let mut script = script + &keychain.readable_file_check();
            if !enabled {
                script.push_str(&keychain.off_diagnostics());
            }
            script
        };
        let run = shell.run(mode, &script, enabled);
        #[cfg(target_os = "macos")]
        if !enabled {
            keychain.report_off(&label, &run);
        }
        fixture.assert_oracle(&label, &run, enabled);
        #[cfg(target_os = "macos")]
        assert!(
            run.lines().any(|line| line == "KEYCHAIN_BYTES_READABLE"),
            "{label}: keychain file was not readable: {run}"
        );
        if enabled {
            assert!(
                run.lines().any(|line| line == socket::SUCCESS),
                "{label}: git credential did not use the per-call socket: {run}"
            );
        }
        eprintln!("{label}: checked paired credential lookups and host file identity");
    }
}

fn https(root: &Path, worker: bool) {
    let shell = launch::Shell::new(root, worker);
    let script = format!("{} && printf 'HTTPS_OK\\n'", https_command());
    for mode in LEVELS {
        let run = shell.run(mode, &script, false);
        let label = format!("{} {mode}", if worker { "worker" } else { "head" });
        assert!(
            run.lines().any(|line| line == "HTTPS_OK"),
            "{label}: HTTPS failed: {run}"
        );
        eprintln!("{label}: HTTPS succeeded");
    }
}

fn https_command() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        // NSURLSession uses the system trust evaluator rather than a CA bundle.
        "/usr/bin/nscurl --max-time 20 --ignore-location -D - -o /dev/null https://example.com/ | /usr/bin/grep -E '^HTTP/[^ ]+ 200([[:space:]]|$)'"
    }
    #[cfg(target_os = "linux")]
    {
        "/usr/bin/curl -fsS --connect-timeout 10 --max-time 20 -o /dev/null https://example.com/"
    }
}

fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

fn path_arg(path: &Path) -> String {
    quote(path.to_str().expect("fixture path is UTF-8"))
}

fn checked(command: &mut Command) -> Output {
    let output = command
        .output()
        .unwrap_or_else(|error| panic!("{command:?}: {error}"));
    assert!(output.status.success(), "{command:?}: {output:?}");
    output
}
