use super::super::{persistence::read_task, HardKill};
use super::*;

#[test]
fn task_scope_report_only_deadline_has_safe_kill_reason() {
    for source in [HardKillSource::Scope, HardKillSource::ScopedDefault] {
        assert_eq!(
            hard_kill_reason(HardKillDeadline {
                limit_ms: 1000,
                source
            }),
            "killed by AFT's task time limit of 1s (exit 124)",
        );
    }
}

#[test]
fn task_scope_failed_spawn_logs_stop_error_once_and_keeps_kill_result() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("cgroup.kill"), "0").unwrap();
    let id = random_slug();
    let registry = BgTaskRegistry::default();
    registry
        .inner
        .task_scopes
        .register(super::super::task_scope::handle_for_test(
            &id,
            root.path().into(),
        ));
    let launch = super::super::task_scope::launch_for_test(&id);
    let (_, lines) = crate::logging::capture_log_lines(|| {
        super::super::task_scope::with_stop_error_for_test(|| {
            for _ in 0..2 {
                let mut child = Child::from(
                    std::process::Command::new("/bin/sh")
                        .args(["-c", "exit 0"])
                        .spawn()
                        .unwrap(),
                );
                let pid = child.id() as i32;
                registry
                    .cleanup_failed_scope_spawn(&id, &mut child, Some(&launch))
                    .unwrap();
                let mut status = 0;
                assert_eq!(
                    unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) },
                    -1
                );
                assert_eq!(
                    std::io::Error::last_os_error().raw_os_error(),
                    Some(libc::ECHILD)
                );
            }
        });
    });
    let message = format!("task scope aft-task-{id}.scope could not be stopped");
    assert_eq!(
        lines.iter().filter(|line| line.contains(&message)).count(),
        1,
        "failed spawn swallowed the scope-stop error"
    );
    assert!(!lines
        .iter()
        .any(|line| line.contains("injected stop error text")));
}

#[test]
fn task_scope_failed_spawn_stops_and_reaps_after_kill_error() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("cgroup.kill")).unwrap();
    let id = random_slug();
    let registry = BgTaskRegistry::default();
    registry
        .inner
        .task_scopes
        .register(super::super::task_scope::handle_for_test(
            &id,
            root.path().into(),
        ));
    let launch = super::super::task_scope::launch_for_test(&id);
    let mut child = Child::from(
        std::process::Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap(),
    );
    let pid = child.id() as i32;
    let stopped = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let observed = stopped.clone();
    let result = super::super::task_scope::with_stop_observer_for_test(
        move |unit| observed.borrow_mut().push(unit.to_owned()),
        || registry.cleanup_failed_scope_spawn(&id, &mut child, Some(&launch)),
    );
    assert!(result.is_err());
    assert_eq!(stopped.borrow().len(), 1, "kill error skipped scope stop");
    let mut status = 0;
    assert_eq!(
        unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) },
        -1
    );
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ECHILD)
    );
}

#[test]
fn task_scope_placement_never_retries_a_released_gate() {
    use std::io::Write;
    let root = tempfile::tempdir().unwrap();
    let launch = super::super::task_scope::launch_for_test(&random_slug());
    let marker = root.path().join("payload-count");
    let child = std::process::Command::new("/bin/sh")
        .args([
            "-c",
            &format!("read ready; printf x >> '{}'; exit 0", marker.display()),
        ])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // Wait through AFT's own handle, which remembers the exit. A child reaped
    // before that would fail the placement with ECHILD, whatever the gate did.
    let mut child = Child::from(child);
    child.stdin.take().unwrap().write_all(b"run\n").unwrap();
    child.wait().unwrap();
    let r = BgTaskRegistry::default();
    let result = r.place_task_scope(&mut child, &launch, &Default::default(), None);
    assert!(
        result.unwrap_err().contains("exited before placement"),
        "released gate allowed a payload retry"
    );
    assert_eq!(std::fs::read_to_string(marker).unwrap(), "x");
}

#[test]
fn task_scope_placement_refuses_a_live_unplaced_child() {
    let id = random_slug();
    let launch = super::super::task_scope::launch_for_test(&id);
    let mut command = std::process::Command::new("/bin/sh");
    command
        .args(["-c", "read ready; exit 0"])
        .stdin(std::process::Stdio::piped());
    super::super::process::start_new_session(&mut command);
    let mut child = Child::from(command.spawn().unwrap());
    let stopped = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let observed = stopped.clone();
    let result = super::super::task_scope::with_stop_observer_for_test(
        move |unit| observed.borrow_mut().push(unit.to_owned()),
        || {
            BgTaskRegistry::default().place_task_scope(
                &mut child,
                &launch,
                &Default::default(),
                None,
            )
        },
    );
    assert!(result
        .as_ref()
        .unwrap_err()
        .contains("task scope placement timed out"));
    assert_eq!(
        *stopped.borrow(),
        vec![super::super::task_scope::scope_unit(&id).unwrap()]
    );
    assert!(
        child.try_wait().unwrap().is_some(),
        "unplaced child was not reaped"
    );
}

use super::test_support::scopes::{require_manager, scope_stopped, until, StopOnDrop};
struct ModuleScopeGuard {
    unit: String,
    root: std::path::PathBuf,
    child: Option<std::process::Child>,
}

impl Drop for ModuleScopeGuard {
    fn drop(&mut self) {
        if let Ok(id) = std::fs::read_to_string(self.root.join("task-id")) {
            if let Ok(Some(scope)) = super::super::task_scope::lookup(&id) {
                let _ = scope.stop();
            }
        }
        let _ = super::super::task_scope::user_manager_command(std::path::Path::new("systemctl"))
            .args(["--user", "stop", &self.unit])
            .status();
        if let Some(child) = self.child.as_mut() {
            let _ = child.wait();
        }
    }
}

#[test]
fn task_scope_module_helper() {
    let Some(root) = std::env::var_os("AFT_TEST_TASK_SCOPE_MODULE_ROOT") else {
        return;
    };
    let root = std::path::PathBuf::from(root);
    let cap = std::fs::read_to_string(root.join("cap"))
        .ok()
        .map(|value| value.parse::<u64>().unwrap());
    let registry = BgTaskRegistry::default();
    let plan = if root.join("sandboxed").exists() {
        super::scope_start_tests::sandboxed_plan(&root)
    } else {
        SpawnPlan::Unsandboxed
    };
    let id = scope_spawn_with_plan(
        &registry,
        &root,
        plan,
        "echo before; while [ ! -e release ]; do sleep .02; done; echo after; exit 7",
        super::super::HardKill::After(Duration::from_secs(120)),
        cap,
    );
    std::fs::write(root.join("task-id"), id).unwrap();
    std::fs::write(root.join("module-pid"), std::process::id().to_string()).unwrap();
    loop {
        std::thread::sleep(Duration::from_secs(1));
    }
}

#[test]
#[ignore = "requires a systemd user manager"]
fn task_scope_survives_module_cgroup_kill() {
    require_manager();
    for (cap, downtime_exit, sandboxed) in [
        (None, false, false),
        (Some(64), false, false),
        (None, true, false),
        (None, false, true),
        (Some(64), true, true),
    ] {
        let root = tempfile::tempdir().unwrap();
        if sandboxed {
            std::fs::write(root.path().join("sandboxed"), "").unwrap();
        }
        if let Some(cap) = cap {
            std::fs::write(root.path().join("cap"), cap.to_string()).unwrap();
        }
        let mut module = ModuleScopeGuard {
            unit: format!("aft-test-module-{}.scope", random_slug()),
            root: root.path().into(),
            child: None,
        };
        module.child = Some(
            std::process::Command::new("systemd-run")
                .args(["--user", "--scope", "--collect", "--quiet"])
                .arg(format!("--unit={}", module.unit))
                .args([
                    "--property=RuntimeMaxSec=180s",
                    "--property=TimeoutStopSec=2s",
                ])
                .arg(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "bash_background::registry::task_scope_tests::task_scope_module_helper",
                    "--nocapture",
                ])
                .env("AFT_TEST_TASK_SCOPE_MODULE_ROOT", root.path())
                .spawn()
                .unwrap(),
        );
        until(|| {
            std::fs::read_to_string(root.path().join("module-pid"))
                .ok()
                .is_some_and(|text| text.parse::<u32>().is_ok())
        });
        let id = std::fs::read_to_string(root.path().join("task-id")).unwrap();
        let pid = std::fs::read_to_string(root.path().join("module-pid"))
            .unwrap()
            .parse::<u32>()
            .unwrap();
        assert_ne!(pid, std::process::id());
        let module_cgroup = super::super::task_scope::current_cgroup(pid).unwrap();
        assert_eq!(
            module_cgroup.file_name().unwrap().to_str().unwrap(),
            module.unit
        );
        let task_scope = super::super::task_scope::lookup(&id)
            .unwrap()
            .expect("task scope missing before module kill");
        assert_eq!(
            task_scope.cgroup().parent().unwrap().file_name().unwrap(),
            "aft.slice"
        );
        assert!(
            !task_scope.cgroup().starts_with(&module_cgroup),
            "task is nested in the module cgroup"
        );
        let layout =
            super::super::persistence::resolve_task(root.path(), "task-scope", &id).unwrap();
        if cap.is_some() {
            let policy = read_task_at(&layout).unwrap().memory_policy.unwrap();
            assert_eq!(policy.cgroup.as_deref(), Some(task_scope.cgroup()));
            assert!(!policy.cgroup.unwrap().starts_with(&module_cgroup));
        }
        until(|| std::fs::read_to_string(&layout.paths.stdout).unwrap_or_default() == "before\n");
        use std::io::Write;
        std::fs::OpenOptions::new()
            .write(true)
            .open(module_cgroup.join("cgroup.kill"))
            .unwrap()
            .write_all(b"1")
            .unwrap();
        until(|| module.child.as_mut().unwrap().try_wait().unwrap().is_some());
        if downtime_exit {
            std::fs::write(root.path().join("release"), "1").unwrap();
            until(|| {
                read_exit_marker(&layout.paths).ok().flatten()
                    == Some(super::super::persistence::ExitMarker::Code(7))
            });
        }
        let registry = BgTaskRegistry::default();
        registry.configure_task_scope_runtime(true, Duration::from_secs(86400));
        registry.replay_session(root.path(), "task-scope").unwrap();
        if !downtime_exit {
            assert_eq!(
                registry
                    .task(&id)
                    .unwrap()
                    .lock_state()
                    .unwrap()
                    .metadata
                    .status,
                super::super::BgTaskStatus::Running
            );
            std::fs::write(root.path().join("release"), "1").unwrap();
        }
        until(|| {
            let task = registry.task(&id).unwrap();
            registry.poll_task(&task).unwrap();
            task.is_terminal()
        });
        let status = registry
            .status(&id, "task-scope", None, None, 1024)
            .unwrap();
        assert_eq!(status.exit_code, Some(7));
        assert_ne!(status.info.status, super::super::BgTaskStatus::FateUnknown);
        assert_eq!(
            std::fs::read_to_string(&layout.paths.stdout).unwrap(),
            "before\nafter\n"
        );
        assert_eq!(std::fs::read_to_string(&layout.paths.stderr).unwrap(), "");
        until(|| {
            registry
                .pending_completions_for_session("task-scope")
                .iter()
                .any(|completion| completion.task_id == id)
        });
        assert_eq!(
            registry
                .pending_completions_for_session("task-scope")
                .iter()
                .filter(|completion| completion.task_id == id)
                .count(),
            1
        );
        assert_eq!(
            registry.ack_completions_for_session(Some("task-scope"), &[id.clone()]),
            vec![id.clone()]
        );
        registry.detach();
        let third = BgTaskRegistry::default();
        third.configure_task_scope_runtime(true, Duration::from_secs(86400));
        third.replay_session(root.path(), "task-scope").unwrap();
        assert!(third
            .pending_completions_for_session("task-scope")
            .iter()
            .all(|completion| completion.task_id != id));
    }
}

#[test]
#[ignore = "requires a systemd user manager"]
fn task_scope_deadline_survives_durable_starting_checkpoint() {
    require_manager();
    struct Release(std::sync::mpsc::Sender<()>);
    impl Drop for Release {
        fn drop(&mut self) {
            let _ = self.0.send(());
        }
    }
    let root = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    registry.configure_task_scope_runtime(true, Duration::from_secs(60));
    let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    *registry.inner.before_bootstrap_release.lock().unwrap() = Some((arrived_tx, release_rx));
    let release = Release(release_tx);
    let spawning = registry.clone();
    let project = root.path().to_path_buf();
    let worker = std::thread::spawn(move || {
        spawning.spawn_with_shell_in_slot_typed(
            SpawnPlan::Unsandboxed,
            "sleep 60",
            super::super::BashShell::Bash,
            PathBuf::from("/bin/bash"),
            "task-scope".into(),
            project.clone(),
            HashMap::new(),
            super::super::HardKill::Default,
            None,
            project.clone(),
            super::super::TaskSlot::Background { max: 4 },
            true,
            false,
            Some(project),
            true,
        )
    });
    let id = arrived_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let _stop = StopOnDrop::new(id.clone());
    let layout = super::super::persistence::resolve_task(root.path(), "task-scope", &id).unwrap();
    let saved = read_task_at(&layout).unwrap();
    assert_eq!(saved.status, super::super::BgTaskStatus::Starting);
    let recovered = BgTaskRegistry::default();
    recovered.inner.shutdown.store(true, Ordering::SeqCst);
    recovered
        .insert_rehydrated_task(saved.clone(), layout.paths.clone(), true)
        .unwrap();
    assert_eq!(
        recovered
            .hard_kill_deadline(&id, "task-scope")
            .unwrap()
            .limit_ms,
        60000,
        "durable checkpoint lost the earlier scope deadline"
    );
    let mut old_record = saved;
    old_record.task_scope_runtime_ms = None;
    assert_eq!(
        HardKillDeadline::reported(&old_record, true)
            .unwrap()
            .limit_ms,
        DEFAULT_BG_TIMEOUT.as_millis() as u64,
        "old records invented a scope deadline"
    );
    drop(release);
    assert_eq!(worker.join().unwrap().unwrap(), id);
    registry.kill(&id, "task-scope").unwrap();
}

fn scope_spawn(
    r: &BgTaskRegistry,
    root: &Path,
    command: &str,
    limit: super::super::HardKill,
    cap: Option<u64>,
) -> String {
    scope_spawn_with_plan(r, root, SpawnPlan::Unsandboxed, command, limit, cap)
}

fn scope_spawn_with_plan(
    r: &BgTaskRegistry,
    root: &Path,
    plan: SpawnPlan,
    command: &str,
    limit: super::super::HardKill,
    cap: Option<u64>,
) -> String {
    r.configure_task_scope_runtime(true, Duration::from_secs(86400));
    r.spawn_with_shell_in_slot_typed(
        plan,
        command,
        super::super::BashShell::Bash,
        PathBuf::from("/bin/bash"),
        "task-scope".into(),
        root.to_owned(),
        HashMap::from([(LINUX_SCOPE_ENV.into(), "1".into())]),
        limit,
        cap,
        root.to_owned(),
        super::super::TaskSlot::Background { max: 8 },
        true,
        false,
        Some(root.to_owned()),
        true,
    )
    .unwrap()
}

#[test]
fn task_scope_timeout_extension_fits_the_new_launch_backstop() {
    let root = tempfile::tempdir().unwrap();
    let launcher = root.path().join("systemd-run");
    crate::executable_cache::write_executable(
        &launcher,
        b"#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'systemd 254'; exit 0; fi\nwhile [ $# -gt 0 ]; do\n case \"$1\" in\n /bin/true) exit 0 ;;\n --) shift; exec \"$@\" ;;\n esac\n shift\ndone\nexit 1\n",
    )
    .unwrap();
    let registry = BgTaskRegistry::default();
    registry.inner.task_scopes.set_launcher_for_test(launcher);
    let id = super::super::task_scope::with_placement_reader_for_test(
        |_, id| Ok(format!("0::/aft.slice/aft-task-{id}.scope\n")),
        || {
            scope_spawn(
                &registry,
                root.path(),
                "sleep 30",
                HardKill::After(Duration::from_secs(60)),
                None,
            )
        },
    );
    let task = registry.task(&id).unwrap();
    let pgid = task.lock_state().unwrap().metadata.pgid.unwrap();
    let extra = std::num::NonZeroU64::new(300_000).unwrap();
    let result = registry.extend_hard_kill(&id, "task-scope", extra, &[None]);
    let saved = read_task(&task.paths.json).unwrap();
    // The launcher is fake, so its process is not actually in the fake cgroup.
    unsafe { libc::killpg(pgid, libc::SIGKILL) };
    assert_eq!(saved.task_scope_runtime_ms, Some(86_400_000));
    assert_eq!(result, Ok(360_000));
    assert_eq!(saved.timeout_ms, Some(360_000));
}

fn saved_scoped_timeout(
    root: &Path,
    runtime_ms: Option<u64>,
    default_hard_kill: bool,
) -> (BgTaskRegistry, String, TaskPaths) {
    let registry = BgTaskRegistry::default();
    registry.inner.shutdown.store(true, Ordering::SeqCst);
    let id = random_slug();
    let layout = super::super::persistence::create_task_layout(root, "task-scope", &id).unwrap();
    let timeout_ms = if default_hard_kill {
        DEFAULT_BG_TIMEOUT.as_millis() as u64
    } else {
        60_000
    };
    let mut metadata = PersistedTask::starting(
        id.clone(),
        "task-scope".into(),
        "sleep 30".into(),
        root.into(),
        Some(root.into()),
        Some(timeout_ms),
        false,
        false,
    );
    metadata.status = super::super::BgTaskStatus::Running;
    metadata.default_hard_kill = default_hard_kill;
    metadata.task_scope_runtime_ms = runtime_ms;
    write_task_at(&layout, &metadata).unwrap();
    registry.set_worker_wait_window(Duration::from_secs(1));
    registry
        .inner
        .task_scopes
        .register(super::super::task_scope::handle_for_test(&id, root.into()));
    registry
        .insert_rehydrated_task(read_task_at(&layout).unwrap(), layout.paths.clone(), true)
        .unwrap();
    (registry, id, layout.paths)
}

#[test]
fn task_scope_timeout_extension_refuses_to_exceed_the_saved_backstop() {
    let root = tempfile::tempdir().unwrap();
    let (registry, id, paths) = saved_scoped_timeout(root.path(), Some(1_920_000), true);
    let extra = std::num::NonZeroU64::new(60_001).unwrap();
    assert_eq!(
        registry.extend_hard_kill(&id, "task-scope", extra, &[None]),
        Err(ExtendHardKillError::TooLarge)
    );
    assert_eq!(read_task(&paths.json).unwrap().timeout_ms, Some(1_800_000));
    assert_eq!(
        registry
            .hard_kill_deadline(&id, "task-scope")
            .unwrap()
            .limit_ms,
        1_800_000
    );

    let exact = std::num::NonZeroU64::new(60_000).unwrap();
    assert_eq!(
        registry.extend_hard_kill(&id, "task-scope", exact, &[None]),
        Ok(1_860_000)
    );
    let saved = read_task(&paths.json).unwrap();
    assert_eq!(saved.timeout_ms, Some(1_860_000));
    assert_eq!(saved.task_scope_runtime_ms, Some(1_920_000));
}

#[test]
fn task_scope_timeout_extension_refuses_adopted_legacy_scopes() {
    for default_hard_kill in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let (registry, id, paths) = saved_scoped_timeout(root.path(), None, default_hard_kill);
        let before = read_task(&paths.json).unwrap().timeout_ms.unwrap();
        assert_eq!(
            registry.extend_hard_kill(&id, "task-scope", std::num::NonZeroU64::MIN, &[None]),
            Err(ExtendHardKillError::TooLarge)
        );
        assert_eq!(read_task(&paths.json).unwrap().timeout_ms, Some(before));
        assert_eq!(
            registry
                .hard_kill_deadline(&id, "task-scope")
                .unwrap()
                .limit_ms,
            before
        );
    }
}

#[test]
#[ignore = "requires a systemd user manager"]
fn task_scope_timeout_extension_survives_real_replay() {
    require_manager();
    let root = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let id = scope_spawn(
        &registry,
        root.path(),
        "sleep 30",
        HardKill::After(Duration::from_secs(60)),
        None,
    );
    let _stop = StopOnDrop::new(id.clone());
    let extra = std::num::NonZeroU64::new(300_000).unwrap();
    assert_eq!(
        registry.extend_hard_kill(&id, "task-scope", extra, &[None]),
        Ok(360_000)
    );
    registry.detach();

    let restarted = BgTaskRegistry::default();
    restarted.configure_task_scope_runtime(true, Duration::from_secs(86_400));
    restarted.replay_session(root.path(), "task-scope").unwrap();
    assert_eq!(
        restarted
            .hard_kill_deadline(&id, "task-scope")
            .unwrap()
            .limit_ms,
        360_000
    );
    assert_eq!(
        restarted.extend_hard_kill(&id, "task-scope", extra, &[None]),
        Ok(660_000)
    );
}

/// Once a password is known in a chat, a process of AFT's masks what each of
/// its commands prints. That process joins the command's scope.
#[test]
#[ignore = "requires a systemd user manager"]
fn task_scope_takes_in_the_reader_that_masks_the_output() {
    require_manager();
    let root = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    registry.set_local_secret_scrubbing(true);
    let lifetime = serde_json::from_value(serde_json::json!({
        "owner": {"kind": "reserved", "module_id": "prefrontal-core"},
        "ref": "scope-head", "scope_epoch": 1, "kind": "head", "owner_authorized": true
    }))
    .unwrap();
    registry
        .register_local_secret_mask(
            "task-scope",
            &lifetime,
            &"0f".repeat(16),
            b"known-pass-1230",
        )
        .unwrap();
    for cap in [None, Some(64)] {
        let marker = root.path().join("go");
        let _ = std::fs::remove_file(&marker);
        let id = scope_spawn(
            &registry,
            root.path(),
            // The reader holds back the last bytes, which could begin the password.
            "printf 'first %0400d known-pass-1230\\n' 0; until [ -e go ]; do sleep 0.05; done; echo last",
            HardKill::Default,
            cap,
        );
        let _stop = StopOnDrop::new(id.clone());
        let task = registry.task(&id).unwrap();
        until(|| {
            std::fs::read_to_string(&task.paths.stdout).is_ok_and(|text| text.contains("first"))
        });
        let scope = registry.inner.task_scopes.get(&id).unwrap();
        let members = std::fs::read_to_string(scope.cgroup().join("cgroup.procs")).unwrap();
        let readers = members
            .lines()
            .filter(|pid| {
                std::fs::read_to_string(format!("/proc/{pid}/cmdline"))
                    .is_ok_and(|args| args.contains("output_reader::spawn::entry_fixture"))
            })
            .count();
        assert_eq!(readers, 1, "{members}");
        std::fs::write(&marker, "").unwrap();
        until(|| task.is_terminal());
        let output = std::fs::read_to_string(&task.paths.stdout).unwrap();
        assert!(output.contains("last"), "{output}");
        assert!(!output.contains("known-pass-1230"), "{output}");
    }
}

#[test]
fn task_scope_stopped_requires_empty_or_missing_events() {
    let root = tempfile::tempdir().unwrap();
    let events = root.path().join("cgroup.events");
    assert!(scope_stopped(&events));
    std::fs::write(&events, "populated 1\n").unwrap();
    assert!(!scope_stopped(&events));
    std::fs::write(&events, "populated 0\n").unwrap();
    assert!(scope_stopped(&events));
    assert!(std::panic::catch_unwind(|| scope_stopped(root.path())).is_err());
}

#[test]
#[ignore = "requires a systemd user manager"]
fn task_scope_spawn_has_named_membership() {
    require_manager();
    let root = tempfile::tempdir().unwrap();
    let r = BgTaskRegistry::default();
    let id = scope_spawn(
        &r,
        root.path(),
        "sleep 60",
        super::super::HardKill::After(Duration::from_secs(90)),
        None,
    );
    let _stop = StopOnDrop::new(id.clone());
    let task = r.task(&id).unwrap();
    let pid = task.lock_state().unwrap().metadata.child_pid.unwrap();
    let text = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap();
    let result = super::super::task_scope::matches_membership(&id, &text);
    r.kill(&id, "task-scope").unwrap();
    assert!(result, "task is still in the module kill domain: {text}");
}

#[test]
#[ignore = "requires a systemd user manager"]
fn task_scope_memory_uses_the_task_scope() {
    require_manager();
    let root = tempfile::tempdir().unwrap();
    let r = BgTaskRegistry::default();
    let id = scope_spawn(
        &r,
        root.path(),
        "sleep 60",
        super::super::HardKill::Default,
        Some(64),
    );
    let _stop = StopOnDrop::new(id.clone());
    let task = r.task(&id).unwrap();
    let policy = task
        .lock_state()
        .unwrap()
        .metadata
        .memory_policy
        .clone()
        .unwrap();
    let path = policy.cgroup.clone().unwrap();
    let max = std::fs::read_to_string(path.join("memory.max")).unwrap();
    let swap = std::fs::read_to_string(path.join("memory.swap.max")).unwrap();
    let group = std::fs::read_to_string(path.join("memory.oom.group")).unwrap();
    r.kill(&id, "task-scope").unwrap();
    assert_eq!(
        path.file_name().unwrap().to_str().unwrap(),
        format!("aft-task-{id}.scope")
    );
    assert_eq!(max.trim(), "67108864");
    assert_eq!(swap.trim(), "0");
    assert_eq!(group.trim(), "1");
}

#[test]
#[ignore = "requires active bubblewrap and a systemd user manager with the memory controller"]
fn bwrap_composition_memory_uses_the_real_task_scope() {
    use crate::sandbox_spawn::bwrap_composition_fixture::Fixture;
    let root = tempfile::tempdir().unwrap();
    let Some(fixture) = Fixture::new(root.path()) else {
        return;
    };
    require_manager();
    let r = BgTaskRegistry::default();
    let id = scope_spawn_with_plan(
        &r,
        &fixture.root,
        fixture.plan(),
        &format!(
            "{} printf '%s\\n' \"$$\" > payload-pid; exec sleep 60",
            fixture.oracle()
        ),
        super::super::HardKill::Default,
        Some(64),
    );
    let _stop = StopOnDrop::new(id.clone());
    let task = r.task(&id).unwrap();
    let pid_file = fixture.root.join("payload-pid");
    until(|| std::fs::read_to_string(&pid_file).is_ok_and(|s| !s.is_empty()));
    let pid = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse::<u32>()
        .unwrap();
    let policy = task
        .lock_state()
        .unwrap()
        .metadata
        .memory_policy
        .clone()
        .unwrap();
    let path = policy
        .cgroup
        .expect("expected kernel cap, not the userspace RSS fallback");
    let member = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap();
    assert!(
        super::super::task_scope::matches_membership(&id, &member),
        "{member}"
    );
    assert_eq!(
        std::fs::read_to_string(path.join("memory.max"))
            .unwrap()
            .trim(),
        "67108864"
    );
    assert_eq!(
        std::fs::read_to_string(path.join("memory.swap.max"))
            .unwrap()
            .trim(),
        "0"
    );
    assert_eq!(
        std::fs::read_to_string(path.join("memory.oom.group"))
            .unwrap()
            .trim(),
        "1"
    );
    r.kill(&id, "task-scope").unwrap();
    fixture.assert_report(
        &r.status(&id, "task-scope", None, None, 0)
            .unwrap()
            .output_preview,
    );
}

#[test]
#[ignore = "requires a systemd user manager"]
fn task_scope_memory_denied_setup_keeps_payload_gate_closed() {
    require_manager();
    let root = tempfile::tempdir().unwrap();
    let r = BgTaskRegistry::default();
    r.configure_task_scope_runtime(true, Duration::from_secs(86400));
    let result = super::super::task_scope::with_oom_group_error_for_test(|| {
        r.spawn_with_shell_in_slot_typed(
            SpawnPlan::Unsandboxed,
            "printf unsafe > payload-ran",
            super::super::BashShell::Bash,
            PathBuf::from("/bin/bash"),
            "denied-group".into(),
            root.path().into(),
            HashMap::new(),
            super::super::HardKill::Default,
            Some(64),
            root.path().into(),
            super::super::TaskSlot::Background { max: 8 },
            false,
            false,
            None,
            true,
        )
    });
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("memory.oom.group write denied"));
    assert!(!root.path().join("payload-ran").exists());
}

#[test]
#[ignore = "requires a systemd user manager"]
fn task_scope_kill_reaches_setsid_descendant() {
    require_manager();
    let root = tempfile::tempdir().unwrap();
    let r = BgTaskRegistry::default();
    let command = "setsid /bin/sh -c 'trap \"\" TERM; echo $$ > escaped; while :; do sleep 1; done' & while [ ! -s escaped ]; do sleep .02; done; sleep 60";
    let id = scope_spawn(
        &r,
        root.path(),
        command,
        super::super::HardKill::Default,
        None,
    );
    let _stop = StopOnDrop::new(id.clone());
    until(|| root.path().join("escaped").exists());
    let scope = super::super::task_scope::lookup(&id).unwrap().unwrap();
    r.kill(&id, "task-scope").unwrap();
    until(|| scope_stopped(&scope.cgroup().join("cgroup.events")));
}

#[test]
fn task_scope_kill_signals_the_scope_instead_of_the_group_number() {
    let root = tempfile::tempdir().unwrap();
    let r = BgTaskRegistry::default();
    r.inner.shutdown.store(true, Ordering::SeqCst);
    let id = r
        .spawn(
            SpawnPlan::Unsandboxed,
            "echo ready; sleep 60",
            "order".into(),
            root.path().into(),
            HashMap::new(),
            super::super::HardKill::Default,
            None,
            root.path().into(),
            8,
            false,
            false,
            None,
        )
        .unwrap();
    let task = r.task(&id).unwrap();
    until(|| {
        std::fs::read_to_string(&task.paths.stdout)
            .unwrap_or_default()
            .contains("ready")
    });
    let pgid = task.lock_state().unwrap().metadata.pgid.unwrap();
    // The fake scope lists the command's processes; its kill switch is inert,
    // so only the scope's own SIGTERM can stop them.
    let members = super::super::process::live_process_group_members(pgid).unwrap();
    let procs: String = members
        .identities
        .iter()
        .map(|identity| format!("{}\n", identity.pid))
        .collect();
    let cgroup = root.path().join("fake-cgroup");
    std::fs::create_dir(&cgroup).unwrap();
    std::fs::write(cgroup.join("cgroup.kill"), "0").unwrap();
    std::fs::write(cgroup.join("cgroup.procs"), procs).unwrap();
    r.inner
        .task_scopes
        .register(super::super::task_scope::handle_for_test(
            &id,
            cgroup.clone(),
        ));
    let events = Arc::new(Mutex::new(Vec::new()));
    super::super::process::test_hooks::with_signal_events(pgid, events.clone(), || {
        super::super::task_scope::with_kill_events_for_test(events.clone(), || {
            r.kill(&id, "order").unwrap()
        })
    });
    let stopped = super::super::process::group_exited(pgid);
    unsafe {
        libc::killpg(pgid, libc::SIGKILL);
    }
    assert_eq!(*events.lock().unwrap(), vec!["scope-term", "scope-kill"]);
    assert_eq!(
        std::fs::read_to_string(cgroup.join("cgroup.kill")).unwrap(),
        "1"
    );
    assert!(stopped, "the scope's SIGTERM did not stop the command");
}

#[test]
fn task_scope_kill_reports_killed_when_scope_is_collected_during_open() {
    use super::super::task_scope::{handle_for_test, with_scope_kill_open_error_for_test};

    let root = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    registry.inner.shutdown.store(true, Ordering::SeqCst);
    let session = "collected-scope";
    let id = registry
        .spawn(
            SpawnPlan::Unsandboxed,
            "echo ready; sleep 60",
            session.into(),
            root.path().into(),
            HashMap::new(),
            super::super::HardKill::Default,
            None,
            root.path().into(),
            8,
            false,
            false,
            None,
        )
        .unwrap();
    let task = registry.task(&id).unwrap();
    until(|| {
        std::fs::read_to_string(&task.paths.stdout)
            .unwrap_or_default()
            .contains("ready")
    });
    let pid = {
        let state = task.lock_state().unwrap();
        let TaskRuntime::Piped(Some(child)) = &state.runtime else {
            panic!("registry must still own the running child");
        };
        child.id() as libc::pid_t
    };
    let cgroup = root.path().join("fake-cgroup");
    std::fs::create_dir(&cgroup).unwrap();
    std::fs::write(cgroup.join("cgroup.kill"), "0").unwrap();
    // A real scope lists its processes; the scope's SIGTERM reaches them.
    let pgid = task.lock_state().unwrap().metadata.pgid.unwrap();
    let procs: String = super::super::process::process_group_identities(pgid)
        .unwrap()
        .iter()
        .map(|identity| format!("{}\n", identity.pid))
        .collect();
    std::fs::write(cgroup.join("cgroup.procs"), procs).unwrap();
    registry
        .inner
        .task_scopes
        .register(handle_for_test(&id, cgroup.clone()));

    let snapshot = with_scope_kill_open_error_for_test(
        move |path| {
            assert_eq!(path, cgroup.join("cgroup.kill"));
            // Linux can find cgroup.kill by path and then return ENODEV from
            // open if systemd removes the empty scope in between.
            std::fs::remove_dir_all(&cgroup).unwrap();
            std::io::Error::from_raw_os_error(libc::ENODEV)
        },
        || registry.kill(&id, session).unwrap(),
    );
    assert_eq!(
        unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) },
        -1
    );
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ECHILD)
    );
    assert_eq!(
        snapshot.info.status,
        BgTaskStatus::Killed,
        "{:?}",
        snapshot.info.status_reason
    );
}

#[test]
fn task_scope_kill_reports_live_controller_permission_failure() {
    let root = tempfile::tempdir().unwrap();
    let id = random_slug();
    let control = root.path().join("cgroup.kill");
    std::fs::create_dir(&control).unwrap();
    let r = BgTaskRegistry::default();
    r.inner
        .task_scopes
        .register(super::super::task_scope::handle_for_test(
            &id,
            root.path().into(),
        ));
    assert!(r.kill_task_scope(&id).unwrap_err().contains(&format!(
        "task scope aft-task-{id}.scope could not be killed"
    )));
    std::fs::remove_dir(&control).unwrap();
    assert!(
        r.kill_task_scope(&id).is_err(),
        "live cgroup without its controller was accepted"
    );
    let gone = root.path().join("collected");
    r.inner
        .task_scopes
        .register(super::super::task_scope::handle_for_test(&id, gone));
    r.kill_task_scope(&id).unwrap();
}

#[test]
#[ignore = "requires a systemd user manager"]
fn task_scope_replay_adopts_and_keeps_output() {
    require_manager();
    let root = tempfile::tempdir().unwrap();
    let first = BgTaskRegistry::default();
    let id = scope_spawn(
        &first,
        root.path(),
        "echo before; while [ ! -e release ]; do sleep .02; done; echo after; exit 7",
        super::super::HardKill::Default,
        None,
    );
    let _stop = StopOnDrop::new(id.clone());
    let paths = first.task(&id).unwrap().paths.clone();
    until(|| {
        std::fs::read_to_string(&paths.stdout)
            .unwrap_or_default()
            .contains("before")
    });
    first.detach();
    let second = BgTaskRegistry::default();
    second.configure_task_scope_runtime(true, Duration::from_secs(86400));
    second.replay_session(root.path(), "task-scope").unwrap();
    assert!(
        second.inner.task_scopes.get(&id).is_some(),
        "replay did not retain the exact scope"
    );
    assert_eq!(
        second
            .task(&id)
            .unwrap()
            .lock_state()
            .unwrap()
            .metadata
            .status,
        super::super::BgTaskStatus::Running
    );
    std::fs::write(root.path().join("release"), "1").unwrap();
    until(|| {
        let task = second.task(&id).unwrap();
        second.poll_task(&task).unwrap();
        task.is_terminal()
    });
    assert_eq!(
        second
            .status(&id, "task-scope", None, None, 1024)
            .unwrap()
            .exit_code,
        Some(7)
    );
    assert_eq!(
        std::fs::read_to_string(paths.stdout).unwrap(),
        "before\nafter\n"
    );
}

#[test]
#[ignore = "requires a systemd user manager"]
fn task_scope_replay_identity_refusal_does_not_block_session() {
    require_manager();
    let root = tempfile::tempdir().unwrap();
    let first = BgTaskRegistry::default();
    first.inner.shutdown.store(true, Ordering::SeqCst);
    let a = scope_spawn(
        &first,
        root.path(),
        "sleep 60",
        super::super::HardKill::Default,
        None,
    );
    let _a = StopOnDrop::new(a.clone());
    let b = scope_spawn(
        &first,
        root.path(),
        "sleep 60",
        super::super::HardKill::Default,
        None,
    );
    let _b = StopOnDrop::new(b.clone());
    let (bad, healthy) = if a < b { (&a, &b) } else { (&b, &a) };
    let layout = super::super::persistence::resolve_task(root.path(), "task-scope", bad).unwrap();
    let mut metadata = read_task_at(&layout).unwrap();
    let healthy_metadata = first
        .task(healthy)
        .unwrap()
        .lock_state()
        .unwrap()
        .metadata
        .clone();
    metadata.child_pid = healthy_metadata.child_pid;
    metadata.child_start_time_ms = healthy_metadata.child_start_time_ms;
    metadata.child_native_birth = healthy_metadata.child_native_birth;
    write_task_at(&layout, &metadata).unwrap();
    first.detach();
    let second = BgTaskRegistry::default();
    second.configure_task_scope_runtime(true, Duration::from_secs(86400));
    second.replay_session(root.path(), "task-scope").unwrap();
    let rejected = second.status(bad, "task-scope", None, None, 1024).unwrap();
    assert_eq!(
        rejected.info.status,
        super::super::BgTaskStatus::FateUnknown
    );
    assert_eq!(rejected.exit_code, None);
    assert_eq!(
        second
            .task(healthy)
            .unwrap()
            .lock_state()
            .unwrap()
            .metadata
            .status,
        super::super::BgTaskStatus::Running
    );
    second.kill(healthy, "task-scope").unwrap();
}

#[test]
#[ignore = "requires a systemd user manager"]
fn task_scope_kill_without_handle_uses_exact_identity() {
    require_manager();
    let root = tempfile::tempdir().unwrap();
    let first = BgTaskRegistry::default();
    let id = scope_spawn(&first, root.path(), "setsid /bin/sh -c 'trap \"\" TERM; echo $$ > escaped; while :; do sleep 1; done' & sleep 60", super::super::HardKill::Default, None);
    let _stop = StopOnDrop::new(id.clone());
    until(|| root.path().join("escaped").exists());
    let task = first.task(&id).unwrap();
    let metadata = task.lock_state().unwrap().metadata.clone();
    let paths = task.paths.clone();
    let scope = super::super::task_scope::lookup(&id).unwrap().unwrap();
    first.detach();
    let second = BgTaskRegistry::default();
    second.inner.shutdown.store(true, Ordering::SeqCst);
    second
        .insert_rehydrated_task(metadata, paths, true)
        .unwrap();
    assert!(second.inner.task_scopes.get(&id).is_none());
    second.kill(&id, "task-scope").unwrap();
    until(|| scope_stopped(&scope.cgroup().join("cgroup.events")));
}

#[test]
#[ignore = "requires a systemd user manager"]
fn task_scope_kill_without_handle_does_not_need_pid_identity() {
    require_manager();
    let root = tempfile::tempdir().unwrap();
    let first = BgTaskRegistry::default();
    let id = scope_spawn(
        &first,
        root.path(),
        "sleep 60",
        super::super::HardKill::Default,
        None,
    );
    let _stop = StopOnDrop::new(id.clone());
    let task = first.task(&id).unwrap();
    let mut metadata = task.lock_state().unwrap().metadata.clone();
    metadata.child_start_time_ms = metadata.child_start_time_ms.map(|start| start + 1);
    metadata.child_native_birth = None;
    first.detach();
    let second = BgTaskRegistry::default();
    second
        .insert_rehydrated_task(metadata, task.paths.clone(), true)
        .unwrap();
    let scope = super::super::task_scope::lookup(&id).unwrap().unwrap();
    second.kill_task_scope(&id).unwrap();
    assert!(second.inner.task_scopes.get(&id).is_none());
    until(|| scope_stopped(&scope.cgroup().join("cgroup.events")));
}

#[test]
#[ignore = "requires a systemd user manager"]
fn task_scope_kill_distinguishes_absent_present_and_failed() {
    require_manager();
    let registry = BgTaskRegistry::default();
    registry.kill_task_scope(&random_slug()).unwrap();
    let root = tempfile::tempdir().unwrap();
    let id = scope_spawn(
        &registry,
        root.path(),
        "sleep 60",
        super::super::HardKill::Default,
        None,
    );
    let _stop = StopOnDrop::new(id.clone());
    let other = BgTaskRegistry::default();
    other.kill_task_scope(&id).unwrap();
    let fake = tempfile::tempdir().unwrap();
    std::fs::create_dir(fake.path().join("cgroup.kill")).unwrap();
    other
        .inner
        .task_scopes
        .register(super::super::task_scope::handle_for_test(
            &id,
            fake.path().into(),
        ));
    let error = other.kill_task_scope(&id).unwrap_err();
    assert_eq!(
        error,
        format!("task scope aft-task-{id}.scope could not be killed")
    );
}

#[test]
#[ignore = "requires a systemd user manager"]
fn task_scope_uncached_kill_does_not_need_user_bus() {
    const ID: &str = "AFT_TEST_LOCAL_SCOPE_KILL_ID";
    if let Ok(id) = std::env::var(ID) {
        BgTaskRegistry::default()
            .kill_task_scope(&id)
            .expect("manager outage prevented local cgroup kill");
        return;
    }
    require_manager();
    let root = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let id = scope_spawn(
        &registry,
        root.path(),
        "sleep 60",
        super::super::HardKill::Default,
        None,
    );
    let _stop = StopOnDrop::new(id.clone());
    let scope = super::super::task_scope::lookup(&id).unwrap().unwrap();
    for target in [random_slug(), id] {
        let output = std::process::Command::new(std::env::current_exe().unwrap()).args(["--exact", "bash_background::registry::task_scope_tests::task_scope_uncached_kill_does_not_need_user_bus", "--nocapture", "--include-ignored"]).env(ID, target).env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent/aft-probe-bus").env("XDG_RUNTIME_DIR", "/nonexistent/aft-probe-runtime").output().unwrap();
        assert!(
            output.status.success(),
            "uncached kill required manager: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    until(|| scope_stopped(&scope.cgroup().join("cgroup.events")));
}

#[test]
fn task_scope_kill_file_write_failure_is_static() {
    let fake = tempfile::tempdir().unwrap();
    std::fs::create_dir(fake.path().join("cgroup.kill")).unwrap();
    let registry = BgTaskRegistry::default();
    let id = random_slug();
    registry
        .inner
        .task_scopes
        .register(super::super::task_scope::handle_for_test(
            &id,
            fake.path().into(),
        ));
    assert_eq!(
        registry.kill_task_scope(&id).unwrap_err(),
        format!("task scope aft-task-{id}.scope could not be killed")
    );
}

#[test]
fn task_scope_known_unscoped_launch_needs_no_cgroup_kill() {
    let root = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let (id, task) = tests::insert_terminal_piped_task(&registry, &root, "true", "", "", false);
    let foreign_uid = unsafe { libc::geteuid() } + 1;
    super::super::task_scope::with_local_recovery_mount_for_test(
        root.path()
            .join(format!("user@{foreign_uid}.service/module.scope")),
        root.path().to_path_buf(),
        || {
            assert!(matches!(
                super::super::task_scope::lookup_local(&id, None).unwrap(),
                super::super::task_scope::LocalScopeLookup::Unknown
            ));
            assert!(registry.inner.task_scopes.get(&id).is_none());
            registry.kill_task_scope(&id).unwrap();

            let mut metadata = super::super::persistence::read_task(&task.paths.json).unwrap();
            metadata.task_scope_runtime_ms = Some(60_000);
            super::super::persistence::write_task(&task.paths.json, &metadata).unwrap();
            assert_eq!(
                registry.kill_task_scope(&id).unwrap_err(),
                format!("task scope aft-task-{id}.scope could not be killed")
            );

            task.lock_state().unwrap().metadata.task_scope_runtime_ms = Some(60_000);
            std::fs::remove_file(&task.paths.json).unwrap();
            assert_eq!(
                registry.kill_task_scope(&id).unwrap_err(),
                format!("task scope aft-task-{id}.scope could not be killed")
            );
        },
    );
}

#[test]
fn task_scope_kill_outside_manager_without_identity_keeps_group_result() {
    let root = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let (id, task) = tests::insert_terminal_piped_task(&registry, &root, "true", "", "", false);
    std::fs::remove_file(&task.paths.json).unwrap();
    super::super::task_scope::with_local_recovery_mount_for_test(
        root.path().join("system.slice/module.service"),
        root.path().to_path_buf(),
        || {
            registry
                .kill_task_scope(&id)
                .expect("unscoped kill failed outside user manager layout");
        },
    );
}

#[test]
fn task_scope_kill_outside_manager_uses_saved_identity() {
    let root = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let (id, task) = tests::insert_terminal_piped_task(&registry, &root, "true", "", "", false);
    let cgroup = root
        .path()
        .join("aft.slice")
        .join(format!("aft-task-{id}.scope"));
    std::fs::create_dir_all(&cgroup).unwrap();
    std::fs::write(cgroup.join("cgroup.kill"), "0").unwrap();
    let mut metadata = task.lock_state().unwrap().metadata.clone();
    assert!(metadata.memory_policy.is_none());
    metadata.memory_policy = Some(super::super::memory_limit::MemoryPolicy {
        mib: 64,
        kind: super::super::memory_limit::MemoryPolicy::TASK_SCOPE_MEMORY_KIND.into(),
        cgroup: Some(cgroup.clone()),
    });
    super::super::persistence::write_task(&task.paths.json, &metadata).unwrap();
    assert!(registry.inner.task_scopes.get(&id).is_none());
    super::super::task_scope::with_local_recovery_mount_for_test(
        root.path().join("system.slice/module.service"),
        root.path().to_path_buf(),
        || {
            registry
                .kill_task_scope(&id)
                .expect("saved scope kill failed outside user manager layout")
        },
    );
    assert_eq!(
        std::fs::read_to_string(cgroup.join("cgroup.kill")).unwrap(),
        "1"
    );
}

#[test]
fn task_scope_kill_record_error_is_static_and_cached_handle_wins() {
    let root = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let (id, task) = tests::insert_terminal_piped_task(&registry, &root, "true", "", "", false);
    std::fs::write(&task.paths.json, "corrupt").unwrap();
    super::super::task_scope::with_local_recovery_mount_for_test(
        root.path().join("system.slice/module.service"),
        root.path().to_path_buf(),
        || {
            // While somebody holds the task's state, only the damaged record
            // could say whether the command has a scope.
            let held = task.lock_state().unwrap();
            assert_eq!(
                registry.kill_task_scope(&id).unwrap_err(),
                format!("task scope aft-task-{id}.scope could not be killed")
            );
            drop(held);
            // The state in memory knows that this command has none.
            registry.kill_task_scope(&id).unwrap();
        },
    );
    std::fs::write(root.path().join("cgroup.kill"), "0").unwrap();
    registry
        .inner
        .task_scopes
        .register(super::super::task_scope::handle_for_test(
            &id,
            root.path().into(),
        ));
    registry.kill_task_scope(&id).unwrap();
    assert_eq!(
        std::fs::read_to_string(root.path().join("cgroup.kill")).unwrap(),
        "1"
    );
}

#[test]
#[ignore = "requires a systemd user manager"]
fn task_scope_replay_keeps_live_identity_without_user_manager() {
    const ROOT: &str = "AFT_TEST_SCOPE_REPLAY_ROOT";
    if let Some(root) = std::env::var_os(ROOT) {
        let root = PathBuf::from(root);
        let id = std::fs::read_to_string(root.join("task-id")).unwrap();
        let registry = BgTaskRegistry::default();
        registry.configure_task_scope_runtime(true, Duration::from_secs(86400));
        registry.replay_session(&root, "task-scope").unwrap();
        let status = registry
            .status(&id, "task-scope", None, None, 1024)
            .unwrap();
        let expected = if std::env::var_os("AFT_TEST_SCOPE_GONE").is_some() {
            super::super::BgTaskStatus::FateUnknown
        } else {
            super::super::BgTaskStatus::Running
        };
        assert_eq!(
            status.info.status, expected,
            "manager failure changed live process status"
        );
        assert_eq!(status.exit_code, None);
        let task = registry.task(&id).unwrap();
        assert!(
            registry.memory_limit_exceeded(&task).is_none(),
            "manager outage became a capped-task memory breach"
        );
        registry.poll_task(&task).unwrap();
        assert_eq!(
            registry
                .status(&id, "task-scope", None, None, 1024)
                .unwrap()
                .info
                .status,
            expected,
            "manager outage changed live task after poll"
        );
        if let Some(policy) = task.lock_state().unwrap().metadata.memory_policy.clone() {
            assert!(
                super::super::memory_limit::Monitor::recover(policy, &random_slug()).is_err(),
                "saved scope identity accepted another task"
            );
            if expected == super::super::BgTaskStatus::Running {
                assert!(
                    registry
                        .inner
                        .memory_monitors
                        .lock()
                        .unwrap()
                        .get(&id)
                        .is_some_and(|monitor| monitor.is_task_scope()),
                    "capped task lost its local scope monitor"
                );
            }
        }
        registry.detach();
        return;
    }
    require_manager();
    for cap in [None, Some(64)] {
        let root = tempfile::tempdir().unwrap();
        let registry = BgTaskRegistry::default();
        let id = scope_spawn(
            &registry,
            root.path(),
            "sleep 60",
            super::super::HardKill::Default,
            cap,
        );
        let _stop = StopOnDrop::new(id.clone());
        std::fs::write(root.path().join("task-id"), &id).unwrap();
        let pid = registry
            .task(&id)
            .unwrap()
            .lock_state()
            .unwrap()
            .metadata
            .child_pid
            .unwrap();
        let mut owned_child = {
            let task = registry.task(&id).unwrap();
            let mut state = task.lock_state().unwrap();
            match &mut state.runtime {
                TaskRuntime::Piped(child) => child.take().unwrap(),
                _ => unreachable!(),
            }
        };
        registry.detach();
        for (broken, gone) in [(false, false), (true, false), (true, true)] {
            if gone {
                super::super::task_scope::lookup(&id)
                    .unwrap()
                    .unwrap()
                    .kill()
                    .unwrap();
                until(|| owned_child.try_wait().unwrap().is_some());
                until(|| aft_db::root_cache::process_start_time_ms(pid).is_none());
            }
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child.args(["--exact", "bash_background::registry::task_scope_tests::task_scope_replay_keeps_live_identity_without_user_manager", "--nocapture", "--include-ignored"]).env(ROOT, root.path());
            if broken {
                child
                    .env(
                        "DBUS_SESSION_BUS_ADDRESS",
                        "unix:path=/nonexistent/aft-probe-bus",
                    )
                    .env("XDG_RUNTIME_DIR", "/nonexistent/aft-probe-runtime");
            }
            if gone {
                child.env("AFT_TEST_SCOPE_GONE", "1");
            }
            assert!(
                child.status().unwrap().success(),
                "replay subprocess failed"
            );
        }
    }
}

#[test]
fn task_scope_monitor_recovery_uses_local_files_without_manager() {
    let root = tempfile::tempdir().unwrap();
    let manager_root = root
        .path()
        .join(format!("user@{}.service", unsafe { libc::geteuid() }));
    let current = manager_root.join("app.slice/module.service");
    let id = random_slug();
    let cgroup = manager_root
        .join("aft.slice")
        .join(format!("aft-task-{id}.scope"));
    std::fs::create_dir_all(&cgroup).unwrap();
    std::fs::write(cgroup.join("memory.events"), "oom 0\noom_kill 0\n").unwrap();
    std::fs::write(cgroup.join("memory.oom.group"), "0").unwrap();
    let policy = super::super::memory_limit::MemoryPolicy {
        mib: 64,
        kind: super::super::memory_limit::MemoryPolicy::TASK_SCOPE_MEMORY_KIND.into(),
        cgroup: None,
    };
    super::super::task_scope::with_local_recovery_mount_for_test(
        current,
        root.path().to_path_buf(),
        || {
            let mut monitor = super::super::memory_limit::Monitor::recover(policy.clone(), &id)
                .unwrap()
                .expect("local scope was not recovered");
            assert!(monitor.is_task_scope());
            assert_eq!(monitor.policy.cgroup.as_ref(), Some(&cgroup));
            assert!(!monitor.exceeded(0));
            assert!(
                super::super::memory_limit::Monitor::recover(policy, &random_slug())
                    .unwrap()
                    .is_none()
            );
        },
    );
    assert_eq!(
        std::fs::read_to_string(cgroup.join("memory.oom.group")).unwrap(),
        "0"
    );
}

#[test]
fn task_scope_monitor_recovery_error_fails_closed() {
    let root = tempfile::tempdir().unwrap();
    let source = BgTaskRegistry::default();
    let (_, task) = tests::insert_terminal_piped_task(&source, &root, "true", "", "", false);
    let mut metadata = task.lock_state().unwrap().metadata.clone();
    metadata.status = super::super::BgTaskStatus::Running;
    metadata.pgid = Some(i32::MAX);
    let id = metadata.task_id.clone();
    let manager_root = root
        .path()
        .join(format!("user@{}.service", unsafe { libc::geteuid() }));
    let scope_path = manager_root
        .join("aft.slice")
        .join(format!("aft-task-{id}.scope"));
    std::fs::create_dir_all(scope_path.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&scope_path, &scope_path).unwrap();
    let current = manager_root.join("app.slice/module.service");
    let policy = super::super::memory_limit::MemoryPolicy {
        mib: 64,
        kind: super::super::memory_limit::MemoryPolicy::TASK_SCOPE_MEMORY_KIND.into(),
        cgroup: None,
    };
    super::super::task_scope::with_local_recovery_mount_for_test(
        current.clone(),
        root.path().to_path_buf(),
        || {
            assert!(super::super::memory_limit::Monitor::recover(policy.clone(), &id).is_err());
        },
    );
    metadata.memory_policy = Some(policy);
    let registry = BgTaskRegistry::default();
    registry
        .insert_rehydrated_task(metadata, task.paths.clone(), true)
        .unwrap();
    let task = registry
        .inner
        .tasks
        .lock()
        .unwrap()
        .get(&id)
        .unwrap()
        .clone();
    let stop_reason = super::super::task_scope::with_local_recovery_mount_for_test(
        current.clone(),
        root.path().to_path_buf(),
        || registry.memory_limit_exceeded(&task),
    );
    assert_eq!(
        stop_reason.as_deref(),
        Some("Command stopped: memory monitor recovery failed."),
        "monitor recovery error did not fail closed"
    );
    assert_eq!(
        task.lock_state().unwrap().pending_terminal_override,
        Some(super::super::BgTaskStatus::Failed)
    );
    let reason = super::super::task_scope::with_local_recovery_mount_for_test(
        current,
        root.path().to_path_buf(),
        || registry.memory_limit_exceeded(&task),
    )
    .unwrap();
    let kill_error = root.path().join("kill-error");
    std::fs::create_dir_all(kill_error.join("cgroup.kill")).unwrap();
    registry
        .inner
        .task_scopes
        .register(super::super::task_scope::handle_for_test(&id, kill_error));
    assert!(read_exit_marker(&task.paths).unwrap().is_none());
    registry.kill_for_memory(&task, reason);
    let state = task.lock_state().unwrap();
    assert!(
        state.metadata.is_terminal(),
        "scope kill error left memory stop nonterminal"
    );
    assert!(matches!(
        state.metadata.status,
        BgTaskStatus::Failed | BgTaskStatus::FateUnknown
    ));
    assert!(state
        .metadata
        .status_reason
        .as_deref()
        .unwrap()
        .contains("could not be killed"));
    assert!(
        state.metadata.group_kill_sent,
        "test did not reach the kill worker"
    );
    assert!(!state.kill_in_flight);
    assert_eq!(
        state.metadata.exit_code, None,
        "failed scope kill invented an exit code"
    );
    drop(state);
    assert!(
        read_exit_marker(&task.paths).unwrap().is_none(),
        "failed scope kill wrote a stopped marker"
    );
    let saved = super::super::persistence::read_task(&task.paths.json).unwrap();
    assert!(saved.is_terminal(), "terminal outcome was not durable");
    assert!(
        registry.memory_limit_exceeded(&task).is_none(),
        "terminal task scheduled another memory kill"
    );
}

#[test]
fn task_scope_monitor_recovery_does_not_write_controls() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("memory.oom.group"), "0").unwrap();
    let scope =
        super::super::task_scope::handle_for_test("bash-0123456789abcdef", root.path().into());
    let monitor = super::super::memory_limit::Monitor::recover_task_scope(64, &scope);
    assert!(monitor.is_task_scope());
    assert_eq!(
        std::fs::read_to_string(root.path().join("memory.oom.group")).unwrap(),
        "0",
        "monitor recovery rewrote cgroup controls"
    );
    drop(monitor);
    assert!(root.path().exists());
}

#[test]
fn task_scope_monitor_recovery_outside_manager_uses_saved_identity() {
    let root = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let (id, task) = tests::insert_terminal_piped_task(&registry, &root, "true", "", "", false);
    let cgroup = root
        .path()
        .join("aft.slice")
        .join(format!("aft-task-{id}.scope"));
    std::fs::create_dir_all(&cgroup).unwrap();
    std::fs::write(cgroup.join("memory.events"), "oom 0\noom_kill 0\n").unwrap();
    let policy = super::super::memory_limit::MemoryPolicy {
        mib: 64,
        kind: super::super::memory_limit::MemoryPolicy::TASK_SCOPE_MEMORY_KIND.into(),
        cgroup: Some(cgroup.clone()),
    };
    super::super::task_scope::with_local_recovery_mount_for_test(
        root.path().join("system.slice/module.service"),
        root.path().to_path_buf(),
        || {
            let monitor = super::super::memory_limit::Monitor::recover(policy.clone(), &id)
                .unwrap()
                .expect("saved scope identity lost outside user manager layout");
            assert!(monitor.is_task_scope());
            assert_eq!(monitor.policy.cgroup.as_ref(), Some(&cgroup));
            {
                let mut state = task.lock_state().unwrap();
                state.metadata.status = BgTaskStatus::Running;
                state.metadata.pgid = Some(i32::MAX);
                state.metadata.memory_policy = Some(policy);
            }
            assert!(registry.memory_limit_exceeded(&task).is_none());
            assert_eq!(
                registry.inner.task_scopes.get(&id).unwrap().cgroup(),
                cgroup
            );
        },
    );
}

#[test]
fn task_scope_monitor_recovery_outside_manager_is_unknown_without_identity() {
    let root = tempfile::tempdir().unwrap();
    let ambient_mount = tempfile::tempdir().unwrap();
    let uid = unsafe { libc::geteuid() };
    std::fs::create_dir_all(
        ambient_mount
            .path()
            .join(format!("user.slice/user-{uid}.slice/user@{uid}.service")),
    )
    .unwrap();
    let id = random_slug();
    let current = root.path().join("system.slice/module.service");
    let policy = super::super::memory_limit::MemoryPolicy {
        mib: 64,
        kind: super::super::memory_limit::MemoryPolicy::TASK_SCOPE_MEMORY_KIND.into(),
        cgroup: None,
    };
    super::super::task_scope::with_local_recovery_mount_for_test(
        current.clone(),
        ambient_mount.path().to_path_buf(),
        || {
            assert!(matches!(
                super::super::task_scope::lookup_local(&id, None).unwrap(),
                super::super::task_scope::LocalScopeLookup::Absent
            ));
            super::super::task_scope::with_local_recovery_mount_for_test(
                current,
                root.path().to_path_buf(),
                || {
                    assert!(
                        super::super::memory_limit::Monitor::recover(policy, &id).is_err(),
                        "unknown scope location was reported absent"
                    );
                },
            );
            assert!(matches!(
                super::super::task_scope::lookup_local(&id, None).unwrap(),
                super::super::task_scope::LocalScopeLookup::Absent
            ));
        },
    );
}

#[test]
#[ignore = "requires a systemd user manager"]
fn task_scope_scoped_task_without_marker_is_fate_unknown() {
    require_manager();
    let root = tempfile::tempdir().unwrap();
    let first = BgTaskRegistry::default();
    let id = scope_spawn(
        &first,
        root.path(),
        "echo ready; sleep 60",
        super::super::HardKill::Default,
        None,
    );
    let _stop = StopOnDrop::new(id.clone());
    let task = first.task(&id).unwrap();
    let paths = task.paths.clone();
    let pid = task.lock_state().unwrap().metadata.child_pid.unwrap();
    let scope = super::super::task_scope::lookup(&id).unwrap().unwrap();
    until(|| std::fs::read_to_string(&paths.stdout).unwrap_or_default() == "ready\n");
    drop(task);
    first.detach();
    scope.kill().unwrap();
    until(|| {
        let mut status = 0;
        let waited = unsafe { libc::waitpid(pid as i32, &mut status, libc::WNOHANG) };
        waited == pid as i32
            || (waited == -1
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD))
    });
    assert!(
        read_exit_marker(&paths).unwrap().is_none(),
        "fixture unexpectedly wrote an exit marker"
    );
    let second = BgTaskRegistry::default();
    second.configure_task_scope_runtime(true, Duration::from_secs(86400));
    second.replay_session(root.path(), "task-scope").unwrap();
    let snapshot = second.status(&id, "task-scope", None, None, 1024).unwrap();
    assert_eq!(
        snapshot.info.status,
        super::super::BgTaskStatus::FateUnknown
    );
    assert_eq!(snapshot.exit_code, None, "replay invented an exit code");
}

#[test]
#[ignore = "requires a systemd user manager"]
fn task_scope_cleanup_and_hook_require_readable_owned_records() {
    require_manager();
    let root = tempfile::tempdir().unwrap();
    let foreign_root = tempfile::tempdir().unwrap();
    let r = BgTaskRegistry::default();
    r.inner.shutdown.store(true, Ordering::SeqCst);
    let terminal = scope_spawn(
        &r,
        root.path(),
        "sleep 60",
        super::super::HardKill::Default,
        None,
    );
    let _terminal = StopOnDrop::new(terminal.clone());
    let running = scope_spawn(
        &r,
        root.path(),
        "sleep 60",
        super::super::HardKill::Default,
        None,
    );
    let _running = StopOnDrop::new(running.clone());
    let foreign = scope_spawn(
        &r,
        foreign_root.path(),
        "sleep 60",
        super::super::HardKill::Default,
        None,
    );
    let _foreign = StopOnDrop::new(foreign.clone());
    let unreadable = scope_spawn(
        &r,
        root.path(),
        "sleep 60",
        super::super::HardKill::Default,
        None,
    );
    let _unreadable = StopOnDrop::new(unreadable.clone());
    let task =
        super::super::persistence::resolve_task(root.path(), "task-scope", &terminal).unwrap();
    let mut metadata = read_task_at(&task).unwrap();
    metadata.mark_terminal(super::super::BgTaskStatus::Completed, Some(0), None);
    write_task_at(&task, &metadata).unwrap();
    let unreadable_task =
        super::super::persistence::resolve_task(root.path(), "task-scope", &unreadable).unwrap();
    std::fs::write(&unreadable_task.paths.json, "corrupt").unwrap();
    assert_eq!(r.cleanup_terminal_task_scopes(root.path()).unwrap(), 1);
    for id in [&running, &foreign, &unreadable] {
        assert!(
            super::super::task_scope::lookup(id).unwrap().is_some(),
            "cleanup stopped an unowned or running scope"
        );
    }
    assert_eq!(r.end_all_task_scopes(root.path()).unwrap(), 1);
    for id in [&foreign, &unreadable] {
        assert!(
            super::super::task_scope::lookup(id).unwrap().is_some(),
            "hook used the handle cache as ownership proof"
        );
    }
}

#[test]
#[ignore = "requires a systemd user manager"]
fn task_scope_cleanup_requires_this_storage_description() {
    require_manager();
    let root = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let id = scope_spawn(
        &registry,
        root.path(),
        "sleep 60",
        super::super::HardKill::Default,
        None,
    );
    let _stop = StopOnDrop::new(id.clone());
    let original = super::super::persistence::resolve_task(root.path(), "task-scope", &id).unwrap();
    let mut metadata = read_task_at(&original).unwrap();
    metadata.mark_terminal(super::super::BgTaskStatus::Completed, Some(0), None);
    let forged =
        super::super::persistence::create_task_layout(other.path(), "task-scope", &id).unwrap();
    write_task_at(&forged, &metadata).unwrap();
    assert_eq!(
        registry.cleanup_terminal_task_scopes(other.path()).unwrap(),
        0,
        "cleanup stopped another root's scope"
    );
    assert_eq!(
        registry.end_all_task_scopes(other.path()).unwrap(),
        0,
        "end-all stopped another root's scope"
    );
    assert!(super::super::task_scope::lookup(&id).unwrap().is_some());
}

#[test]
#[ignore = "requires a systemd user manager"]
fn task_scope_cleanup_keeps_harness_store_coverage() {
    require_manager();
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("pi");
    std::fs::create_dir(&store).unwrap();
    let registry = BgTaskRegistry::default();
    let id = scope_spawn(
        &registry,
        &store,
        "sleep 60",
        super::super::HardKill::Default,
        None,
    );
    let _stop = StopOnDrop::new(id.clone());
    let task = super::super::persistence::resolve_task(&store, "task-scope", &id).unwrap();
    let mut metadata = read_task_at(&task).unwrap();
    metadata.mark_terminal(super::super::BgTaskStatus::Completed, Some(0), None);
    write_task_at(&task, &metadata).unwrap();
    assert_eq!(
        registry.cleanup_terminal_task_scopes(root.path()).unwrap(),
        1,
        "parent scan skipped owned harness-store scope"
    );
}

#[test]
fn task_scope_cleanup_worker_is_root_keyed_and_daemon_only() {
    let root = tempfile::tempdir().unwrap();
    let first = BgTaskRegistry::default();
    let second = BgTaskRegistry::default();
    first.configure_task_scope_runtime(true, Duration::from_secs(86400));
    second.configure_task_scope_runtime(true, Duration::from_secs(86400));
    first.start_task_scope_cleanup(root.path());
    second.start_task_scope_cleanup(&root.path().join("."));
    let key = canonicalized_path(root.path());
    until(|| {
        task_scope_cleanup_slots()
            .lock()
            .unwrap()
            .get(&key)
            .is_some_and(|slot| slot.done)
    });
    assert_eq!(
        task_scope_cleanup_slots()
            .lock()
            .unwrap()
            .get(&key)
            .unwrap()
            .runs,
        1
    );
    let standalone_root = tempfile::tempdir().unwrap();
    BgTaskRegistry::default().start_task_scope_cleanup(standalone_root.path());
    assert!(!task_scope_cleanup_slots()
        .lock()
        .unwrap()
        .contains_key(&canonicalized_path(standalone_root.path())));
}

#[test]
fn task_scope_cleanup_retries_unconfirmed_owned_unit() {
    let root = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let (id, _) = tests::insert_terminal_piped_task(&registry, &root, "true", "", "", false);
    let (other, _) = tests::insert_terminal_piped_task(&registry, &root, "true", "", "", false);
    let mut ids = [id, other];
    ids.sort();
    let [id, other] = ids;
    let unit = format!("aft-task-{id}.scope");
    let other_unit = format!("aft-task-{other}.scope");
    let description = super::super::task_scope::scope_description(&id, root.path());
    let other_description = super::super::task_scope::scope_description(&other, root.path());
    let foreign = "aft-task-bash-0000000000000000.scope";
    let manager = root.path().join("systemctl");
    let script = format!(
        r#"#!/bin/sh
for unit in "$@"; do :; done
case "$2" in
list-units)
  echo '{foreign}'
  for unit in '{unit}' '{other_unit}'; do
    if [ ! -e '{root}/'"$unit"'.stopped' ]; then echo "$unit"; fi
  done ;;
show)
  case "$unit" in
    '{foreign}') touch '{root}/foreign-queried'; exit 97 ;;
    '{unit}')
      if [ ! -e '{root}/looked-up' ]; then touch '{root}/looked-up'; exit 1; fi
      description='{description}' ;;
    '{other_unit}') description='{other_description}' ;;
  esac
  printf 'LoadState=loaded\nControlGroup=/aft.slice/%s\nDescription=%s\n' "$unit" "$description" ;;
stop) echo "$unit" >> '{root}/stopped'; touch '{root}/'"$unit"'.stopped' ;;
esac
"#,
        root = root.path().display()
    );
    crate::executable_cache::write_executable(&manager, script.as_bytes()).unwrap();
    registry.inner.task_scopes.set_manager_for_test(manager);
    registry.configure_task_scope_runtime(true, Duration::from_secs(86400));
    let key = canonicalized_path(root.path());
    registry.start_task_scope_cleanup(root.path());
    until(|| {
        task_scope_cleanup_slots()
            .lock()
            .unwrap()
            .get(&key)
            .is_some_and(|slot| !slot.running)
    });
    {
        let slots = task_scope_cleanup_slots().lock().unwrap();
        let slot = slots.get(&key).unwrap();
        assert!(!slot.done, "unconfirmed lookup marked root cleanup done");
        assert!(slot.retry_at.is_some());
    }
    assert!(
        !root.path().join("foreign-queried").exists(),
        "foreign unit blocked owned cleanup"
    );
    assert_eq!(
        std::fs::read_to_string(root.path().join("stopped")).unwrap(),
        format!("{other_unit}\n"),
        "owned lookup failure blocked another owned unit"
    );
    assert!(
        !root.path().join(format!("{unit}.stopped")).exists(),
        "unconfirmed unit was stopped"
    );
    registry.start_task_scope_cleanup(root.path());
    assert_eq!(
        task_scope_cleanup_slots()
            .lock()
            .unwrap()
            .get(&key)
            .unwrap()
            .runs,
        1
    );
    until(|| {
        task_scope_cleanup_slots()
            .lock()
            .unwrap()
            .get(&key)
            .unwrap()
            .retry_at
            .is_some_and(|when| Instant::now() >= when)
    });
    registry.start_task_scope_cleanup(root.path());
    until(|| {
        task_scope_cleanup_slots()
            .lock()
            .unwrap()
            .get(&key)
            .unwrap()
            .done
    });
    assert_eq!(
        std::fs::read_to_string(root.path().join("stopped")).unwrap(),
        format!("{other_unit}\n{unit}\n")
    );
    assert_eq!(
        task_scope_cleanup_slots()
            .lock()
            .unwrap()
            .get(&key)
            .unwrap()
            .runs,
        2
    );
}

#[test]
fn task_scope_cleanup_retries_record_reread_error() {
    let root = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let (id, task) = tests::insert_terminal_piped_task(&registry, &root, "true", "", "", false);
    let unit = format!("aft-task-{id}.scope");
    let description = super::super::task_scope::scope_description(&id, root.path());
    let manager = root.path().join("systemctl");
    let script = format!(
        r#"#!/bin/sh
case "$2" in
list-units) echo '{unit}' ;;
show)
  printf corrupt > '{record}'
  printf 'LoadState=loaded\nControlGroup=/aft.slice/{unit}\nDescription={description}\n' ;;
stop) touch '{root}/stopped' ;;
esac
"#,
        record = task.paths.json.display(),
        root = root.path().display(),
    );
    crate::executable_cache::write_executable(&manager, script.as_bytes()).unwrap();
    registry.inner.task_scopes.set_manager_for_test(manager);
    registry.configure_task_scope_runtime(true, Duration::from_secs(86400));
    registry.start_task_scope_cleanup(root.path());
    let key = canonicalized_path(root.path());
    until(|| {
        task_scope_cleanup_slots()
            .lock()
            .unwrap()
            .get(&key)
            .is_some_and(|slot| !slot.running)
    });
    let slots = task_scope_cleanup_slots().lock().unwrap();
    let slot = slots.get(&key).unwrap();
    assert!(!slot.done, "record reread error marked root cleanup done");
    assert!(slot.retry_at.is_some(), "record reread error lost retry");
    assert!(!root.path().join("stopped").exists());
    drop(slots);
    task_scope_cleanup_slots()
        .lock()
        .unwrap()
        .get_mut(&key)
        .unwrap()
        .retry_at = None;
    registry.start_task_scope_cleanup(root.path());
    until(|| {
        task_scope_cleanup_slots()
            .lock()
            .unwrap()
            .get(&key)
            .is_some_and(|slot| !slot.running)
    });
    assert!(
        !task_scope_cleanup_slots()
            .lock()
            .unwrap()
            .get(&key)
            .unwrap()
            .done,
        "retry discarded the unreadable pending record"
    );
}

#[test]
fn task_scope_gc_keeps_only_unresolved_record() {
    let root = tempfile::tempdir().unwrap();
    let source = BgTaskRegistry::default();
    let (id, unresolved) = tests::insert_terminal_piped_task(&source, &root, "true", "", "", false);
    let (_, history) = tests::insert_terminal_piped_task(&source, &root, "true", "", "", false);
    for task in [&unresolved, &history] {
        let mut metadata = task.lock_state().unwrap().metadata.clone();
        metadata.completion_delivered = true;
        super::super::persistence::write_task(&task.paths.json, &metadata).unwrap();
        filetime::set_file_mtime(
            &task.paths.json,
            filetime::FileTime::from_unix_time((unix_millis() / 1000) as i64 - 2 * 86400, 0),
        )
        .unwrap();
    }
    drop(source);
    let manager = root.path().join("systemctl");
    crate::executable_cache::write_executable(&manager, format!(
        "#!/bin/sh\ncase \"$2\" in\nlist-units) echo aft-task-{id}.scope ;;\nshow) exit 1 ;;\nesac\n"
    ).as_bytes()).unwrap();
    let registry = BgTaskRegistry::default();
    registry.inner.task_scopes.set_manager_for_test(manager);
    registry.configure_task_scope_runtime(true, Duration::from_secs(86400));
    registry.request_persisted_gc(root.path());
    let deadline = Instant::now() + Duration::from_secs(15);
    while registry.inner.persisted_gc_thread.lock().unwrap().is_none() && Instant::now() < deadline
    {
        std::thread::yield_now();
    }
    assert!(
        !history.paths.json.exists(),
        "unresolved scope blocked unrelated history GC"
    );
    assert!(
        unresolved.paths.json.exists(),
        "GC removed unresolved scope ownership record"
    );
    let key = canonicalized_path(root.path());
    let slots = task_scope_cleanup_slots().lock().unwrap();
    assert!(!slots.get(&key).unwrap().done);
}

/// A terminal command gets a task scope like a piped one, so a kill can reach
/// descendants that leave its process group. The fake launcher stands in for
/// `systemd-run --scope`: it records its arguments and runs the command.
#[test]
fn pty_task_runs_in_its_task_scope() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let launcher = root.path().join("systemd-run");
    let arguments = root.path().join("launcher-arguments");
    std::fs::write(
        &launcher,
        format!(
            "#!/bin/sh\nfor a in \"$@\"; do [ \"$a\" = -- ] && found=1; done\n[ -n \"$found\" ] || exit 0\nprintf '%s\\n' \"$@\" > '{}'\nwhile [ \"$1\" != -- ]; do shift; done\nshift\nexec \"$@\"\n",
            arguments.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        super::super::task_scope::current_cgroup(std::process::id()).is_some(),
        "requires a visible unified cgroup hierarchy"
    );
    let r = BgTaskRegistry::default();
    r.inner.task_scopes.set_launcher_for_test(launcher);
    r.configure_task_scope_runtime(true, Duration::from_secs(86400));
    let id = super::super::task_scope::with_placement_reader_for_test(
        |_, id| Ok(format!("0::/user.slice/aft.slice/aft-task-{id}.scope\n")),
        || {
            r.spawn_pty_with_shell_typed(
                SpawnPlan::Unsandboxed,
                "echo scoped-pty-ran; sleep 60",
                super::super::BashShell::Bash,
                PathBuf::from("/bin/bash"),
                "pty-scope".into(),
                root.path().into(),
                HashMap::new(),
                super::super::HardKill::Default,
                None,
                root.path().into(),
                8,
                false,
                false,
                Some(root.path().into()),
                24,
                80,
                true,
            )
        },
    )
    .unwrap();
    let task = r.task(&id).unwrap();
    until(|| {
        std::fs::read_to_string(&task.paths.pty)
            .unwrap_or_default()
            .contains("scoped-pty-ran")
    });
    let (runtime, pgid) = {
        let state = task.lock_state().unwrap();
        (
            state.metadata.task_scope_runtime_ms,
            state.metadata.pgid.unwrap(),
        )
    };
    let registered = r.inner.task_scopes.get(&id).is_some();
    let launched = std::fs::read_to_string(&arguments).unwrap_or_default();
    let _ = r.kill(&id, "pty-scope");
    unsafe {
        libc::killpg(pgid, libc::SIGKILL);
    }
    assert!(runtime.is_some(), "PTY task record names no scope");
    assert!(registered, "PTY task scope was not registered");
    assert!(
        launched
            .lines()
            .any(|line| line == format!("--unit=aft-task-{id}")),
        "PTY command was not launched in its scope: {launched}"
    );
}

/// Kernels before 5.14 have no `cgroup.kill`. A scoped kill then ends the
/// scope's processes with SIGKILL through their pidfds, so a command that
/// ignores SIGTERM is still stopped and the kill is confirmed. SIGTERM ends the
/// command's wrapper first. `pidfd_open` then answers ESRCH for that reaped
/// group leader, or EINVAL on older kernels, and the kill must succeed with
/// either.
#[test]
fn task_scope_kill_without_cgroup_kill_sigkills_each_process() {
    for gone_errno in [None, Some(libc::EINVAL)] {
        let root = tempfile::tempdir().unwrap();
        let r = BgTaskRegistry::default();
        // A scope with processes listed but no `cgroup.kill` file.
        let (id, pgid) = fake_scoped_command(&r, root.path(), "no-cgroup-kill", false, true);
        assert!(
            group_pids(pgid).len() > 1,
            "requires a wrapper that exits before the command"
        );
        let faults = super::super::task_scope::ListingFaults {
            gone_errno,
            ..Default::default()
        };
        let events = Arc::new(Mutex::new(Vec::new()));
        let killed = super::super::task_scope::with_kill_events_for_test(events.clone(), || {
            super::super::task_scope::with_listing_faults_for_test(faults, || {
                r.kill(&id, "no-cgroup-kill").unwrap()
            })
        });
        let stopped = super::super::process::group_exited(pgid);
        unsafe {
            libc::killpg(pgid, libc::SIGKILL);
        }
        assert!(
            stopped,
            "gone={gone_errno:?}: the TERM-ignoring command survived the scoped kill"
        );
        assert_eq!(killed.info.status, BgTaskStatus::Killed);
        assert_eq!(
            *events.lock().unwrap(),
            vec!["scope-term", "scope-kill", "scope-member-kill"],
            "gone={gone_errno:?}"
        );
    }
}

/// When a PTY's scope cannot be ended, the kill still publishes the task's
/// outcome (fate unknown) and posts its completion once, instead of
/// returning an error before the completion. Without pidfds, the PTY's group
/// is signalled instead of the scope's processes.
#[test]
fn pty_scope_kill_failure_still_posts_one_completion() {
    let root = tempfile::tempdir().unwrap();
    let r = BgTaskRegistry::default();
    r.inner.shutdown.store(true, Ordering::SeqCst);
    let id = r
        .spawn_pty(
            SpawnPlan::Unsandboxed,
            "echo ready; sleep 60",
            "pty-scope-failure".into(),
            root.path().into(),
            HashMap::new(),
            super::super::HardKill::Default,
            None,
            root.path().into(),
            8,
            true,
            false,
            Some(root.path().into()),
            24,
            80,
        )
        .unwrap();
    let task = r.task(&id).unwrap();
    until(|| {
        std::fs::read_to_string(&task.paths.pty)
            .unwrap_or_default()
            .contains("ready")
    });
    let pgid = task.lock_state().unwrap().metadata.pgid.unwrap();
    // `cgroup.kill` cannot be written: it is a directory.
    let cgroup = root.path().join("broken-scope");
    std::fs::create_dir_all(cgroup.join("cgroup.kill")).unwrap();
    std::fs::write(cgroup.join("cgroup.procs"), format!("{pgid}\n")).unwrap();
    r.inner
        .task_scopes
        .register(super::super::task_scope::handle_for_test(&id, cgroup));
    let killed = super::super::task_scope::with_pidfds_unavailable_for_test(|| {
        r.kill(&id, "pty-scope-failure")
    });
    let stopped = super::super::process::group_exited(pgid);
    unsafe {
        libc::killpg(pgid, libc::SIGKILL);
    }
    assert!(killed.is_ok(), "{killed:?}");
    assert!(stopped, "without pidfds the PTY's group was not signalled");
    let mut status = None;
    until(|| {
        let snapshot = r.status(&id, "pty-scope-failure", None, None, 0).unwrap();
        let terminal = snapshot.info.status.is_terminal();
        status = Some(snapshot);
        terminal
    });
    let status = status.unwrap();
    assert_eq!(status.info.status, BgTaskStatus::FateUnknown);
    assert_eq!(
        status.info.status_reason.as_deref(),
        Some(
            format!("Task outcome is unknown: task scope aft-task-{id}.scope could not be killed.")
                .as_str()
        )
    );
    let completions = r
        .pending_completions_for_session("pty-scope-failure")
        .into_iter()
        .filter(|completion| completion.task_id == id)
        .count();
    assert_eq!(completions, 1);
}

/// When `systemd-run` cannot create a PTY's scope, the command has not run;
/// it starts again without a scope, exactly once, and the failed launcher's
/// reaped pid is never signalled.
#[test]
fn pty_scope_launch_failure_retries_without_a_scope() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let launcher = root.path().join("systemd-run");
    std::fs::write(
        &launcher,
        "#!/bin/sh\nfor a in \"$@\"; do [ \"$a\" = -- ] && exit 1; done\nexit 0\n",
    )
    .unwrap();
    std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755)).unwrap();
    let r = BgTaskRegistry::default();
    r.inner.task_scopes.set_launcher_for_test(launcher);
    r.configure_task_scope_runtime(true, Duration::from_secs(86400));
    let (id, lines) = crate::logging::capture_log_lines(|| {
        r.spawn_pty_with_shell_typed(
            SpawnPlan::Unsandboxed,
            "echo ran >> runs; sleep 60",
            super::super::BashShell::Bash,
            PathBuf::from("/bin/bash"),
            "pty-scope-retry".into(),
            root.path().into(),
            HashMap::new(),
            super::super::HardKill::Default,
            None,
            root.path().into(),
            8,
            false,
            false,
            Some(root.path().into()),
            24,
            80,
            true,
        )
        .unwrap()
    });
    let task = r.task(&id).unwrap();
    until(|| root.path().join("runs").exists());
    let (runtime, pgid) = {
        let state = task.lock_state().unwrap();
        (
            state.metadata.task_scope_runtime_ms,
            state.metadata.pgid.unwrap(),
        )
    };
    std::thread::sleep(Duration::from_millis(200));
    let runs = std::fs::read_to_string(root.path().join("runs")).unwrap();
    let _ = r.kill(&id, "pty-scope-retry");
    unsafe {
        libc::killpg(pgid, libc::SIGKILL);
    }
    assert_eq!(runtime, None, "the retried PTY still names a scope");
    assert_eq!(runs, "ran\n");
    assert!(
        !lines.iter().any(|line| line.contains("pty_setup_failed")),
        "the reaped launcher was signalled: {lines:?}"
    );
}

/// Start a TERM-ignoring piped command, register a fake scope listing its
/// processes, and return the task id and process group.
fn fake_scoped_command(
    r: &BgTaskRegistry,
    root: &Path,
    session: &str,
    cgroup_kill: bool,
    list_members: bool,
) -> (String, i32) {
    r.inner.shutdown.store(true, Ordering::SeqCst);
    let id = r
        .spawn(
            SpawnPlan::Unsandboxed,
            "trap '' TERM; echo ready; exec sleep 300",
            session.into(),
            root.into(),
            HashMap::new(),
            super::super::HardKill::Default,
            None,
            root.into(),
            8,
            false,
            false,
            None,
        )
        .unwrap();
    let task = r.task(&id).unwrap();
    until(|| {
        std::fs::read_to_string(&task.paths.stdout)
            .unwrap_or_default()
            .contains("ready")
    });
    let pgid = task.lock_state().unwrap().metadata.pgid.unwrap();
    let procs: String = if list_members {
        super::super::process::process_group_identities(pgid)
            .unwrap()
            .iter()
            .map(|identity| format!("{}\n", identity.pid))
            .collect()
    } else {
        String::new()
    };
    let cgroup = root.join("scope");
    std::fs::create_dir(&cgroup).unwrap();
    std::fs::write(cgroup.join("cgroup.procs"), procs).unwrap();
    if cgroup_kill {
        std::fs::write(cgroup.join("cgroup.kill"), "0").unwrap();
    }
    r.inner
        .task_scopes
        .register(super::super::task_scope::handle_for_test(&id, cgroup));
    (id, pgid)
}

/// Without `cgroup.kill`, a scope whose processes cannot be opened (no file
/// descriptors left) or whose folder cannot be walked is not confirmed
/// empty. The command's process group is killed instead, but the scope can
/// hold processes outside that group, so the kill still ends fate unknown.
#[test]
fn task_scope_fallback_fails_closed_when_members_cannot_be_reached() {
    for (case, faults) in [
        (
            "EMFILE",
            super::super::task_scope::ListingFaults {
                pidfd_errno: Some(libc::EMFILE),
                ..Default::default()
            },
        ),
        (
            "walk error",
            super::super::task_scope::ListingFaults {
                walk_error: true,
                ..Default::default()
            },
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        let r = BgTaskRegistry::default();
        let (id, pgid) = fake_scoped_command(&r, root.path(), "fail-closed", false, true);
        let killed = super::super::task_scope::with_listing_faults_for_test(faults, || {
            r.kill(&id, "fail-closed").unwrap()
        });
        let stopped = super::super::process::group_exited(pgid);
        unsafe {
            libc::killpg(pgid, libc::SIGKILL);
        }
        assert!(stopped, "{case}: the command's group was left running");
        assert_eq!(killed.info.status, BgTaskStatus::FateUnknown, "{case}");
        assert_eq!(
            killed.info.status_reason.as_deref(),
            Some(
                format!(
                    "Task outcome is unknown: task scope aft-task-{id}.scope could not be killed."
                )
                .as_str()
            ),
            "{case}"
        );
    }
}

/// Without pidfds the process group is terminated instead of the scope's
/// processes. An empty scope folder that lingers without `cgroup.kill` then
/// confirms the kill.
#[test]
fn task_scope_without_pidfds_confirms_an_emptied_scope_without_cgroup_kill() {
    let root = tempfile::tempdir().unwrap();
    let r = BgTaskRegistry::default();
    let (id, pgid) = fake_scoped_command(&r, root.path(), "no-pidfds", false, false);
    let killed = super::super::task_scope::with_pidfds_unavailable_for_test(|| {
        r.kill(&id, "no-pidfds").unwrap()
    });
    let stopped = super::super::process::group_exited(pgid);
    unsafe {
        libc::killpg(pgid, libc::SIGKILL);
    }
    assert!(stopped, "the process group was not terminated");
    assert_eq!(killed.info.status, BgTaskStatus::Killed);
}

/// A scoped PTY whose leader outlives every signal never reports an exit.
/// Its kill still ends it, fate unknown, after a bounded wait, and posts one
/// completion instead of leaving the task `killing`.
#[test]
fn scoped_pty_that_outlives_its_kill_still_ends_and_posts_one_completion() {
    let root = tempfile::tempdir().unwrap();
    let r = BgTaskRegistry::default();
    r.inner.shutdown.store(true, Ordering::SeqCst);
    let id = r
        .spawn_pty(
            SpawnPlan::Unsandboxed,
            "trap '' HUP TERM; echo ready; while :; do sleep 1; done",
            "pty-survives".into(),
            root.path().into(),
            HashMap::new(),
            super::super::HardKill::Default,
            None,
            root.path().into(),
            8,
            true,
            false,
            Some(root.path().into()),
            24,
            80,
        )
        .unwrap();
    let task = r.task(&id).unwrap();
    until(|| {
        std::fs::read_to_string(&task.paths.pty)
            .unwrap_or_default()
            .contains("ready")
    });
    let pgid = task.lock_state().unwrap().metadata.pgid.unwrap();
    super::super::process::test_hooks::deny_sigkill(pgid);
    // `cgroup.kill` cannot be written: it is a directory.
    let cgroup = root.path().join("broken-scope");
    std::fs::create_dir_all(cgroup.join("cgroup.kill")).unwrap();
    std::fs::write(cgroup.join("cgroup.procs"), format!("{pgid}\n")).unwrap();
    r.inner
        .task_scopes
        .register(super::super::task_scope::handle_for_test(&id, cgroup));
    let started = Instant::now();
    let killed =
        super::super::task_scope::with_pidfds_unavailable_for_test(|| r.kill(&id, "pty-survives"));
    let elapsed = started.elapsed();
    let survived = !super::super::process::group_exited(pgid);
    unsafe {
        libc::killpg(pgid, libc::SIGKILL);
    }
    let killed = killed.unwrap();
    assert!(survived, "the leader was expected to outlive the kill");
    assert!(
        elapsed < Duration::from_secs(30),
        "the kill took {elapsed:?}"
    );
    assert_eq!(killed.info.status, BgTaskStatus::FateUnknown);
    let completions = r
        .pending_completions_for_session("pty-survives")
        .into_iter()
        .filter(|completion| completion.task_id == id)
        .count();
    assert_eq!(completions, 1);
}

/// A second kill during the first kill's wait for an unconfirmed PTY's exit
/// waits for that kill, even when a `killed` marker appears meanwhile, so the
/// unknown outcome and its reason are what get published.
#[test]
fn second_pty_kill_during_the_settle_wait_keeps_fate_unknown() {
    let root = tempfile::tempdir().unwrap();
    let r = BgTaskRegistry::default();
    r.inner.shutdown.store(true, Ordering::SeqCst);
    let id = r
        .spawn_pty(
            SpawnPlan::Unsandboxed,
            "trap '' HUP TERM; echo ready; while :; do sleep 1; done",
            "settle-gap".into(),
            root.path().into(),
            HashMap::new(),
            super::super::HardKill::Default,
            None,
            root.path().into(),
            8,
            true,
            false,
            Some(root.path().into()),
            24,
            80,
        )
        .unwrap();
    let task = r.task(&id).unwrap();
    until(|| {
        std::fs::read_to_string(&task.paths.pty)
            .unwrap_or_default()
            .contains("ready")
    });
    let pgid = task.lock_state().unwrap().metadata.pgid.unwrap();
    super::super::process::test_hooks::deny_sigkill(pgid);
    let cgroup = root.path().join("broken-scope");
    std::fs::create_dir_all(cgroup.join("cgroup.kill")).unwrap();
    std::fs::write(cgroup.join("cgroup.procs"), format!("{pgid}\n")).unwrap();
    r.inner
        .task_scopes
        .register(super::super::task_scope::handle_for_test(&id, cgroup));
    let first = {
        let (r, id) = (r.clone(), id.clone());
        std::thread::spawn(move || {
            super::super::task_scope::with_pidfds_unavailable_for_test(|| r.kill(&id, "settle-gap"))
        })
    };
    // The first kill has recorded its unknown outcome and waits for an exit.
    until(|| {
        let state = task.lock_state().unwrap();
        state.metadata.status == BgTaskStatus::Killing
            && state
                .metadata
                .status_reason
                .as_deref()
                .is_some_and(|reason| reason.starts_with("Task outcome is unknown"))
    });
    std::fs::write(&task.paths.exit, "killed").unwrap();
    let second = r.kill(&id, "settle-gap");
    let first = first.join().unwrap();
    unsafe {
        libc::killpg(pgid, libc::SIGKILL);
    }
    let (first, second) = (first.unwrap(), second.unwrap());
    assert_eq!(first.info.status, BgTaskStatus::FateUnknown);
    assert_eq!(second.info.status, BgTaskStatus::FateUnknown);
    let completions: Vec<_> = r
        .pending_completions_for_session("settle-gap")
        .into_iter()
        .filter(|completion| completion.task_id == id)
        .collect();
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0].status, BgTaskStatus::FateUnknown);
    assert!(completions[0]
        .status_reason
        .as_deref()
        .is_some_and(|reason| reason.starts_with("Task outcome is unknown")));
}

/// A kill hands back a wrapper that has not exited within its reap wait.
/// The watchdog keeps the finished task until it has reaped that wrapper,
/// so it never lingers as a zombie.
#[test]
fn handed_back_wrapper_is_reaped_by_the_watchdog() {
    let root = tempfile::tempdir().unwrap();
    let r = BgTaskRegistry::default();
    let (id, pgid) = fake_scoped_command(&r, root.path(), "hand-back", false, true);
    // Neither the scope's processes nor the group can be sent SIGKILL.
    super::super::process::test_hooks::deny_sigkill(pgid);
    // A stopped process acts on no SIGTERM, so the wrapper outlives the kill.
    unsafe {
        libc::kill(pgid, libc::SIGSTOP);
    }
    // The stop takes effect a moment later. A SIGTERM that arrives before it
    // would still end the wrapper.
    until(|| {
        std::fs::read_to_string(format!("/proc/{pgid}/stat")).is_ok_and(|stat| {
            stat.rsplit(") ")
                .next()
                .is_some_and(|rest| rest.starts_with('T'))
        })
    });
    let faults = super::super::task_scope::ListingFaults {
        pidfd_errno: Some(libc::EMFILE),
        ..Default::default()
    };
    super::super::task_scope::with_listing_faults_for_test(faults, || {
        r.kill(&id, "hand-back").unwrap()
    });
    let task = r.task(&id).unwrap();
    let handed_back = matches!(
        task.lock_state().unwrap().runtime,
        TaskRuntime::Piped(Some(_))
    );
    unsafe {
        libc::killpg(pgid, libc::SIGKILL);
    }
    assert!(
        handed_back,
        "precondition: the running wrapper was handed back"
    );
    until(|| {
        super::super::watchdog::run_pass(&r, WatchdogPassCause::Tick, &mut HashMap::new());
        matches!(task.lock_state().unwrap().runtime, TaskRuntime::Piped(None))
    });
    assert_eq!(
        unsafe { libc::waitpid(pgid, std::ptr::null_mut(), libc::WNOHANG) },
        -1,
        "the wrapper was left unreaped"
    );
}

/// Start a real PTY command and wait for it to print `ready`.
fn ready_pty(r: &BgTaskRegistry, root: &Path, session: &str, command: &str) -> String {
    r.inner.shutdown.store(true, Ordering::SeqCst);
    let id = r
        .spawn_pty(
            SpawnPlan::Unsandboxed,
            command,
            session.into(),
            root.into(),
            HashMap::new(),
            super::super::HardKill::Default,
            None,
            root.into(),
            8,
            true,
            false,
            Some(root.into()),
            24,
            80,
        )
        .unwrap();
    let task = r.task(&id).unwrap();
    until(|| {
        std::fs::read_to_string(&task.paths.pty)
            .unwrap_or_default()
            .contains("ready")
    });
    id
}

/// On the scope path the kill commits at the scope's first SIGTERM. A PTY
/// command that handles it by exiting 0 is reported killed, not completed.
/// The saved leader start is cleared, so no SIGHUP is sent and only the
/// scope's SIGTERM can commit the kill.
#[test]
fn scoped_pty_kill_of_a_signal_handling_command_stays_killed() {
    let root = tempfile::tempdir().unwrap();
    let r = BgTaskRegistry::default();
    let session = "scoped-trap";
    let id = ready_pty(
        &r,
        root.path(),
        session,
        "trap 'exit 0' HUP TERM; echo ready; while :; do sleep 0.1; done",
    );
    let task = r.task(&id).unwrap();
    let pgid = {
        let mut state = task.lock_state().unwrap();
        state.metadata.child_start_time_ms = None;
        state.metadata.pgid.unwrap()
    };
    let procs: String = super::super::process::process_group_identities(pgid)
        .unwrap()
        .iter()
        .map(|identity| format!("{}\n", identity.pid))
        .collect();
    let cgroup = root.path().join("scope");
    std::fs::create_dir(&cgroup).unwrap();
    std::fs::write(cgroup.join("cgroup.procs"), procs).unwrap();
    std::fs::write(cgroup.join("cgroup.kill"), "0").unwrap();
    r.inner
        .task_scopes
        .register(super::super::task_scope::handle_for_test(&id, cgroup));
    let killed = r.kill(&id, session);
    unsafe {
        libc::killpg(pgid, libc::SIGKILL);
    }
    let killed = killed.unwrap();
    let marker = std::fs::read_to_string(&task.paths.exit).unwrap_or_default();
    assert_eq!(
        killed.info.status,
        BgTaskStatus::Killed,
        "marker={marker:?}"
    );
    assert_eq!(marker, "killed");
}

/// A repeated kill that publishes a PTY's pending outcome from a `killed`
/// marker keeps the reason stored for that outcome, not its own.
#[test]
fn repeated_pty_kill_keeps_the_pending_outcome_reason() {
    let root = tempfile::tempdir().unwrap();
    let r = BgTaskRegistry::default();
    let session = "repeat-reason";
    let id = ready_pty(&r, root.path(), session, "echo ready; exec sleep 30");
    let task = r.task(&id).unwrap();
    let reason = "killed by the `timeout` of 30s you passed (exit 124)";
    let pgid = {
        let mut state = task.lock_state().unwrap();
        state.metadata.status = BgTaskStatus::Killing;
        state.metadata.status_reason = Some(reason.to_string());
        state.pending_terminal_override = Some(BgTaskStatus::TimedOut);
        state.metadata.pgid.unwrap()
    };
    std::fs::write(&task.paths.exit, "killed").unwrap();
    let repeated = r.kill(&id, session);
    unsafe {
        libc::killpg(pgid, libc::SIGKILL);
    }
    let repeated = repeated.unwrap();
    assert_eq!(repeated.info.status, BgTaskStatus::TimedOut);
    assert_eq!(repeated.info.status_reason.as_deref(), Some(reason));
}

/// The process ids in a process group.
fn group_pids(pgid: i32) -> Vec<u32> {
    super::super::process::process_group_identities(pgid)
        .unwrap()
        .iter()
        .map(|identity| identity.pid)
        .collect()
}

/// Each way a system can keep AFT from signalling a scope's processes through
/// pidfds: the calls are missing (before Linux 5.3), or a sandbox refuses to
/// open a pidfd, or refuses only to signal through it.
fn unusable_pidfds() -> [(&'static str, super::super::task_scope::ListingFaults); 3] {
    use super::super::task_scope::ListingFaults;
    [
        (
            "pidfd_open is missing",
            ListingFaults {
                pidfd_errno: Some(libc::ENOSYS),
                ..Default::default()
            },
        ),
        (
            "pidfd_open is refused",
            ListingFaults {
                pidfd_errno: Some(libc::EPERM),
                ..Default::default()
            },
        ),
        (
            "pidfd_send_signal is refused",
            ListingFaults {
                signal_errno: Some(libc::EPERM),
                ..Default::default()
            },
        ),
    ]
}

/// Without `cgroup.kill` and without usable pidfds, a command that ignores
/// SIGTERM is killed through its process group, and reported killed once the
/// scope lists none of its processes any more.
#[test]
fn task_scope_kill_without_usable_pidfds_kills_the_process_group() {
    for (case, mut faults) in unusable_pidfds() {
        let root = tempfile::tempdir().unwrap();
        let r = BgTaskRegistry::default();
        let (id, pgid) = fake_scoped_command(&r, root.path(), "refused", false, true);
        faults.running_members = Some(group_pids(pgid));
        let killed = super::super::task_scope::with_listing_faults_for_test(faults, || {
            r.kill(&id, "refused").unwrap()
        });
        let stopped = super::super::process::group_exited(pgid);
        unsafe {
            libc::killpg(pgid, libc::SIGKILL);
        }
        assert!(stopped, "{case}: the command survived the kill");
        assert_eq!(
            killed.info.status,
            BgTaskStatus::Killed,
            "{case}: {:?}",
            killed.info.status_reason
        );
    }
}

/// When the process group refuses SIGKILL as well, the command runs on and the
/// kill must not claim that it stopped, whether the scope's folder is listed,
/// lists nothing or is missing.
#[test]
fn task_scope_kill_never_reports_a_surviving_command_as_killed() {
    for folder in ["listed", "empty", "missing"] {
        let root = tempfile::tempdir().unwrap();
        let r = BgTaskRegistry::default();
        let (id, pgid) =
            fake_scoped_command(&r, root.path(), "survivor", false, folder == "listed");
        if folder == "missing" {
            std::fs::remove_dir_all(root.path().join("scope")).unwrap();
        }
        super::super::process::test_hooks::deny_sigkill(pgid);
        let faults = super::super::task_scope::ListingFaults {
            signal_errno: Some(libc::EPERM),
            ..Default::default()
        };
        let killed = super::super::task_scope::with_listing_faults_for_test(faults, || {
            r.kill(&id, "survivor").unwrap()
        });
        let survived = !super::super::process::group_exited(pgid);
        unsafe {
            libc::killpg(pgid, libc::SIGKILL);
        }
        assert!(survived, "{folder}: the command was expected to survive");
        assert_eq!(killed.info.status, BgTaskStatus::FateUnknown, "{folder}");
        assert_eq!(killed.stop_evidence, None, "{folder}");
        assert_eq!(
            killed.info.status_reason.as_deref(),
            Some(
                format!(
                    "Task outcome is unknown: task scope aft-task-{id}.scope could not be killed."
                )
                .as_str()
            ),
            "{folder}"
        );
    }
}

/// On a hybrid cgroup hierarchy the scope's folder is not where AFT looks for
/// it. The scope's processes are then found through `/proc`, and the command's
/// process group is killed even when that finds none.
#[test]
fn task_scope_kill_with_a_missing_folder_stops_the_command() {
    for found_in_proc in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let r = BgTaskRegistry::default();
        let (id, pgid) = fake_scoped_command(&r, root.path(), "no-folder", false, true);
        std::fs::remove_dir_all(root.path().join("scope")).unwrap();
        let faults = super::super::task_scope::ListingFaults {
            proc_members: Some(if found_in_proc {
                group_pids(pgid)
            } else {
                Vec::new()
            }),
            ..Default::default()
        };
        let events = Arc::new(Mutex::new(Vec::new()));
        let killed =
            super::super::process::test_hooks::with_signal_events(pgid, events.clone(), || {
                super::super::task_scope::with_kill_events_for_test(events.clone(), || {
                    super::super::task_scope::with_listing_faults_for_test(faults, || {
                        r.kill(&id, "no-folder").unwrap()
                    })
                })
            });
        let stopped = super::super::process::group_exited(pgid);
        unsafe {
            libc::killpg(pgid, libc::SIGKILL);
        }
        assert!(stopped, "found in /proc: {found_in_proc}: still running");
        assert_eq!(killed.info.status, BgTaskStatus::Killed);
        let expected = if found_in_proc {
            vec!["scope-term", "scope-kill", "scope-member-kill"]
        } else {
            vec!["group-term", "group-kill", "scope-kill"]
        };
        assert_eq!(*events.lock().unwrap(), expected);
    }
}

/// A restart that finishes an interrupted kill stops a command whose scope
/// folder is missing, instead of taking the missing folder for its end.
#[test]
fn task_scope_replayed_kill_with_a_missing_folder_stops_the_command() {
    let root = tempfile::tempdir().unwrap();
    let r = BgTaskRegistry::default();
    let (id, pgid) = fake_scoped_command(&r, root.path(), "replay-no-folder", false, true);
    std::fs::remove_dir_all(root.path().join("scope")).unwrap();
    let task = r.task(&id).unwrap();
    let mut metadata = task.lock_state().unwrap().metadata.clone();
    r.resume_replay_kill(&mut metadata, &task.paths, "resumed");
    let stopped = super::super::process::group_exited(pgid);
    unsafe {
        libc::killpg(pgid, libc::SIGKILL);
    }
    assert!(stopped, "the command was left running");
    assert_eq!(metadata.status, BgTaskStatus::Killed);
}

/// A scope found again by its path is absent only when its folder is missing
/// and no process is placed in it, and a withdrawn call's command is not taken
/// for gone while one is.
#[test]
fn task_scope_lookup_does_not_take_a_missing_folder_for_an_ended_scope() {
    use super::super::task_scope::{lookup_local, LocalScopeLookup};
    let root = tempfile::tempdir().unwrap();
    let r = BgTaskRegistry::default();
    let (id, pgid) = fake_scoped_command(&r, root.path(), "lookup", false, true);
    let recorded = root
        .path()
        .join("aft.slice")
        .join(format!("aft-task-{id}.scope"));
    let mut metadata = r.task(&id).unwrap().lock_state().unwrap().metadata.clone();
    metadata.memory_policy = Some(super::super::memory_limit::MemoryPolicy {
        mib: 64,
        kind: super::super::memory_limit::MemoryPolicy::TASK_SCOPE_MEMORY_KIND.into(),
        cgroup: Some(recorded.clone()),
    });
    // The recorded leader has exited; a descendant still runs in the scope.
    let mut gone = std::process::Command::new("true").spawn().unwrap();
    gone.wait().unwrap();
    metadata.child_pid = Some(gone.id());
    metadata.pgid = Some(gone.id() as i32);
    let look = |pids: Vec<u32>| {
        let faults = super::super::task_scope::ListingFaults {
            proc_members: Some(pids),
            ..Default::default()
        };
        super::super::task_scope::with_listing_faults_for_test(faults, || {
            (
                matches!(
                    lookup_local(&id, Some(&recorded)).unwrap(),
                    LocalScopeLookup::Present(_)
                ),
                r.unregistered_task_process_liveness(&metadata),
            )
        })
    };
    let running = look(group_pids(pgid));
    let ended = look(Vec::new());
    unsafe {
        libc::killpg(pgid, libc::SIGKILL);
    }
    use crate::process_identity::ProcessLiveness;
    assert_eq!(running, (true, ProcessLiveness::Unknown));
    assert_eq!(ended, (false, ProcessLiveness::Gone));
}
