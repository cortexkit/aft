//! Starts through `systemd-run --scope`: the environment of the launcher and of
//! the command, and what a launcher that fails leaves in the captures.

use super::test_support::scopes::{require_manager, until, StopOnDrop};
use super::*;
use crate::bash_background::scope_start::{CaptureMarks, SESSION_KEYS};

const BUS_ERROR: &str = "Failed to connect to bus: No medium found";
const DAEMON_RUNTIME_DIR: &str = "/daemon/run";
const DAEMON_BUS: &str = "unix:path=/daemon/run/bus";

/// Stands in for `systemd-run`: it notes the session variables it was given,
/// then refuses if a file named `refuse` lies next to it, or runs the command
/// with an `INVOCATION_ID`, as the real one does.
fn fake_launcher(root: &Path) -> PathBuf {
    let launcher = root.join("systemd-run");
    let script = format!(
        r#"#!/bin/sh
if [ "$1" = --version ]; then echo 'systemd 254'; exit 0; fi
for arg in "$@"; do [ "$arg" = -- ] && start=1; done
[ -n "$start" ] || exit 0
printf '%s\n' "${{XDG_RUNTIME_DIR-unset}}" "${{DBUS_SESSION_BUS_ADDRESS-unset}}" > "${{0%/*}}/launcher-session"
if [ -e "${{0%/*}}/refuse" ]; then echo '{BUS_ERROR}' >&2; exit 1; fi
while [ "$1" != -- ]; do shift; done
shift
INVOCATION_ID=0123456789abcdef exec "$@"
"#
    );
    crate::executable_cache::write_executable(&launcher, script.as_bytes()).unwrap();
    launcher
}

fn registry_with_fake_launcher(root: &Path) -> BgTaskRegistry {
    let registry = BgTaskRegistry::default();
    registry
        .inner
        .task_scopes
        .set_launcher_for_test(fake_launcher(root));
    registry.configure_task_scope_runtime(true, Duration::from_secs(86400));
    registry
}

#[test]
fn task_scope_failed_placement_notice_and_saved_reason_hide_chat_secrets() {
    use super::super::{with_spawn_receipt, SpawnReceipt, StartupOutcome, TaskSlot};

    const SESSION: &str = "failed-placement";
    const SECRET: &str = "placement-fixture-7821";
    for scrub in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let registry = registry_with_fake_launcher(root.path());
        let mask = if scrub {
            registry.set_local_secret_scrubbing(true);
            let scope = serde_json::from_value(serde_json::json!({
                "owner":{"kind":"reserved","module_id":"prefrontal-core"},
                "ref":"failed-placement-head", "scope_epoch":1, "kind":"head", "owner_authorized":true
            })).unwrap();
            registry
                .register_local_secret_mask(
                    SESSION,
                    &scope,
                    "0123456789abcdef0123456789abcdef",
                    SECRET.as_bytes(),
                )
                .unwrap();
            crate::log_redact::SECRET_PLACEHOLDER
        } else {
            SECRET
        };
        let receipt = Arc::new(SpawnReceipt::new(Instant::now() + Duration::from_secs(30)));
        let error = with_spawn_receipt(receipt.clone(), || {
            super::super::task_scope::with_placement_reader_for_test(
                |_, _| Err(format!("scope placement failed: {SECRET}")),
                || {
                    registry.spawn_with_shell_in_slot_typed(
                        SpawnPlan::Unsandboxed,
                        "touch payload-ran",
                        super::super::BashShell::Bash,
                        "/bin/bash".into(),
                        SESSION.into(),
                        root.path().into(),
                        HashMap::new(),
                        super::super::HardKill::Default,
                        None,
                        root.path().into(),
                        TaskSlot::Foreground,
                        false,
                        false,
                        Some(root.path().into()),
                        true,
                    )
                },
            )
        })
        .unwrap_err();
        assert_eq!(error.to_string(), format!("scope placement failed: {mask}"));
        let StartupOutcome::Task(task_id) = receipt.expire() else {
            panic!("scope placement runs after the receipt commits");
        };
        let notices = registry.drain_completions_for_session(Some(SESSION));
        assert_eq!(notices.len(), 1);
        let expected = format!("Command did not run: scope placement failed: {mask}");
        assert_eq!(notices[0].output_preview, expected);
        let task = registry.task(&task_id).unwrap();
        let saved = super::super::persistence::read_task(&task.paths.json).unwrap();
        assert_eq!(
            saved.no_start_completion_text().as_deref(),
            Some(expected.as_str())
        );
        assert_eq!(saved.status, BgTaskStatus::Failed);
        // A watch can request a terminal snapshot without a saved notice.
        task.lock_state().unwrap().metadata.completion_preview = None;
        let snapshot = registry.completion_snapshot_for_task(&task).unwrap();
        assert_eq!(snapshot.output_preview, expected);
        assert!(snapshot.status_reason.is_none());
        assert!(!root.path().join("payload-ran").exists());
        registry.shutdown();
    }
}

/// The plan of a command that the person approved to run outside the sandbox.
fn host_plan(request: &HashMap<String, String>) -> SpawnPlan {
    SpawnPlan::Host {
        shell_path: "/bin/bash".into(),
        environment: crate::sandbox_spawn::approved_payload_environment(
            request,
            &std::env::temp_dir(),
        ),
    }
}

/// The plan of a sandboxed command. In place of AFT's launcher stands a script
/// that saves the environment it was given and then runs the command.
pub(super) fn sandboxed_plan(root: &Path) -> SpawnPlan {
    let launcher = root.join("sandbox-launcher");
    let script = r#"#!/bin/sh
cat /proc/$$/environ > "${0%/*}/launcher.env"
while [ "$1" != -- ]; do shift; done
shift
exec "$@"
"#;
    crate::executable_cache::write_executable(&launcher, script.as_bytes()).unwrap();
    let scratch = root.join("scratch");
    std::fs::create_dir_all(&scratch).unwrap();
    let mut profile = crate::sandbox_profile::SandboxProfile::build(
        vec![root.into()],
        vec![],
        vec![],
        vec![],
        vec![],
        vec![],
        vec![],
        scratch,
    )
    .unwrap();
    profile.mode = crate::config::SandboxMode::Standard;
    SpawnPlan::launcher_for_test(profile, launcher)
}

struct Start<'a> {
    plan: SpawnPlan,
    command: &'a str,
    request: HashMap<String, String>,
    mode: BgMode,
    scoped: bool,
    memory_mib: Option<u64>,
}

/// Start a command, wait for it to end, and return its task.
fn run(registry: &BgTaskRegistry, root: &Path, start: Start<'_>) -> Arc<BgTask> {
    let limit = super::super::HardKill::After(Duration::from_secs(60));
    let id = match start.mode {
        BgMode::Pipes => registry.spawn_with_shell_in_slot_typed(
            start.plan,
            start.command,
            super::super::BashShell::Bash,
            "/bin/bash".into(),
            "scope-start".into(),
            root.into(),
            start.request,
            limit,
            start.memory_mib,
            root.into(),
            super::super::TaskSlot::Background { max: 100 },
            false,
            false,
            Some(root.into()),
            start.scoped,
        ),
        BgMode::Pty => registry.spawn_pty_with_shell_typed(
            start.plan,
            start.command,
            super::super::BashShell::Bash,
            "/bin/bash".into(),
            "scope-start".into(),
            root.into(),
            start.request,
            limit,
            start.memory_mib,
            root.into(),
            100,
            false,
            false,
            Some(root.into()),
            24,
            80,
            start.scoped,
        ),
    }
    .unwrap();
    let task = registry.task(&id).unwrap();
    until(|| {
        registry.poll_task(&task).unwrap();
        registry.is_task_terminal(&id)
    });
    task
}

/// Copies the environment of a program it starts, of the shell itself, and of
/// the shell's parent.
const SAVE_ENVIRONMENT: &str = "cat /proc/self/environ > program.env; cat /proc/$$/environ > shell.env; cat /proc/$PPID/environ > parent.env 2>/dev/null; true";

/// A saved environment in a fixed order, with the task's own id masked.
fn saved_environment(root: &Path, name: &str, task_id: &str) -> Vec<String> {
    let bytes = std::fs::read(root.join(name)).unwrap();
    let text = String::from_utf8(bytes).unwrap().replace(task_id, "TASK");
    let mut entries: Vec<_> = text.split_terminator('\0').map(str::to_owned).collect();
    entries.sort();
    entries
}

#[test]
fn task_scope_start_gives_the_session_to_the_launcher_and_never_to_the_command() {
    const ROOT: &str = "AFT_TEST_SCOPE_SESSION_ROOT";
    let Some(root) = std::env::var_os(ROOT).map(PathBuf::from) else {
        // The daemon's environment is the test process's own, so set it in a
        // process that runs nothing else.
        let root = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "bash_background::registry::scope_start_tests::task_scope_start_gives_the_session_to_the_launcher_and_never_to_the_command",
                "--nocapture",
            ])
            .env(ROOT, root.path())
            .env("XDG_RUNTIME_DIR", DAEMON_RUNTIME_DIR)
            .env("DBUS_SESSION_BUS_ADDRESS", DAEMON_BUS)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(root.path().join("checked").exists(), "no case was checked");
        return;
    };
    let registry = registry_with_fake_launcher(&root);
    let session = |runtime_dir: &str, bus: &str| {
        HashMap::from([
            (SESSION_KEYS[0].to_owned(), runtime_dir.to_owned()),
            (SESSION_KEYS[1].to_owned(), bus.to_owned()),
        ])
    };
    for (name, request, worker) in [
        ("no session", HashMap::new(), false),
        (
            "own session",
            session("/own/$HOME run", "unix:path=/own/bus"),
            false,
        ),
        (
            "daemon's session",
            session(DAEMON_RUNTIME_DIR, DAEMON_BUS),
            false,
        ),
        (
            "worker",
            session(DAEMON_RUNTIME_DIR, "unix:path=/own/bus"),
            true,
        ),
    ] {
        for kind in ["approved", "unenforced", "sandboxed"] {
            for mode in [BgMode::Pipes, BgMode::Pty] {
                if kind == "sandboxed" && mode == BgMode::Pty {
                    // It gets no scope.
                    continue;
                }
                let case = format!("{name}, {kind}, {mode:?}");
                let start = |scoped| {
                    let plan = match kind {
                        "approved" => host_plan(&request),
                        "unenforced" => SpawnPlan::Unenforced {
                            mode: crate::config::SandboxMode::Credentials,
                            worker_gh_fence: worker,
                        },
                        _ => sandboxed_plan(&root),
                    };
                    let _ = std::fs::remove_file(root.join("launcher-session"));
                    let task = crate::sandbox_spawn::with_worker_jail(worker, || {
                        super::super::task_scope::with_placement_reader_for_test(
                            |_, id| Ok(format!("0::/aft.slice/aft-task-{id}.scope\n")),
                            || {
                                run(
                                    &registry,
                                    &root,
                                    Start {
                                        plan,
                                        command: SAVE_ENVIRONMENT,
                                        request: request.clone(),
                                        mode: mode.clone(),
                                        scoped,
                                        memory_mib: None,
                                    },
                                )
                            },
                        )
                    });
                    assert_eq!(
                        task.lock_state().unwrap().metadata.exit_code,
                        Some(0),
                        "{case}: the command's exit code was lost"
                    );
                    let mut files = vec!["program.env", "shell.env"];
                    if kind == "sandboxed" {
                        files.push("launcher.env");
                    }
                    files
                        .into_iter()
                        .map(|name| saved_environment(&root, name, &task.task_id))
                        .collect::<Vec<_>>()
                };
                let without_scope = start(false);
                assert!(!root.join("launcher-session").exists(), "{case}");
                let with_scope = start(true);
                assert_eq!(
                    std::fs::read_to_string(root.join("launcher-session")).unwrap(),
                    format!("{DAEMON_RUNTIME_DIR}\n{DAEMON_BUS}\n"),
                    "{case}: systemd-run did not get the daemon's session"
                );
                assert_eq!(with_scope, without_scope, "{case}");
                if name != "daemon's session" {
                    // A terminal command's parent is AFT itself, whose
                    // environment is the daemon's with or without a scope.
                    let files: &[&str] = if mode == BgMode::Pipes {
                        &["program.env", "shell.env", "parent.env"]
                    } else {
                        &["program.env", "shell.env"]
                    };
                    for file in files {
                        let environment = std::fs::read(root.join(file)).unwrap();
                        assert!(
                            !String::from_utf8_lossy(&environment).contains(DAEMON_BUS),
                            "{case}: {file} shows the daemon's bus address"
                        );
                    }
                }
            }
        }
    }
    std::fs::write(root.join("checked"), "").unwrap();
}

#[test]
fn task_scope_failed_start_leaves_no_trace_in_the_output() {
    for masked in [false, true] {
        for mode in [BgMode::Pipes, BgMode::Pty] {
            let root = tempfile::tempdir().unwrap();
            let registry = registry_with_fake_launcher(root.path());
            registry
                .inner
                .local_secret_scrubbing
                .store(masked, Ordering::Release);
            std::fs::write(root.path().join("refuse"), "").unwrap();
            let (task, log) = crate::logging::capture_log_lines(|| {
                run(
                    &registry,
                    root.path(),
                    Start {
                        plan: host_plan(&HashMap::new()),
                        command: "echo ran >> runs; echo output; echo error >&2",
                        request: HashMap::new(),
                        mode: mode.clone(),
                        scoped: true,
                        memory_mib: None,
                    },
                )
            });
            let case = format!("masked: {masked}, {mode:?}");
            assert!(root.path().join("launcher-session").exists(), "{case}");
            assert_eq!(
                std::fs::read_to_string(root.path().join("runs")).unwrap(),
                "ran\n",
                "{case}"
            );
            if mode == BgMode::Pipes {
                assert_eq!(
                    std::fs::read_to_string(&task.paths.stdout).unwrap(),
                    "output\n",
                    "{case}"
                );
                assert_eq!(
                    std::fs::read_to_string(&task.paths.stderr).unwrap(),
                    "error\n",
                    "{case}"
                );
            } else {
                assert_eq!(
                    std::fs::read_to_string(&task.paths.pty).unwrap(),
                    "output\r\nerror\r\n",
                    "{case}"
                );
            }
            assert!(
                log.iter().any(|line| line.contains(BUS_ERROR)),
                "{case}: the launcher's error is not in the log: {log:?}"
            );
        }
    }
}

fn unenforced_plan() -> SpawnPlan {
    SpawnPlan::Unenforced {
        mode: crate::config::SandboxMode::Credentials,
        worker_gh_fence: false,
    }
}

#[test]
fn task_scope_failed_start_keeps_the_unenforced_warning_once_in_pipes() {
    let root = tempfile::tempdir().unwrap();
    let layout = allocate_task_layout(root.path(), "scope-start").unwrap();
    let handles = TaskIoHandles::create(&layout, BgMode::Pipes, false).unwrap();
    let plan = unenforced_plan();
    write_unenforced_sandbox_warning(&plan, &handles, TaskArtifact::Stderr).unwrap();
    let marks = CaptureMarks::take(&handles).unwrap();
    let launch = super::super::task_scope::launch_for_test(&layout.paths.task_id);
    let shell = |script: &str| {
        Child::from(
            std::process::Command::new("/bin/sh")
                .args(["-c", script])
                .stdin(std::process::Stdio::piped())
                .stdout(handles.clone_file(TaskArtifact::Stdout).unwrap())
                .stderr(handles.clone_file(TaskArtifact::Stderr).unwrap())
                .spawn()
                .unwrap(),
        )
    };
    let mut launcher = shell(&format!(
        "echo '{BUS_ERROR}'; echo '{BUS_ERROR}' >&2; exit 1"
    ));
    // `wait` would close the launch gate, which must still be held.
    until(|| launcher.try_wait().unwrap().is_some());
    let retry = super::super::task_scope::with_stop_observer_for_test(
        |_| {},
        || BgTaskRegistry::default().place_task_scope(&mut launcher, &launch, &marks, None),
    );
    assert_eq!(retry, Ok(true));
    shell("echo output; echo error >&2").wait().unwrap();
    assert_eq!(
        std::fs::read_to_string(&layout.paths.stdout).unwrap(),
        "output\n"
    );
    assert_eq!(
        std::fs::read_to_string(&layout.paths.stderr).unwrap(),
        format!("{}error\n", plan.unenforced_warning().unwrap())
    );
}

#[test]
fn task_scope_failed_start_keeps_the_unenforced_warning_once_in_a_terminal() {
    let root = tempfile::tempdir().unwrap();
    let registry = registry_with_fake_launcher(root.path());
    std::fs::write(root.path().join("refuse"), "").unwrap();
    let layout = allocate_task_layout(root.path(), "scope-start").unwrap();
    let mut handles = TaskIoHandles::create(&layout, BgMode::Pty, false).unwrap();
    let plan = unenforced_plan();
    write_unenforced_sandbox_warning(&plan, &handles, TaskArtifact::Pty).unwrap();
    let task_id = &layout.paths.task_id;
    let scopes = &registry.inner.task_scopes;
    let launch = scopes
        .prepare(
            scopes.policy(true, None).unwrap(),
            task_id,
            super::super::HardKill::Default,
            None,
            root.path(),
        )
        .unwrap()
        .unwrap();
    let mut start = |scope| {
        spawn_pty_for_command(
            &registry,
            &plan,
            task_id,
            "scope-start",
            "echo output",
            super::super::BashShell::Bash,
            Path::new("/bin/bash"),
            &layout.paths,
            root.path(),
            &HashMap::new(),
            24,
            80,
            crossbeam_channel::unbounded().0,
            &mut handles,
            &mut None,
            &mut false,
            &mut None,
            &mut |_| Ok(()),
            false,
            scope,
        )
    };
    assert_eq!(
        start(Some((&launch, None))).err().as_deref(),
        Some(PTY_SCOPE_RETRY)
    );
    let runtime = start(None).unwrap();
    until(|| runtime.reader_done.load(Ordering::SeqCst));
    assert_eq!(
        std::fs::read_to_string(&layout.paths.pty).unwrap(),
        format!("{}output\r\n", plan.unenforced_warning().unwrap())
    );
}

#[test]
#[ignore = "requires a systemd user manager"]
fn task_scope_approved_host_command_runs_in_its_scope_with_its_own_environment() {
    require_manager();
    let command = format!(
        "{SAVE_ENVIRONMENT}; cat /proc/self/cgroup > cgroup; cat \"/sys/fs/cgroup$(cut -d: -f3 cgroup)/memory.max\" > memory.max"
    );
    for mode in [BgMode::Pipes, BgMode::Pty] {
        let root = tempfile::tempdir().unwrap();
        let registry = BgTaskRegistry::default();
        registry.configure_task_scope_runtime(true, Duration::from_secs(86400));
        let start = |scoped| {
            let task = run(
                &registry,
                root.path(),
                Start {
                    plan: host_plan(&HashMap::new()),
                    command: &command,
                    request: HashMap::new(),
                    mode: mode.clone(),
                    scoped,
                    memory_mib: scoped.then_some(64),
                },
            );
            let environment = ["program.env", "shell.env"]
                .map(|name| saved_environment(root.path(), name, &task.task_id));
            (task, environment)
        };
        let (_, without_scope) = start(false);
        let (task, with_scope) = start(true);
        let _stop = StopOnDrop::new(task.task_id.clone());
        let membership = std::fs::read_to_string(root.path().join("cgroup")).unwrap();
        assert!(
            super::super::task_scope::matches_membership(&task.task_id, &membership),
            "{mode:?}: the approved command ran outside its scope: {membership}"
        );
        assert_eq!(
            std::fs::read_to_string(root.path().join("memory.max")).unwrap(),
            "67108864\n",
            "{mode:?}"
        );
        assert_eq!(with_scope, without_scope, "{mode:?}");
        let output = if mode == BgMode::Pipes {
            &task.paths.stderr
        } else {
            &task.paths.pty
        };
        assert_eq!(std::fs::read_to_string(output).unwrap(), "", "{mode:?}");
    }
}
