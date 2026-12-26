//! AFT's launcher hooks, fed the shared launcher's events directly. These pin
//! AFT's own report lines, failure texts, markers and exit codes for both
//! bubblewrap fallback causes. After the report, the direct Landlock launch is
//! the same for either cause; the real-launcher fallback tests prove its
//! enforcement on whichever cause the host produces.

use super::super::{report_failure, LaunchArgs, SANDBOX_UNAVAILABLE_EXIT_CODE};
use super::*;
use aft::config::SandboxMode;
use aft::sandbox_profile::WorkerGhFence;
use native::{NativeBackend as Backend, ReadPolicy, SignalScope};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;

const SESSION_REASON: &str =
    " session_dbus_keyring_reason=Landlock_does_not_mediate_AF_UNIX_connect";

const CAUSES: [(FailureReason, &str); 3] = [
    (FailureReason::BubblewrapMissing, "bwrap_missing"),
    (FailureReason::BubblewrapTooOld, "bwrap_too_old"),
    (
        FailureReason::UserNamespacesBlocked,
        "bwrap_user_namespace_unavailable",
    ),
];

fn profile(root: &Path, mode: SandboxMode, worker: bool) -> SandboxProfile {
    let checkout = root.join("checkout");
    let temp = root.join("temp");
    std::fs::create_dir_all(&checkout).unwrap();
    std::fs::create_dir_all(&temp).unwrap();
    let mut profile = SandboxProfile::build(
        vec![checkout],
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
    profile.worker_jail = worker;
    profile
}

fn hooks<'a>(profile: &'a SandboxProfile, no_search_dirs: Vec<PathBuf>) -> OuterHooks<'a> {
    OuterHooks {
        profile,
        no_search_dirs,
        fell_back: false,
        refused_call: None,
        error: None,
        reports: ReportSink::default(),
        inner_report_fd: None,
    }
}

fn translated(profile: &SandboxProfile) -> native::SandboxProfile {
    native_profile::native_profile(profile, NativeBackend::Linux).unwrap()
}

#[test]
fn fallback_hooks_report_permissive_worker_lines_for_both_causes() {
    let root = tempfile::tempdir().unwrap();
    let r = root.path().display();
    for mode in [SandboxMode::Credentials, SandboxMode::Standard] {
        for (cause, token) in CAUSES {
            let mut aft = profile(root.path(), mode, true);
            // AFT's spawn policy marks a broad-write worker's fence unenforced;
            // a Standard caller's canary is dropped with the mounts.
            aft.worker_gh_fence = Some(WorkerGhFence::Unenforced);
            let shared = translated(&aft);
            let jail = root.path().join("jail");
            let mut hooks = hooks(&aft, vec![jail.clone()]);
            // The dropped list as the shared launcher sorts it, including the
            // canary entries and loopback summary AFT words differently.
            let dropped = [
                format!("denied_when_mounts_apply:{r}/jail/canary"),
                "loopback_tcp_connect_deny".to_string(),
                format!("mask:{r}/home/cargo/credentials*"),
                format!("mask:{r}/jail"),
                format!("mask:{r}/private"),
                format!("mask:{r}/read"),
                format!("read_only_bind:{r}/write"),
                format!("socket_deny:{r}/ssh.sock"),
            ];
            hooks.report(&LaunchEvent::Fallback {
                cause,
                reads: ReadPolicy::DenyList,
                dropped: &dropped,
            });
            hooks.report(&LaunchEvent::SignalScope {
                backend: Backend::Landlock,
                scope: SignalScope::NotEnforced,
            });
            let unenforced = [
                format!("read:{r}/home/.ssh"),
                format!("write:{r}/home/.ssh"),
                format!("prefix:{r}/home/cargo/credentials*"),
                "unix_socket_connect".to_string(),
                "app_launch".to_string(),
                "proc_same_uid_exposure".to_string(),
            ];
            hooks.report(&LaunchEvent::LandlockReport {
                profile: &shared,
                effective_abi: 5,
                required_abi: 3,
                unenforced: &unenforced,
            });
            assert_eq!(
                hooks.reports.lines(),
                [
                    format!(
                        "sandbox-launch: profile={mode} unenforced=[{token},mask:{r}/home/cargo/credentials*,mask:{r}/private,mask:{r}/read,read_only_bind:{r}/write,sccache_server_unblockable_on_landlock,socket_deny:{r}/ssh.sock] (bubblewrap unavailable; using direct Landlock)"
                    ),
                    "sandbox-launch: signal_scope=not_enforced".to_string(),
                    format!(
                        "sandbox-launch: profile={mode} backend=landlock unenforced=[session_dbus_keyring,read:{r}/home/.ssh,write:{r}/home/.ssh,read:{r}/home/cargo/credentials*,write:{r}/home/cargo/credentials*,app_launch,operator gh fence: unenforced ({mode} profile)]{SESSION_REASON}"
                    ),
                ],
                "{mode} {token}"
            );
        }
    }
}

#[test]
fn fallback_hooks_report_a_head_landlock_line_without_entries() {
    let root = tempfile::tempdir().unwrap();
    for mode in [SandboxMode::Credentials, SandboxMode::Standard] {
        for (cause, token) in CAUSES {
            let aft = profile(root.path(), mode, false);
            let shared = translated(&aft);
            let mut hooks = hooks(&aft, Vec::new());
            hooks.report(&LaunchEvent::Fallback {
                cause,
                reads: ReadPolicy::DenyList,
                dropped: &[],
            });
            hooks.report(&LaunchEvent::LandlockReport {
                profile: &shared,
                effective_abi: 6,
                required_abi: 3,
                unenforced: &[],
            });
            assert_eq!(
                hooks.reports.lines(),
                [
                    format!("sandbox-launch: profile={mode} unenforced=[{token}] (bubblewrap unavailable; using direct Landlock)"),
                    format!("sandbox-launch: profile={mode} backend=landlock unenforced=[]"),
                ]
            );
        }
    }
}

#[test]
fn fallback_hooks_report_strict_lines_for_both_causes() {
    let root = tempfile::tempdir().unwrap();
    let r = root.path().display();
    for (cause, token) in CAUSES {
        let mut aft = profile(root.path(), SandboxMode::Strict, false);
        let checkout = root.path().join("checkout");
        aft.write_deny_nested = vec![checkout.join(".mcp.json"), checkout.join(".git/config")];
        aft.socket_deny = vec![root.path().join("docker.sock")];
        aft.loopback_tcp_connect_deny = vec![1776];
        let shared = translated(&aft);
        let mut hooks = hooks(&aft, Vec::new());
        let dropped = [
            format!("mask:{r}/outside"),
            format!("read_only_bind:{r}/home/.zshenv"),
        ];
        hooks.report(&LaunchEvent::Fallback {
            cause,
            reads: ReadPolicy::AllowList,
            dropped: &dropped,
        });
        hooks.report(&LaunchEvent::LandlockReport {
            profile: &shared,
            effective_abi: 6,
            required_abi: 3,
            unenforced: &[
                "app_launch".to_string(),
                "proc_same_uid_exposure".to_string(),
            ],
        });
        assert_eq!(
            hooks.reports.lines(),
            [
                format!("sandbox-launch: profile=strict unenforced=[{token},mask:{r}/outside,read_only_bind:{r}/home/.zshenv] (bubblewrap unavailable; using direct Landlock)"),
                format!("sandbox-launch: unenforced=[app_launch,nested_write_deny,socket_deny,sccache_server_unblockable_on_landlock,worktree_git_config_mutable_on_landlock] nested_write_deny_paths=[write:{r}/checkout/.mcp.json,write:{r}/checkout/.git/config] proc_same_uid_exposure=[environ,maps,mem] yama_ptrace_scope=zero_or_unknown"),
            ]
        );
    }
}

#[test]
fn the_list_of_local_sockets_is_reported_and_closes_the_session_bus() {
    let root = tempfile::tempdir().unwrap();
    for mode in [
        SandboxMode::Credentials,
        SandboxMode::Standard,
        SandboxMode::Strict,
    ] {
        let aft = profile(root.path(), mode, true);
        let shared = translated(&aft);
        let mut hooks = hooks(&aft, Vec::new());
        hooks.report(&LaunchEvent::LandlockReport {
            profile: &shared,
            effective_abi: 6,
            required_abi: 1,
            unenforced: &[],
        });
        hooks.report(&LaunchEvent::LocalSockets { served: true });
        let lines = hooks.reports.lines();
        assert!(!lines[0].contains("session_dbus_keyring"), "{lines:?}");
        assert_eq!(lines[1..], ["sandbox-launch: local_sockets=served"]);
    }
    // Where the computer allows no list, the line stands beside the open bus.
    let aft = profile(root.path(), SandboxMode::Standard, true);
    let mut hooks = hooks(&aft, Vec::new());
    hooks.refused_call = Some("pidfd_getfd");
    hooks.report(&LaunchEvent::LandlockReport {
        profile: &translated(&aft),
        effective_abi: 6,
        required_abi: 1,
        unenforced: &["app_launch".to_string()],
    });
    let lines = hooks.reports.lines();
    assert!(lines[0].contains("session_dbus_keyring"), "{lines:?}");
    assert_eq!(
        lines[1..],
        ["sandbox-launch: local_sockets=unavailable reason=pidfd_getfd"]
    );
    assert!(reports::local_sockets_line(false).contains("local_sockets=closed (kernel.yama"));
}

fn marker_args(root: &Path) -> (LaunchArgs, PathBuf, PathBuf, File) {
    let marker = root.join("marker");
    let fd_path = root.join("fd");
    let fd = File::create(&fd_path).unwrap();
    let args = LaunchArgs {
        failure_marker: Some(marker.clone()),
        failure_fd: Some(fd.as_raw_fd()),
        ..Default::default()
    };
    (args, marker, fd_path, fd)
}

use std::fs::File;
use std::os::fd::AsRawFd;

#[test]
fn hook_refusals_write_aft_markers_and_keep_exec_failures_unmarked() {
    let root = tempfile::tempdir().unwrap();
    let aft = profile(root.path(), SandboxMode::Credentials, false);
    let mut hooks = hooks(&aft, Vec::new());
    let detail = "bubblewrap namespace probe failed: bwrap: failed to bind mount: Permission denied (exit status: 1)";
    let code = hooks.record_failure(FailureReason::RuleRejected, detail);
    assert_eq!(code, ExitCode::from(SANDBOX_UNAVAILABLE_EXIT_CODE as u8));
    let (args, marker, fd_path, _fd) = marker_args(root.path());
    let error = report_failure::<()>(&args, Err(hooks.error.take().unwrap())).unwrap_err();
    assert_eq!(error.exit_code(), SANDBOX_UNAVAILABLE_EXIT_CODE);
    assert_eq!(error.to_string(), format!("sandbox_unavailable: {detail}"));
    assert_eq!(
        std::fs::read_to_string(&marker).unwrap(),
        "sandbox_unavailable"
    );
    assert_eq!(
        std::fs::read_to_string(&fd_path).unwrap(),
        "sandbox_unavailable"
    );

    let other = tempfile::tempdir().unwrap();
    let detail = "failed to exec target /missing: No such file or directory (os error 2)";
    assert_eq!(
        hooks.record_failure(FailureReason::TargetExecFailed, detail),
        ExitCode::from(1)
    );
    let (args, marker, fd_path, _fd) = marker_args(other.path());
    let error = report_failure::<()>(&args, Err(hooks.error.take().unwrap())).unwrap_err();
    assert_eq!(error.exit_code(), 1);
    assert_eq!(error.to_string(), detail);
    assert!(!marker.exists());
    assert_eq!(std::fs::read(&fd_path).unwrap(), b"");
}

#[test]
fn inner_failure_hooks_distinguish_a_refusal_from_an_early_exit() {
    let root = tempfile::tempdir().unwrap();
    let aft = profile(root.path(), SandboxMode::Strict, false);
    for (status, reported, text) in [
        (
            27 << 8,
            false,
            "sandbox_unavailable: bubblewrap exited before sandbox setup completed (exit status: 27)",
        ),
        (
            78 << 8,
            true,
            "sandbox_unavailable: bubblewrap inner sandbox setup failed (exit status: 78)",
        ),
    ] {
        let dir = tempfile::tempdir_in(root.path()).unwrap();
        let mut hooks = hooks(&aft, Vec::new());
        let code = hooks.record_inner_failure(std::process::ExitStatus::from_raw(status), reported);
        assert_eq!(code, ExitCode::from(SANDBOX_UNAVAILABLE_EXIT_CODE as u8));
        let (args, marker, fd_path, _fd) = marker_args(dir.path());
        let error = report_failure::<()>(&args, Err(hooks.error.take().unwrap())).unwrap_err();
        assert_eq!(error.to_string(), text);
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "sandbox_unavailable");
        assert_eq!(std::fs::read_to_string(&fd_path).unwrap(), "sandbox_unavailable");
    }
}

#[test]
fn bwrap_core_reports_only_the_missing_parts_of_the_app_launch_rule() {
    let root = tempfile::tempdir().unwrap();
    for mode in [SandboxMode::Credentials, SandboxMode::Standard] {
        let mut aft = profile(root.path(), mode, false);
        aft.linux_mounts = Some(Default::default());
        let head = reports::mount_line(&translated(&aft), &[]);
        assert_eq!(
            head,
            format!("sandbox-launch: profile={mode} backend=bwrap unenforced=[]")
        );
        aft.worker_jail = true;
        // AFT's spawn policy marks every Credentials worker's gh fence
        // unenforced; a Standard worker gets the launcher-prepared canary.
        if mode == SandboxMode::Credentials {
            aft.worker_gh_fence = Some(WorkerGhFence::Unenforced);
        }
        let worker = reports::mount_line(&translated(&aft), &[]);
        let fence = if mode == SandboxMode::Credentials {
            "operator gh fence: unenforced (credentials profile)"
        } else {
            ""
        };
        // The mounts hide the session bus, so a worker's line does not name it.
        assert_eq!(
            worker,
            format!("sandbox-launch: profile={mode} backend=bwrap unenforced=[{fence}]")
        );
        let missing = ["app_launch", "app_launch_abstract_sockets"].map(String::from);
        let partial = reports::mount_line(&translated(&aft), &missing);
        let separator = if fence.is_empty() { "" } else { "," };
        assert_eq!(
            partial,
            format!("sandbox-launch: profile={mode} backend=bwrap unenforced=[app_launch,app_launch_abstract_sockets{separator}{fence}]")
        );
    }
    let mut strict = profile(root.path(), SandboxMode::Strict, true);
    strict.linux_mounts = Some(Default::default());
    let shared = translated(&strict);
    assert_eq!(
        reports::inner_landlock_line(&shared, &[]).unwrap(),
        "sandbox-launch: unenforced=[] nested_write_deny_paths=[]"
    );
    assert_eq!(
        reports::direct_landlock_line(SandboxMode::Strict, false, &shared, &["app_launch".into()]),
        format!("sandbox-launch: unenforced=[session_dbus_keyring,app_launch] nested_write_deny_paths=[]{SESSION_REASON}")
    );
}

#[test]
fn bubblewrap_refuses_a_gh_fence_the_inner_launcher_would_misreport() {
    let root = tempfile::tempdir().unwrap();
    for (mode, worker, fence) in [
        (SandboxMode::Credentials, true, None),
        (
            SandboxMode::Credentials,
            false,
            Some(WorkerGhFence::Unenforced),
        ),
        (SandboxMode::Strict, true, Some(WorkerGhFence::Unenforced)),
    ] {
        let mut aft = profile(root.path(), mode, worker);
        aft.worker_gh_fence = fence;
        let error = prepare_bubblewrap(&aft).unwrap_err();
        assert_eq!(
            error,
            format!(
                "the {mode} profile's worker gh fence state cannot be reported inside bubblewrap"
            )
        );
    }
    for (mode, worker, fence) in [
        (
            SandboxMode::Credentials,
            true,
            Some(WorkerGhFence::Unenforced),
        ),
        (SandboxMode::Standard, true, Some(WorkerGhFence::Unenforced)),
        (SandboxMode::Standard, false, None),
        (
            SandboxMode::Strict,
            true,
            Some(WorkerGhFence::Canary {
                paths: vec![root.path().join("canary")],
            }),
        ),
    ] {
        let mut aft = profile(root.path(), mode, worker);
        aft.worker_gh_fence = fence;
        reports::check_gh_fence_carries(&aft).unwrap();
    }
}

#[test]
fn hooks_print_nothing_for_files_that_stay_as_they_are() {
    let root = tempfile::tempdir().unwrap();
    let aft = profile(root.path(), SandboxMode::Strict, false);
    let skipped = ["user_owned_file_masked:/etc/ssh/a.conf".to_string()];
    let event = LaunchEvent::UserOwnedFilesSkipped { skipped: &skipped };
    let mut outer = hooks(&aft, Vec::new());
    outer.report(&event);
    assert!(outer.reports.lines().is_empty());
    let mut inner = InnerHooks::default();
    inner.report(&event);
    assert!(inner.reports.lines().is_empty());
}
