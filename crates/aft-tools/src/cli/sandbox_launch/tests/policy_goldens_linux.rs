use super::{Case, CASES, NO_LAUNCHER};
use crate::cli::sandbox_launch::{bubblewrap, landlock_backend};
use aft::config::SandboxMode;
use aft::sandbox_profile::{LinuxMountPolicy, SandboxProfile, WorkerGhFence};
use std::fmt::Write;
use std::fs;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::Command;

fn seed(path: &Path) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, b"fixture").unwrap();
}

fn executable(root: &Path) -> PathBuf {
    root.join("pinned/aft")
}

fn fixture(case: Case, root: &Path, fallback: bool) -> SandboxProfile {
    let mut profile = case.profile(root);
    let credential = root.join("home/credential");
    let mut mounts = LinuxMountPolicy {
        credential_masks: vec![credential.clone()],
        cargo_homes: vec![root.join("home/cargo")],
        ..Default::default()
    };
    if case.mode != SandboxMode::Credentials {
        let project = root.join("checkout");
        let hooks = project.join(".git/hooks");
        let config = project.join(".mcp.json");
        mounts.read_only.push(config.clone());
        mounts.deferred_read_only.push(root.join("shared"));
        if case.mode == SandboxMode::Strict {
            mounts.fallback_write_deny.push(credential);
            mounts.task_executable_alias = Some(root.join("task-temp/aft"));
            profile
                .data_policy
                .read_allow
                .push(profile.temp_dir.clone());
            profile.read_allow = vec![
                executable(root),
                root.join("store/public"),
                root.join("cache"),
                profile.temp_dir.clone(),
            ];
            profile.read_allow.extend(profile.writable_files.clone());
            if case.worker {
                mounts.worker_read_broker_socket =
                    Some(root.join("task-temp/0123456789ab.gh-read.sock"));
                profile.read_allow.push(project);
            } else {
                mounts.read_masks.push(hooks.clone());
                profile.read_deny.push(hooks);
                profile.read_allow.push(config.clone());
                profile.read_allow_listed.push(config);
            }
        } else if case.worker {
            // The Linux Standard canary is prepared only when the probe
            // chooses bubblewrap. It is not in the caller's initial profile.
            profile
                .read_deny
                .retain(|path| path != &root.join("home/jail"));
            profile
                .write_deny
                .retain(|path| path != &root.join("home/jail"));
            if fallback {
                profile.worker_gh_fence = Some(WorkerGhFence::Unenforced);
            }
        }
    }
    profile.linux_mounts = Some(mounts);
    profile.canonicalize_for_launch().unwrap()
}

fn seeded_root() -> (tempfile::TempDir, PathBuf, UnixListener) {
    // Keep the Unix socket's path short independently of the test executor's
    // TMPDIR. No launcher, mount namespace or process group is used here.
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let root = dir.path().canonicalize().unwrap();
    for path in [
        "checkout/.git/hooks/pre-commit",
        "checkout/.mcp.json",
        "git/worktree.lock",
        "home/cargo/credentials.toml",
        "home/credential",
        "home/jail/canary",
        "shared/control",
        "store/session/bash-0123456789abcdef/io/stdout",
        "store/session/bash-0123456789abcdef/control/metadata.json",
        "store/session/bash-0123456789abcdef/control/env",
        "pinned/aft",
    ] {
        seed(&root.join(path));
    }
    for path in ["cache", "store/public", "task-temp/0123456789ab"] {
        fs::create_dir_all(root.join(path)).unwrap();
    }
    std::os::unix::fs::symlink(executable(&root), root.join("task-temp/aft")).unwrap();
    let socket = UnixListener::bind(root.join("task-temp/0123456789ab.gh-read.sock")).unwrap();
    (dir, root, socket)
}

#[test]
fn bubblewrap_policy_golden() {
    let (_cleanup, root, _socket) = seeded_root();
    let mut output = String::new();
    for case in CASES {
        writeln!(output, "=== {} ===", case.name).unwrap();
        if case.mode == SandboxMode::Off {
            output.push_str(NO_LAUNCHER);
        } else {
            let profile = fixture(case, &root, false);
            output.push_str(&bubblewrap::golden_support::mount_argv(
                &profile,
                &executable(&root),
                &root,
            ));
        }
    }
    assert_eq!(output, include_str!("golden/bubblewrap.golden"));
}

#[test]
fn landlock_policy_golden() {
    let (_cleanup, root, _socket) = seeded_root();
    let mut output = String::new();
    let runner = std::env::current_exe().unwrap();
    let child = LANDLOCK_CHILD.split_once("::").unwrap().1;
    for case in CASES {
        writeln!(output, "=== {} ===", case.name).unwrap();
        if case.mode == SandboxMode::Off {
            output.push_str(NO_LAUNCHER);
            continue;
        }
        for backend in ["bubblewrap inner", "direct fallback"] {
            writeln!(output, "--- {backend} ---").unwrap();
            let captured = Command::new(&runner)
                .args(["--exact", child, "--ignored", "--nocapture"])
                .env(landlock_backend::golden_support::ROOT_ENV, &root)
                .env("AFT_SANDBOX_GOLDEN_CASE", case.name)
                .env("AFT_SANDBOX_GOLDEN_BACKEND", backend)
                .output()
                .unwrap();
            assert!(
                captured.status.success(),
                "{} {backend}: {captured:?}",
                case.name
            );
            let trace = String::from_utf8(captured.stdout).unwrap();
            let mut rules = trace
                .lines()
                .filter_map(|line| line.strip_prefix("landlock-rule "))
                .peekable();
            assert!(
                rules.peek().is_some(),
                "{} {backend}: no Landlock trace: {trace}",
                case.name
            );
            for rule in rules {
                writeln!(
                    output,
                    "{}",
                    rule.replace(root.to_str().unwrap(), "/fixture")
                )
                .unwrap();
            }
        }
    }
    assert_eq!(output, include_str!("golden/landlock.golden"));
}

const LANDLOCK_CHILD: &str = concat!(module_path!(), "::landlock_capture_child");

#[test]
#[ignore = "invoked in a disposable process by landlock_policy_golden"]
fn landlock_capture_child() {
    let Some(root) = std::env::var_os(landlock_backend::golden_support::ROOT_ENV) else {
        return;
    };
    let root = PathBuf::from(root);
    let name = std::env::var("AFT_SANDBOX_GOLDEN_CASE").unwrap();
    let case = CASES.into_iter().find(|case| case.name == name).unwrap();
    let fallback = std::env::var("AFT_SANDBOX_GOLDEN_BACKEND").unwrap() == "direct fallback";
    bubblewrap::golden_support::apply_landlock(
        fixture(case, &root, fallback),
        &executable(&root),
        fallback,
    )
    .unwrap();
}
