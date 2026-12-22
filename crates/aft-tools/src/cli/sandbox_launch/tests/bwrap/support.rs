//! Support for AFT's bubblewrap tests. Snapshot tests read the real mount
//! arguments from `cortexkit-sandbox`'s planner, the same code a launch runs;
//! live tests run AFT's real launcher binary.

pub(super) use aft::config::SandboxMode;
pub(super) use aft::sandbox_profile::{LinuxMountPolicy, SandboxProfile, WorkerGhFence};
pub(super) use aft::sandbox_spawn::native_profile::{native_profile, NativeBackend};
pub(super) use cortexkit_sandbox as native;
pub(super) use std::collections::BTreeMap;
pub(super) use std::fs::{self, File};
pub(super) use std::io;
pub(super) use std::os::fd::{AsRawFd, FromRawFd};
pub(super) use std::path::{Path, PathBuf};
pub(super) use std::process::{Command, Output};

pub(super) const SEED: &str = "s5-disposable-secret";

pub(super) fn seed(path: &Path) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, SEED).unwrap();
}

pub(super) fn fixture(base: &Path, mode: SandboxMode) -> SandboxProfile {
    let project = base.join("checkout");
    let temp = base.join("temp");
    fs::create_dir_all(&project).unwrap();
    fs::create_dir_all(&temp).unwrap();
    let mut profile = SandboxProfile::build(
        vec![project],
        vec![],
        vec![],
        vec![PathBuf::from("/")],
        vec![],
        vec![],
        vec![],
        temp,
    )
    .unwrap();
    profile.mode = mode;
    profile
}

/// How bubblewrap presents a path, read back from its mount arguments.
/// Read-only binds, deferred read-only binds and read exceptions are the same
/// `--ro-bind`, so their names compare equal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mount {
    Guard,
    WriteException,
    ReadOnlyBind,
    EmptyDir,
    NoSearchDir,
    PrivateDir,
    EmptyFile,
}

#[allow(non_upper_case_globals)]
impl Mount {
    pub(super) const ReadOnly: Mount = Mount::ReadOnlyBind;
    pub(super) const DeferredReadOnly: Mount = Mount::ReadOnlyBind;
    pub(super) const ReadException: Mount = Mount::ReadOnlyBind;
}

#[derive(Debug)]
pub(super) struct Snapshot {
    pub(super) mounts: BTreeMap<PathBuf, Mount>,
    /// The running launcher image bound at its task alias, if any.
    pub(super) task_executable_bind: Option<(PathBuf, PathBuf)>,
}

/// The shared profile a launch would hand to bubblewrap. The per-user
/// Standard worker marker is left out: the launcher declares it only once
/// it prepares the marker, and these fixtures do not.
pub(super) fn translated(profile: &SandboxProfile) -> native::SandboxProfile {
    let mut translated = native_profile(profile, NativeBackend::Linux).unwrap();
    let marker = crate::worker_jail_canary::linux_standard_marker_path();
    translated
        .denied_when_mounts_apply
        .retain(|path| *path != marker);
    if let Some(mounts) = translated.linux_mounts.as_mut() {
        mounts
            .no_search_dirs
            .retain(|path| Some(path.as_path()) != marker.parent());
    }
    translated
}

impl Snapshot {
    pub(super) fn take(profile: &SandboxProfile, executable: &Path) -> Result<Self, String> {
        // The launcher runs AFT's own checks after the bubblewrap probe and
        // before the shared launcher takes its snapshot.
        super::super::native::check_bubblewrap_profile(profile)?;
        let prefix = [std::ffi::OsString::from("sandbox-launch")];
        let target = [std::ffi::OsString::from("/bin/true")];
        let plan = native::test_support::plan_bubblewrap(
            &translated(profile),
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
        )?;
        let args = plan
            .mount_args
            .iter()
            .map(|arg| PathBuf::from(arg))
            .collect::<Vec<_>>();
        let mut snapshot = Self {
            mounts: BTreeMap::new(),
            task_executable_bind: None,
        };
        let mut index = 0;
        let flag = |at: usize| args.get(at).and_then(|arg| arg.to_str());
        while index < args.len() {
            match flag(index) {
                Some("--dev-bind") => {
                    snapshot
                        .mounts
                        .insert(args[index + 1].clone(), Mount::Guard);
                    index += 3;
                }
                Some("--bind") => {
                    snapshot
                        .mounts
                        .insert(args[index + 1].clone(), Mount::WriteException);
                    index += 3;
                }
                Some("--ro-bind") if args[index + 1] != args[index + 2] => {
                    snapshot.task_executable_bind =
                        Some((args[index + 1].clone(), args[index + 2].clone()));
                    index += 3;
                }
                Some("--ro-bind") => {
                    snapshot
                        .mounts
                        .insert(args[index + 1].clone(), Mount::ReadOnlyBind);
                    index += 3;
                }
                Some("--perms") if flag(index + 2) == Some("--ro-bind-data") => {
                    snapshot
                        .mounts
                        .insert(args[index + 4].clone(), Mount::EmptyFile);
                    index += 5;
                }
                Some("--perms") => {
                    let path = args[index + 3].clone();
                    let mount = match flag(index + 1) {
                        Some("0555") => Mount::EmptyDir,
                        Some("0000") => Mount::NoSearchDir,
                        Some("0755") => Mount::PrivateDir,
                        other => panic!("unexpected tmpfs mode {other:?}"),
                    };
                    index += 4;
                    if flag(index) == Some("--remount-ro") && args.get(index + 1) == Some(&path) {
                        index += 2;
                    }
                    snapshot.mounts.insert(path, mount);
                }
                // The private tmpfs is made read-only after its submounts.
                Some("--remount-ro") => index += 2,
                other => panic!("unexpected bubblewrap mount argument {other:?}"),
            }
        }
        Ok(snapshot)
    }

    /// Only the configured mount policy, without a role's private stores.
    pub(super) fn take_policy(policy: &LinuxMountPolicy) -> Result<Self, String> {
        let temp = tempfile::tempdir().unwrap();
        let mut profile = SandboxProfile::build(
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
            temp.path().to_path_buf(),
        )
        .unwrap();
        profile.mode = SandboxMode::Credentials;
        profile.linux_mounts = Some(policy.clone());
        Self::take(&profile, &std::env::current_exe().unwrap())
    }
}

/// Whether a Landlock trace grants a rule exactly at `path`.
pub(super) fn grants(trace: &native::test_support::LandlockTrace, path: &Path) -> bool {
    trace.rules.iter().any(|(rule, _)| rule == path)
}

/// The Landlock rules the launcher re-entered inside bubblewrap would add.
pub(super) fn inner_trace(
    profile: &SandboxProfile,
    executable: &Path,
) -> Result<native::test_support::LandlockTrace, String> {
    native::test_support::trace_landlock(
        &translated(profile),
        native::test_support::LandlockPath::BubblewrapInner { executable },
        &mut HostLister,
    )
}

/// The rules direct Landlock would apply when bubblewrap is missing.
pub(super) fn fallback_trace(
    profile: &SandboxProfile,
) -> Result<native::test_support::LandlockTrace, String> {
    native::test_support::trace_landlock(
        &translated(profile),
        native::test_support::LandlockPath::DirectFallback {
            cause: native::FailureReason::BubblewrapMissing,
        },
        &mut HostLister,
    )
}

struct HostLister;

impl native::test_support::ReadDirectoryLister for HostLister {
    fn children(
        &mut self,
        parent: &Path,
    ) -> io::Result<Vec<native::test_support::ListedReadChild>> {
        use aft_db::sandbox_profile::read_split::ReadDirectoryLister as _;
        Ok(
            aft_db::sandbox_profile::read_split::SecureReadDirectoryLister
                .children(parent)?
                .into_iter()
                .map(|child| native::test_support::ListedReadChild {
                    path: child.path,
                    is_dir: child.is_dir,
                })
                .collect(),
        )
    }
}

/// The AFT launcher binary for live bubblewrap tests. The enforcing CI lane
/// sets `AFT_TEST_BWRAP_AFT`; there a host without working bubblewrap fails
/// the test instead of skipping it.
pub(super) fn enforcing_launcher() -> Option<PathBuf> {
    let Some(path) = std::env::var_os("AFT_TEST_BWRAP_AFT") else {
        eprintln!(
            "skipped active bubblewrap oracle: AFT_TEST_BWRAP_AFT does not name a built aft binary"
        );
        return None;
    };
    assert!(
        super::super::linux_host::bubblewrap_available(),
        "enforcing CI requires active bubblewrap"
    );
    Some(
        PathBuf::from(path)
            .canonicalize()
            .expect("AFT_TEST_BWRAP_AFT must name a built aft binary"),
    )
}

pub(super) fn launch(launcher: &Path, profile: &SandboxProfile) -> Command {
    let mut command = Command::new(launcher);
    command
        .arg("sandbox-launch")
        .arg("--profile-json")
        .arg(serde_json::to_string(profile).unwrap());
    command
}

pub(super) fn passed(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}\nstdout: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stderr).unwrap()
}

/// Launch `profile` through the real launcher and return the entries of its
/// bubblewrap mount line, `sandbox-launch: profile=… backend=bwrap…
/// unenforced=[…]`, in printed order. The operator gh fence entry AFT adds for
/// workers and the `app_launch` entries, which depend on this computer's login
/// session and kernel, are left out: they are not mount findings.
pub(super) fn live_mount_report(launcher: &Path, profile: &SandboxProfile) -> Vec<String> {
    let stderr = passed(
        launch(launcher, profile)
            .args(["--", "/bin/true"])
            .output()
            .unwrap(),
    );
    let entries = stderr
        .lines()
        .filter(|line| {
            line.starts_with("sandbox-launch: profile=") && line.contains(" backend=bwrap")
        })
        .find_map(|line| line.split_once(" unenforced=[").map(|(_, rest)| rest))
        .and_then(|rest| rest.split_once(']').map(|(entries, _)| entries))
        .unwrap_or_else(|| panic!("missing bubblewrap mount line: {stderr}"));
    entries
        .split(',')
        .filter(|entry| {
            !entry.is_empty()
                && !entry.starts_with("app_launch")
                && !entry.starts_with("operator gh fence:")
        })
        .map(str::to_string)
        .collect()
}
