use super::{Case, CASES, NO_LAUNCHER};
use aft::config::SandboxMode;
use aft::sandbox_profile::{LinuxMountPolicy, SandboxProfile, WorkerGhFence};
use aft::sandbox_spawn::native_profile::{native_profile, NativeBackend};
use cortexkit_sandbox as native;
use native::test_support::{DescriptorRole, LandlockPath, ListedReadChild, ReadDirectoryLister};
use std::ffi::OsString;
use std::fmt::Write;
use std::fs;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};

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

fn translated(case: Case, root: &Path, fallback: bool) -> native::SandboxProfile {
    let aft_profile = fixture(case, root, fallback);
    let mut profile = native_profile(&aft_profile, NativeBackend::Linux).unwrap();
    // The fixture does not prepare the real per-user Standard marker; it is
    // added by the launcher only once bubblewrap is known to run.
    let marker = aft_base::worker_jail_canary::linux_standard_marker_path();
    profile
        .denied_when_mounts_apply
        .retain(|path| *path != marker);
    if let Some(mounts) = profile.linux_mounts.as_mut() {
        mounts
            .no_search_dirs
            .retain(|path| Some(path.as_path()) != marker.parent());
    }
    let pending = std::mem::take(&mut profile.denied_when_mounts_apply);
    let mut profile = profile.canonicalize_for_launch().unwrap();
    profile.denied_when_mounts_apply = pending;
    profile
}

fn mount_argv(profile: &native::SandboxProfile, executable: &Path, root: &Path) -> String {
    let prefix = [OsString::from("sandbox-launch")];
    let target = ["/bin/sh", "-c", "exit 0"].map(OsString::from);
    let plan = native::test_support::plan_bubblewrap(
        profile,
        &native::test_support::Reentry {
            executable,
            prefix: &prefix,
            target: &target,
            profile_fd: 1001,
            setup_fd: 1002,
            mount_args_fd: 1003,
            keep_fds: &[],
            reasons: native::ReasonDelivery::Caller,
        },
    )
    .unwrap();
    let role = |index: usize, in_mount_args: bool| {
        plan.descriptors
            .iter()
            .find(|arg| arg.index == index && arg.in_mount_args == in_mount_args)
            .map(|arg| arg.role)
    };
    let normalize = |arg: &str| arg.replace(root.to_str().unwrap(), "/fixture");
    let mut output = String::new();
    writeln!(output, "argv {:?}", plan.program.to_str().unwrap()).unwrap();
    for (index, arg) in plan.argv.iter().enumerate() {
        let arg = arg.to_str().unwrap();
        match role(index, false) {
            Some(DescriptorRole::MountArgs) => {
                writeln!(output, "argv \"<mount-args-fd>\"").unwrap();
                // The test directory lives under a machine-specific scratch
                // path. Drop only guards above the fixture, as the frozen
                // golden did; keep the fixture root guard itself.
                let host_guard = |index: usize| {
                    let arg = |at: usize| plan.mount_args.get(at).map(|arg| Path::new(arg));
                    arg(index) == Some(Path::new("--dev-bind"))
                        && arg(index + 1).is_some_and(|path| {
                            path != root && root.starts_with(path) && arg(index + 2) == Some(path)
                        })
                };
                let mut skip = 0;
                for (mount_index, mount_arg) in plan.mount_args.iter().enumerate() {
                    if skip > 0 {
                        skip -= 1;
                        continue;
                    }
                    if host_guard(mount_index) {
                        skip = 2;
                        continue;
                    }
                    if role(mount_index, true) == Some(DescriptorRole::EmptyFile) {
                        writeln!(output, "  \"<mask-fd>\"").unwrap();
                    } else {
                        writeln!(output, "  {:?}", normalize(mount_arg.to_str().unwrap())).unwrap();
                    }
                }
            }
            Some(DescriptorRole::InnerProfile) => {
                writeln!(output, "argv \"<profile-fd>\"").unwrap()
            }
            Some(DescriptorRole::InnerSetup) => writeln!(output, "argv \"<setup-fd>\"").unwrap(),
            Some(other) => writeln!(output, "argv \"<{other:?}>\"").unwrap(),
            None => writeln!(output, "argv {:?}", normalize(arg)).unwrap(),
        }
    }
    output
}

#[test]
fn bubblewrap_policy_golden() {
    let (_cleanup, root, _socket) = seeded_root();
    let executable = root.join("pinned/aft");
    let mut output = String::new();
    for case in CASES {
        writeln!(output, "=== {} ===", case.name).unwrap();
        if case.mode == SandboxMode::Off {
            output.push_str(NO_LAUNCHER);
        } else {
            let profile = translated(case, &root, false);
            output.push_str(&mount_argv(&profile, &executable, &root));
        }
    }
    assert_eq!(output, include_str!("golden/bubblewrap.golden"));
}

/// Lists real fixture entries but omits unrelated inventory from the fixture
/// root's host ancestors, keeping one independent root branch as a grant.
struct FixtureLister(PathBuf);

impl ReadDirectoryLister for FixtureLister {
    fn children(&mut self, parent: &Path) -> std::io::Result<Vec<ListedReadChild>> {
        use aft_db::sandbox_profile::read_split::ReadDirectoryLister as _;
        let children = aft_db::sandbox_profile::read_split::SecureReadDirectoryLister
            .children(parent)?
            .into_iter()
            .filter(|child| {
                !(self.0 != parent && self.0.starts_with(parent))
                    || self.0.starts_with(&child.path)
                    || child.path == Path::new("/dev")
            })
            .map(|child| ListedReadChild {
                path: child.path,
                is_dir: child.is_dir,
            })
            .collect();
        Ok(children)
    }
}

#[test]
fn landlock_policy_golden() {
    let (_cleanup, root, _socket) = seeded_root();
    let executable = root.join("pinned/aft");
    let mut output = String::new();
    for case in CASES {
        writeln!(output, "=== {} ===", case.name).unwrap();
        if case.mode == SandboxMode::Off {
            output.push_str(NO_LAUNCHER);
            continue;
        }
        for (backend, fallback) in [("bubblewrap inner", false), ("direct fallback", true)] {
            writeln!(output, "--- {backend} ---").unwrap();
            let profile = translated(case, &root, fallback);
            let path = if fallback {
                LandlockPath::DirectFallback {
                    cause: native::FailureReason::BubblewrapMissing,
                }
            } else {
                LandlockPath::BubblewrapInner {
                    executable: &executable,
                }
            };
            let trace = native::test_support::trace_landlock(
                &profile,
                path,
                &mut FixtureLister(root.clone()),
            )
            .unwrap();
            let normalize = |path: &Path| {
                path.display()
                    .to_string()
                    .replace(root.to_str().unwrap(), "/fixture")
            };
            writeln!(output, "handle {:?}", trace.handled_access).unwrap();
            for (path, access) in &trace.rules {
                writeln!(output, "grant {access:?} {}", normalize(path)).unwrap();
            }
            if trace.signal_scope.is_some() {
                writeln!(output, "scope Signal").unwrap();
            }
        }
    }
    assert_eq!(output, include_str!("golden/landlock.golden"));
}
