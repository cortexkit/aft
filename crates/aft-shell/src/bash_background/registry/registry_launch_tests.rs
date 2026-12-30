// Local launch, platform wrappers, startup gates, and spawn logging tests.

#[cfg(windows)]
use super::completion::read_file_tail_capped;

#[test]
fn windows_sandbox_warning_survives_pipe_and_pty_capture() {
    use crate::config::SandboxMode;

    let root = tempfile::tempdir().unwrap();
    for (mode, artifact) in [
        (BgMode::Pipes, TaskArtifact::Stderr),
        (BgMode::Pty, TaskArtifact::Pty),
    ] {
        for (profile, worker) in [
            (SandboxMode::Credentials, false),
            (SandboxMode::Credentials, true),
            (SandboxMode::Standard, false),
            (SandboxMode::Standard, true),
        ] {
            let task = allocate_task_layout(root.path(), "warning-session").unwrap();
            let handles = TaskIoHandles::create(&task, mode.clone(), false).unwrap();
            let path = match mode {
                BgMode::Pipes => &task.paths.stderr,
                BgMode::Pty => &task.paths.pty,
            };
            write_unenforced_sandbox_warning(
                &SpawnPlan::Unenforced {
                    mode: profile,
                    worker_gh_fence: worker,
                },
                &handles,
                artifact,
            )
            .unwrap();
            handles
                .clone_file(artifact)
                .unwrap()
                .write_all(b"child-output\n")
                .unwrap();
            assert_eq!(std::fs::read_to_string(path).unwrap(),
                "Windows cannot enforce the requested shell protections here, so this command ran with the user's full rights. Use an environment that can enforce them, or ask the person how to proceed.\nchild-output\n");
        }
    }
}

#[test]
fn off_worker_gh_warning_survives_pipe_and_pty_capture() {
    let root = tempfile::tempdir().unwrap();
    for (mode, artifact) in [
        (BgMode::Pipes, TaskArtifact::Stderr),
        (BgMode::Pty, TaskArtifact::Pty),
    ] {
        let task = allocate_task_layout(root.path(), "off-worker-warning").unwrap();
        let handles = TaskIoHandles::create(&task, mode.clone(), false).unwrap();
        let path = match mode {
            BgMode::Pipes => &task.paths.stderr,
            BgMode::Pty => &task.paths.pty,
        };
        crate::sandbox_spawn::with_worker_jail(false, || {
            write_unenforced_sandbox_warning(&SpawnPlan::Unsandboxed, &handles, artifact).unwrap()
        });
        assert_eq!(std::fs::read(path).unwrap(), b"");
        crate::sandbox_spawn::with_worker_jail(true, || {
            write_unenforced_sandbox_warning(&SpawnPlan::Unsandboxed, &handles, artifact).unwrap()
        });
        let output = std::fs::read_to_string(path).unwrap();
        assert_eq!(
            output,
            "sandbox: profile=off unenforced=[operator gh fence: unenforced (no OS sandbox)]\n"
        );
    }
}

#[cfg(unix)]
const QUICK_SUCCESS_COMMAND: &str = "true";
#[cfg(windows)]
const QUICK_SUCCESS_COMMAND: &str = "exit 0";

#[cfg(unix)]
#[test]
fn bash_background_spawn_error_names_missing_workdir() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let missing_workdir = project.path().join("does-not-exist");
    let registry = BgTaskRegistry::new(Arc::new(Mutex::new(None)));

    let error = registry
        .spawn(
            SpawnPlan::Unsandboxed,
            "true",
            "bash-background-spawn-error-workdir".to_string(),
            missing_workdir.clone(),
            HashMap::new(),
            crate::bash_background::HardKill::After(Duration::from_secs(30)),
            None,
            storage.path().to_path_buf(),
            10,
            true,
            false,
            Some(project.path().to_path_buf()),
        )
        .unwrap_err();

    assert!(
        error.contains(&format!(
            "working directory does not exist: {}",
            missing_workdir.display()
        )),
        "spawn error did not identify the missing workdir: {error}"
    );
    assert!(
        error.ends_with("(os error 2)"),
        "OS error must remain last: {error}"
    );
}

/// Upper bound for "a trivial child terminates". This asserts liveness, not
/// speed: under a parallel libtest run on a contended Windows CI runner a
/// trivial shell spawn has taken longer than the 5s these tests once
/// allowed, and the scheduler's delay is not the product's.
const CHILD_EXIT_LIVENESS_BOUND: Duration = Duration::from_secs(30);

#[cfg(unix)]
const LONG_RUNNING_COMMAND: &str = "sleep 5";

#[cfg(unix)]
#[test]
fn launcher_plans_disable_pipeline_status_capture() {
    let launcher = SpawnPlan::launcher_for_test(
        crate::sandbox_profile::SandboxProfile {
            secret_proxy: false,
            local_secret: None,
            program_door: None,
            data_policy: Default::default(),
            v: crate::sandbox_profile::SANDBOX_PROFILE_VERSION,
            mode: crate::config::SandboxMode::Strict,
            worker_jail: false,
            keychain_deny: Vec::new(),
            deny_prefixes: Vec::new(),
            writable_roots: Vec::new(),
            writable_files: Vec::new(),
            write_deny: Vec::new(),
            write_deny_nested: Vec::new(),
            read_allow: Vec::new(),
            read_allow_listed: Vec::new(),
            read_deny: Vec::new(),
            socket_deny: Vec::new(),
            loopback_tcp_connect_deny: Vec::new(),
            cache_roots: Vec::new(),
            temp_dir: PathBuf::from("/tmp/aft-test-sandbox"),
            linux_mounts: None,
            worker_gh_fence: None,
            saved_grants: Vec::new(),
        },
        PathBuf::from("/bin/true"),
    );
    assert!(!should_capture_pipeline_status(
        &launcher,
        true,
        Path::new("/bin/bash")
    ));
    assert!(should_capture_pipeline_status(
        &SpawnPlan::Unsandboxed,
        true,
        Path::new("/bin/bash")
    ));
}

/// About five seconds of real work that prints nothing, the same in every
/// Windows task shell (PowerShell, `cmd` or Git Bash).
///
/// It must stay silent. Tests append to the task's stdout file through
/// their own append handle, while the child writes through the task's
/// capture handle, which is not in append mode and whose file position
/// starts at 0. Anything the child prints overwrites the bytes a test
/// appended; `ping` output once cost a status page five of its lines.
/// `ping ... > NUL` is no fix: Git Bash creates a regular file named `NUL`
/// in the working directory, and Windows PowerShell refuses the device.
///
/// Not `timeout /t 5`: when Git for Windows' `usr\bin` comes before
/// `System32` on PATH, a bare `timeout` is GNU coreutils `timeout`, which
/// rejects `/t` and exits 125 at once, so the tests that kill this command
/// passed only when the kill beat shell startup. Not `cmd /c ...` either:
/// under Git Bash, MSYS rewrites `/c` into a drive path and drops the
/// backslashes of an unquoted Windows path, so `cmd` exits at once.
/// Windows PowerShell is on PATH in every shell, and MSYS leaves its
/// dash options alone.
#[cfg(windows)]
const LONG_RUNNING_COMMAND: &str =
    "powershell -NoProfile -NonInteractive -Command Start-Sleep -Seconds 5";

#[cfg(unix)]
#[tokio::test]
async fn restart_local_wrapper_writes_exit_and_pipeline_without_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let release = dir.path().join("release");
    let original = BgTaskRegistry::default();
    let task_id = original
        .spawn_with_shell(
            SpawnPlan::Unsandboxed,
            &format!(
                "sh -c '{}; printf \"381 tests run: 381 passed\\n\" >&2; exit 1' | true",
                crate::test_gate::gate(&format!("\"{}\"", release.display()), "sleep 0.01")
            ),
            crate::bash_background::BashShell::Bash,
            PathBuf::from("/bin/bash"),
            "session".into(),
            dir.path().into(),
            HashMap::new(),
            crate::bash_background::HardKill::After(Duration::from_secs(30)),
            None,
            dir.path().into(),
            10,
            true,
            false,
            Some(dir.path().into()),
        )
        .unwrap();
    let paths = original.task(&task_id).unwrap().paths.clone();
    original.detach();
    drop(original);
    let restarted = BgTaskRegistry::default();
    fs::write(&release, "finish").unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if matches!(read_exit_marker(&paths), Ok(Some(_))) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(read_exit_marker(&paths).unwrap(), Some(ExitMarker::Code(0)));
    assert_eq!(
        fs::read_to_string(&paths.pipeline_status).unwrap(),
        "1\n0\n"
    );
    let done = restarted
        .status(
            &task_id,
            "session",
            Some(dir.path()),
            Some(dir.path()),
            8192,
        )
        .unwrap();
    assert_eq!(done.exit_code, Some(0));
    assert_eq!(done.info.status, BgTaskStatus::Completed);
    assert!(done.output_preview.contains("381 tests run: 381 passed"));
}

#[test]
#[cfg(unix)]
fn kill_gated_local_task_frees_slot_without_running_command() {
    struct Release(std::sync::mpsc::Sender<()>);
    impl Drop for Release {
        fn drop(&mut self) {
            let _ = self.0.send(());
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("must-not-run");
    let registry = BgTaskRegistry::default();
    let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    *registry.inner.before_bootstrap_release.lock().unwrap() = Some((arrived_tx, release_rx));
    let release = Release(release_tx);
    let spawning = registry.clone();
    let project = dir.path().to_path_buf();
    let command = format!("printf ran > '{}'", marker.display());
    let worker = std::thread::spawn(move || {
        spawning.spawn(
            SpawnPlan::Unsandboxed,
            &command,
            "session".into(),
            project.clone(),
            HashMap::new(),
            super::super::HardKill::After(Duration::from_secs(30)),
            None,
            project.clone(),
            1,
            false,
            false,
            Some(project),
        )
    });
    let id = arrived_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("child reached bootstrap checkpoint");
    assert!(!marker.exists());
    let refusal = registry
        .check_background_slot(super::super::TaskSlot::Background { max: 1 }, "session")
        .expect_err("gated task must reserve its background slot before running");
    assert!(refusal.contains(&id), "{refusal}");
    let killed = registry
        .kill(&id, "session")
        .expect("gated task must already be killable");
    assert_eq!(killed.info.status, BgTaskStatus::Killed);
    registry
        .check_background_slot(super::super::TaskSlot::Background { max: 1 }, "session")
        .expect("kill releases background slot synchronously");
    assert!(
        registry.inner.background_admission.try_lock().is_ok(),
        "killed spawn must not retain admission lock"
    );
    assert!(!marker.exists(), "killed gated command executed");
    let replacement = registry
        .spawn(
            SpawnPlan::Unsandboxed,
            "sleep 30 # replacement-slot-holder",
            "session".into(),
            dir.path().into(),
            HashMap::new(),
            super::super::HardKill::After(Duration::from_secs(30)),
            None,
            dir.path().into(),
            1,
            false,
            false,
            Some(dir.path().into()),
        )
        .expect("replacement starts before killed spawner resumes");
    registry.kill(&replacement, "session").unwrap();
    drop(release);
    assert_eq!(worker.join().unwrap().unwrap(), id);
    assert!(
        !marker.exists(),
        "late gate release executed killed command"
    );
}

#[test]
#[cfg(unix)]
fn poisoned_watchdog_registration_closes_the_identity_gate() {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    let root = tempfile::tempdir().unwrap();
    let marker = root.path().join("must-not-run");
    let registry = super::BgTaskRegistry::default();
    let inner = Arc::clone(&registry.inner);
    let poison = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _watchdog_tasks = inner.watchdog_tasks.lock().unwrap();
        panic!("poison the watchdog task map before spawn registration");
    }));
    assert!(poison.is_err());

    let command = format!("printf ran > '{}'", marker.display());
    let error = registry
        .spawn(
            super::SpawnPlan::Unsandboxed,
            &command,
            "session".into(),
            root.path().to_path_buf(),
            HashMap::new(),
            super::super::HardKill::After(Duration::from_secs(30)),
            None,
            root.path().to_path_buf(),
            1,
            false,
            false,
            Some(root.path().to_path_buf()),
        )
        .unwrap_err();
    assert!(
        error.contains("background watchdog lock poisoned"),
        "{error}"
    );

    let task = registry
        .task_arcs()
        .into_iter()
        .next()
        .expect("task was inserted before watchdog registration failed");
    let pgid = {
        let state = task.lock_state().unwrap();
        let super::TaskRuntime::Piped(Some(child)) = &state.runtime else {
            panic!("failed registration must retain its child handle");
        };
        child.id() as i32
    };
    struct KillGroupOnDrop(i32);
    impl Drop for KillGroupOnDrop {
        fn drop(&mut self) {
            unsafe {
                libc::kill(-self.0, libc::SIGKILL);
            }
        }
    }
    let _kill_group_on_drop = KillGroupOnDrop(pgid);
    let deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
        let mut state = task.lock_state().unwrap();
        let super::TaskRuntime::Piped(Some(child)) = &mut state.runtime else {
            panic!("failed registration must retain its child handle");
        };
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        drop(state);
        assert!(
            Instant::now() < deadline,
            "identity-gated child did not exit"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(status.code(), Some(125));
    assert!(
        !marker.exists(),
        "the command ran without an identity release"
    );
}

#[test]
#[cfg(unix)]
fn bootstrap_abort_marker_is_never_started_without_command_exit_code() {
    let metadata = PersistedTask::starting(
        random_slug(),
        "session".into(),
        "unused".into(),
        PathBuf::from("/tmp"),
        None,
        None,
        false,
        false,
    );
    let terminal = terminal_metadata_from_marker(
        metadata,
        ExitMarker::Code(super::super::process::BOOTSTRAP_ABORTED_MARKER.into()),
        None,
    );
    assert_eq!(terminal.status, BgTaskStatus::Failed);
    assert_eq!(terminal.status_reason.as_deref(), Some("spawn aborted"));
    assert_eq!(terminal.exit_code, None);
}

#[test]
fn failed_spawn_completion_includes_the_spawn_reason() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let task_id = random_slug();
    let paths = task_paths(dir.path(), "session", &task_id).unwrap();
    fs::create_dir_all(&paths.dir).unwrap();
    fs::write(&paths.stdout, "").unwrap();
    fs::write(&paths.stderr, "").unwrap();
    let reason = "failed to spawn background bash command: No such file or directory";
    let mut metadata = PersistedTask::starting(
        task_id.clone(),
        "session".to_string(),
        "git status --short".to_string(),
        dir.path().to_path_buf(),
        Some(dir.path().to_path_buf()),
        Some(30_000),
        true,
        false,
    );
    metadata.mark_terminal(BgTaskStatus::Failed, None, Some(reason.to_string()));
    write_task(&paths.json, &metadata).unwrap();
    registry
        .insert_rehydrated_task(metadata, paths, true)
        .expect("insert failed task");
    let task = registry.task_for_session(&task_id, "session").unwrap();

    registry.post_terminal_transition(&task, true).unwrap();
    let completions = registry.drain_completions_for_session(Some("session"));

    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0].status_reason.as_deref(), Some(reason));
    assert!(completions[0].output_preview.contains(reason));
}

#[cfg(unix)]
#[test]
fn failed_spawn_immediately_pushes_completion_to_its_session() {
    let frames = Arc::new(Mutex::new(Vec::<crate::protocol::PushFrame>::new()));
    let frames_for_sender = Arc::clone(&frames);
    let progress_sender: aft_base::progress_sender::SharedProgressSender =
        Arc::new(Mutex::new(Some(Arc::new(Box::new(move |frame| {
            frames_for_sender.lock().unwrap().push(frame);
        })))));
    let registry = BgTaskRegistry::new(progress_sender);
    let session_id = "failed-spawn-session";
    // Completion pushes are routed only while the task's owning session is live.
    registry.record_live_delivery_session(session_id);
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let missing_workdir = project.path().join("missing-workdir");
    let receipt = Arc::new(crate::bash_background::SpawnReceipt::new(
        Instant::now() + Duration::from_secs(5),
    ));

    let error = crate::bash_background::with_spawn_receipt(receipt, || {
        registry.spawn_with_shell_in_slot(
            crate::sandbox_spawn::SpawnPlan::Unsandboxed,
            "printf should-not-run",
            crate::bash_background::BashShell::Bash,
            crate::bash_background::resolve_shell_path(
                false,
                crate::bash_background::BashShell::Bash,
            )
            .unwrap(),
            session_id.to_string(),
            missing_workdir.clone(),
            HashMap::new(),
            crate::bash_background::HardKill::After(Duration::from_secs(30)),
            None,
            storage.path().to_path_buf(),
            crate::bash_background::TaskSlot::Background { max: 1 },
            true,
            false,
            Some(project.path().to_path_buf()),
        )
    })
    .unwrap_err();

    assert!(
        error.contains("failed to spawn background bash command"),
        "{error}"
    );
    assert!(
        error.contains(&format!(
            "working directory does not exist: {}",
            missing_workdir.display()
        )),
        "{error}"
    );
    let frames = frames.lock().unwrap();
    let completion = frames.iter().find_map(|frame| match frame {
        crate::protocol::PushFrame::BashCompleted(completion)
            if completion.command == "printf should-not-run" =>
        {
            Some(completion)
        }
        _ => None,
    });
    let completion = completion.expect("spawn failure should push a completion immediately");
    assert_eq!(completion.session_id, session_id);
    assert_eq!(completion.status, BgTaskStatus::Failed);
    assert_eq!(completion.exit_code, None);
    assert!(completion.status_reason.is_none());
    assert_eq!(completion.output_preview, format!("Command did not run: {error}"));
    let snapshot = registry
        .status(
            &completion.task_id,
            session_id,
            Some(project.path()),
            Some(storage.path()),
            8192,
        )
        .unwrap();
    assert_eq!(snapshot.info.status_reason.as_deref(), Some(error.as_str()));
    assert!(completion.output_preview.contains("No such file or directory"));
    registry.shutdown();
}

#[cfg(unix)]
#[test]
fn written_background_spawn_failure_suppresses_completion_but_keeps_status() {
    assert_written_spawn_failure(false);
}

#[cfg(unix)]
#[test]
fn written_pty_spawn_failure_suppresses_completion_but_keeps_status() {
    assert_written_spawn_failure(true);
}

#[cfg(unix)]
fn assert_written_spawn_failure(pty: bool) {
    use crate::bash_background::{with_spawn_receipt, SpawnReceipt, StartupOutcome};

    let registry = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
    let session = "failed-spawn-reply";
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let receipt = Arc::new(
        SpawnReceipt::new(Instant::now() + Duration::from_secs(30)).with_launch_reply(true),
    );
    let error = with_spawn_receipt(receipt.clone(), || {
        let plan = crate::sandbox_spawn::SpawnPlan::Unsandboxed;
        let shell = crate::bash_background::BashShell::Bash;
        let shell_path = crate::bash_background::resolve_shell_path(false, shell).unwrap();
        let workdir = project.path().join("missing-workdir");
        let limit = crate::bash_background::HardKill::After(Duration::from_secs(30));
        if pty {
            // The terminal backend can replace a missing working directory.
            // A NUL in the command argument forces process creation to fail.
            return registry.spawn_pty_with_shell(
                plan,
                "printf should-not-run\0",
                shell,
                shell_path,
                session.into(),
                project.path().into(),
                HashMap::new(),
                limit,
                None,
                storage.path().to_path_buf(),
                1,
                true,
                false,
                Some(project.path().to_path_buf()),
                24,
                80,
            );
        }
        registry.spawn_with_shell_in_slot(
            plan,
            "printf should-not-run",
            shell,
            shell_path,
            session.into(),
            workdir,
            HashMap::new(),
            limit,
            None,
            storage.path().to_path_buf(),
            crate::bash_background::TaskSlot::Background { max: 1 },
            true,
            false,
            Some(project.path().to_path_buf()),
        )
    })
    .unwrap_err();
    let StartupOutcome::Task(task) = receipt.expire() else {
        panic!("the failed launch committed its task: {error}");
    };
    assert_written_failure(&registry, &receipt, session, &task, &error);
    registry.shutdown();
}

#[cfg(target_os = "linux")]
#[test]
fn written_memory_setup_failure_suppresses_completion_but_keeps_status() {
    use crate::bash_background::{with_spawn_receipt, SpawnReceipt};

    let registry = BgTaskRegistry::default();
    let storage = tempfile::tempdir().unwrap();
    let session = "memory-setup-failure";
    let task = random_slug();
    let paths = task_paths(storage.path(), session, &task).unwrap();
    fs::create_dir_all(&paths.dir).unwrap();
    let mut metadata = PersistedTask::starting(
        task.clone(),
        session.into(),
        "printf should-not-run".into(),
        storage.path().into(),
        None,
        Some(30_000),
        true,
        false,
    );
    write_task(&paths.json, &metadata).unwrap();
    let receipt = Arc::new(
        SpawnReceipt::new(Instant::now() + Duration::from_secs(30)).with_launch_reply(true),
    );
    let error = "memory scope setup failed";
    with_spawn_receipt(receipt.clone(), || {
        crate::bash_background::commit_spawn_receipt(&task).unwrap();
        metadata.command_not_started = true;
        registry.finish_local_launch_failure(
            &mut metadata,
            &paths,
            storage.path().into(),
            error,
            &Default::default(),
        );
    });
    assert_written_failure(&registry, &receipt, session, &task, error);
    registry.shutdown();
}

#[cfg(unix)]
fn assert_written_failure(
    registry: &BgTaskRegistry,
    receipt: &crate::bash_background::SpawnReceipt,
    session: &str,
    task: &str,
    error: &str,
) {
    let mut reply = crate::protocol::Response::error("launch", "execution_failed", error);
    receipt.select_launch_reply(Some(&mut reply));
    assert!(!registry.has_completions_for_session(Some(session)));
    assert!(!registry.notice_metadata(task).unwrap().completion_delivered);
    reply
        .notices
        .launch_failure
        .take()
        .unwrap()
        .commit_written_text(error);
    registry.flush_released_watch_notices();
    let metadata = registry.notice_metadata(task).unwrap();
    assert!(metadata.completion_delivered);
    assert_eq!(metadata.status, BgTaskStatus::Failed);
    assert_eq!(metadata.status_reason.as_deref(), Some(error));
    assert!(!registry.has_completions_for_session(Some(session)));
}

/// The call that answers with a launch failure also hands its task to the
/// background, on another thread, so either can come first. In both orders a
/// written reply is the only word of the failure, and a lost reply leads to one
/// notice.
#[test]
fn launch_failure_is_delivered_once_whichever_of_reply_and_promotion_comes_first() {
    use super::launch_reply::{LaunchKind, LaunchReply};

    const ERROR: &str = "the command was not started";
    for (background, written, promoted_first) in [
        (true, true, true),
        (true, true, false),
        (false, true, true),
        (false, true, false),
        (true, false, true),
        (true, false, false),
        (false, false, true),
        (false, false, false),
    ] {
        let case = format!("{background} {written} {promoted_first}");
        let storage = tempfile::tempdir().unwrap();
        let (registry, db, frames) = registry_with_db_and_frames(storage.path());
        // Released notices are published below, not by the watchdog's thread.
        registry
            .inner
            .watchdog_started
            .store(true, Ordering::SeqCst);
        let task = lifecycle_running_fixture(&registry, &storage);
        let slot = LaunchReply::new(background);
        slot.hold(&registry, Arc::clone(&task), LaunchKind::LocalFailure);
        {
            let mut db = DeferredDbWrites::new(&registry, &task);
            let mut state = task.lock_state().unwrap();
            state.metadata.notify_on_completion = background;
            state
                .metadata
                .mark_terminal(BgTaskStatus::Failed, None, Some(ERROR.into()));
            registry
                .persist_task_locked(&task, &state.metadata, &mut db)
                .unwrap();
        }
        registry.post_terminal_transition(&task, true).unwrap();
        let mut reply = crate::protocol::Response::error("launch", "execution_failed", ERROR);
        slot.select(Some(&mut reply));
        let receipt = reply.notices.launch_failure.take().unwrap();

        let answer = || {
            if written {
                receipt.commit_written_text(ERROR);
            }
            drop(receipt);
            drop(reply);
            registry.flush_released_watch_notices();
        };
        if promoted_first {
            registry.promote(&task.task_id, "session").unwrap();
            answer();
        } else {
            answer();
            registry.promote(&task.task_id, "session").unwrap();
        }

        let notices = usize::from(!written);
        assert_eq!(registry.drain_completions().len(), notices, "{case}");
        assert_eq!(
            frames
                .lock()
                .unwrap()
                .iter()
                .filter(|frame| matches!(frame, PushFrame::BashCompleted(_)))
                .count(),
            notices,
            "{case}"
        );
        // A restarted AFT decides from these two whether to send the notice.
        assert_eq!(
            read_task(&task.paths.json).unwrap().completion_delivered,
            written,
            "{case}"
        );
        let row = crate::db::bash_tasks::get_bash_task(
            &db.lock().unwrap(),
            "opencode",
            "session",
            &task.task_id,
        )
        .unwrap()
        .unwrap();
        assert_eq!(row.completion_delivered, written, "{case}");
    }
}

#[cfg(unix)]
#[test]
fn rehydrating_sandboxed_task_never_respawns_persisted_command() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let sandbox_temp = storage.path().join("sandbox-temp");
    fs::create_dir(&sandbox_temp).unwrap();
    let launcher_script = project.path().join("sandbox-launch");
    let launcher = PathBuf::from("/bin/sh");
    crate::executable_cache::write_executable_with_mode(
            &launcher_script,
            b"while [ \"$#\" -gt 0 ]; do\n  if [ \"$1\" = -- ]; then\n    shift\n    exec \"$@\"\n  fi\n  shift\ndone\nexit 78\n",
            0o700,
        )
        .unwrap();

    let profile = crate::sandbox_profile::SandboxProfile::build(
        vec![project.path().to_path_buf()],
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        sandbox_temp,
    )
    .unwrap();
    let plan = SpawnPlan::launcher_for_test(profile, launcher);
    let spawn_marker = project.path().join("spawn-count");
    let stop_marker = project.path().join("stop-command");
    let quote = |path: &Path| format!("'{}'", path.display().to_string().replace('\'', "'\\''"));
    let command = format!(
        "printf 'spawn\\n' >> {}; {}",
        quote(&spawn_marker),
        crate::test_gate::gate_exists(&quote(&stop_marker), "sleep 0.05")
    );

    let original = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
    let task_id = original
        .spawn(
            plan,
            &command,
            "sandbox-rehydrate".to_string(),
            project.path().to_path_buf(),
            HashMap::new(),
            crate::bash_background::HardKill::After(Duration::from_secs(30)),
            None,
            storage.path().to_path_buf(),
            10,
            true,
            false,
            Some(project.path().to_path_buf()),
        )
        .unwrap();
    let started = Instant::now();
    while !spawn_marker.exists() {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "original sandboxed task did not start"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    original.detach();

    let restarted = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
    restarted
        .replay_session(storage.path(), "sandbox-rehydrate")
        .unwrap();
    let replayed = restarted
        .status(
            &task_id,
            "sandbox-rehydrate",
            Some(project.path()),
            Some(storage.path()),
            4096,
        )
        .expect("rehydrated sandbox task");
    assert_eq!(replayed.info.status, BgTaskStatus::Running);
    assert!(replayed.sandbox_native);

    std::thread::sleep(Duration::from_millis(650));
    assert_eq!(
        fs::read_to_string(&spawn_marker).unwrap().lines().count(),
        1,
        "registry replay must observe the persisted process without spawning its command"
    );

    fs::write(&stop_marker, "stop").unwrap();
    let terminal = wait_for_terminal_snapshot(
        &restarted,
        &task_id,
        "sandbox-rehydrate",
        project.path(),
        storage.path(),
    );
    assert_eq!(terminal.info.status, BgTaskStatus::Completed);
    assert_eq!(
        fs::read_to_string(&spawn_marker).unwrap().lines().count(),
        1
    );
    restarted.detach();
}

#[cfg(windows)]
fn wait_for_file(path: &Path) -> String {
    wait_for_nonempty_file(path, Duration::from_secs(30))
        .unwrap_or_else(|| panic!("timed out waiting for non-empty {}", path.display()))
}

#[cfg(windows)]
fn wait_for_nonempty_file(path: &Path, timeout: Duration) -> Option<String> {
    // Task io/ artifacts are now pre-created empty (O_EXCL) at spawn under
    // the control/io split, then filled by the child (stdout/stderr) or the
    // daemon after observing exit (the exit marker). Existence is therefore
    // no longer a readiness signal — wait for non-empty content, matching
    // production's read_exit_marker, which treats an empty marker as "not
    // yet written".
    let started = Instant::now();
    loop {
        if let Ok(content) = fs::read_to_string(path) {
            if !content.trim().is_empty() {
                return Some(content);
            }
        }
        if started.elapsed() >= timeout {
            return None;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(windows)]
fn windows_probe_diagnostics(
    paths: &TaskPaths,
    launched_at_ms: u64,
    shell: crate::bash_background::BashShell,
) -> String {
    use std::io::Read;

    const TAIL_BYTES: usize = 4096;
    let output_tail = |tail: std::io::Result<Vec<u8>>| match tail {
        Ok(bytes) => format!("{:?}", String::from_utf8_lossy(&bytes)),
        Err(error) => format!("<unreadable: {error}>"),
    };
    let stderr = read_file_tail_capped(paths, TaskArtifact::Stderr, TAIL_BYTES);
    let witness_start_ms = |prefix| {
        stderr.as_ref().ok().and_then(|bytes| {
            String::from_utf8_lossy(bytes).lines().find_map(|line| {
                let started: u64 = line.strip_prefix(prefix)?.parse().ok()?;
                started.checked_sub(launched_at_ms)
            })
        })
    };
    let bash_started_ms = witness_start_ms("AFT_BASH_WITNESS_STARTED_MS=");
    let powershell_started_ms = witness_start_ms("AFT_POWERSHELL_WITNESS_STARTED_MS=");
    let rust_started_ms = witness_start_ms("AFT_RUST_WITNESS_STARTED_MS=");
    let record = match read_task(&paths.json) {
        Ok(record) => format!(
            "status={:?}, pid={:?}, root_alive={:?}, windows_job={}, exit_code={:?}, \
             exit_marker_unavailable={:?}, status_reason={:?}, started_at={}, finished_at={:?}",
            record.status,
            record.child_pid,
            record
                .child_pid
                .map(|pid| is_recorded_process_alive(pid, record.started_at)),
            record.windows_job,
            record.exit_code,
            record.exit_marker_unavailable,
            record.status_reason,
            record.started_at,
            record.finished_at,
        ),
        Err(error) => format!("<unreadable: {error}>; root_alive=unknown"),
    };
    // The POSIX wrapper writes exit.tmp before renaming it to exit. If it
    // got that far, the temp file can distinguish a rename failure from a
    // command that never returned to the wrapper.
    let pending = fs::File::open(paths.exit.with_extension("tmp"))
        .and_then(|mut file| {
            let mut bytes = [0; 64];
            let len = file.read(&mut bytes)?;
            Ok(format!("{:?}", String::from_utf8_lossy(&bytes[..len])))
        })
        .unwrap_or_else(|error| format!("<unreadable: {error}>"));
    let shell = crate::windows_shell::bash_tool_candidates(shell);
    format!(
        "Bash tool shell: {shell:?}\n\
         persisted task record ({}): {record}\n\
         pending exit marker (exit.tmp): {pending}\n\
         spawn requested at {launched_at_ms}, diagnostics at {} (Unix ms)\n\
         time from spawn request to first witness statement (ms): Bash={bash_started_ms:?}, PowerShell={powershell_started_ms:?}, Rust={rust_started_ms:?}\n\
         {} (last {TAIL_BYTES} bytes): {}\n\
         {} (last {TAIL_BYTES} bytes): {}",
        paths.json.display(),
        unix_millis(),
        paths.stdout.display(),
        output_tail(read_file_tail_capped(paths, TaskArtifact::Stdout, TAIL_BYTES)),
        paths.stderr.display(),
        output_tail(stderr),
    )
}

#[cfg(windows)]
fn spawn_windows_registry_command(command: &str) -> (BgTaskRegistry, tempfile::TempDir, String) {
    spawn_windows_registry_command_with_plan(
        SpawnPlan::Unsandboxed,
        crate::bash_background::BashShell::Bash,
        command,
        HashMap::new(),
    )
}

#[cfg(windows)]
fn spawn_windows_registry_command_with_plan(
    plan: SpawnPlan,
    shell: crate::bash_background::BashShell,
    command: &str,
    environment: HashMap<String, String>,
) -> (BgTaskRegistry, tempfile::TempDir, String) {
    let registry = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
    let dir = tempfile::tempdir().unwrap();
    let shell_path = PathBuf::from(if shell.is_powershell() {
        "pwsh.exe"
    } else {
        "cmd.exe"
    });
    let task_id = registry
        .spawn_with_shell(
            plan,
            command,
            shell,
            shell_path,
            "session".to_string(),
            dir.path().to_path_buf(),
            environment,
            crate::bash_background::HardKill::After(Duration::from_secs(90)),
            None,
            dir.path().to_path_buf(),
            10,
            false,
            false,
            Some(dir.path().to_path_buf()),
        )
        .unwrap();
    (registry, dir, task_id)
}

#[cfg(windows)]
fn windows_bash_witness_command(probe: &str) -> String {
    // A builtin marks Bash startup before the probe launches another process or reads stdin.
    format!(
        r#"printf 'AFT_BASH_WITNESS_STARTED_MS=%s\n' "$(( ${{EPOCHREALTIME/./}} / 1000 ))" >&2; {probe}"#,
    )
}

#[cfg(windows)]
fn assert_windows_piped_background_stdin_eof(probe: &str, expected_stdout: &[u8]) {
    assert_windows_piped_command_stdout(
        crate::bash_background::BashShell::Bash,
        &windows_bash_witness_command(probe),
        HashMap::new(),
        expected_stdout,
    );
}

#[cfg(windows)]
fn assert_windows_piped_command_stdout(
    shell: crate::bash_background::BashShell,
    command: &str,
    environment: HashMap<String, String>,
    expected_stdout: &[u8],
) {
    let launched_at_ms = unix_millis();
    let (registry, _dir, task_id) = spawn_windows_registry_command_with_plan(
        SpawnPlan::Unsandboxed,
        shell,
        command,
        environment,
    );
    let _reap = super::test_support::KillTasksOnDrop::new(registry.clone());
    let task = registry.task_for_session(&task_id, "session").unwrap();
    // Generous: a cold Windows PowerShell 5.1 start on a hosted Windows Arm
    // runner took longer than 10 s before its first statement. A blocked
    // stdin read still fails here, just later.
    let marker = wait_for_nonempty_file(&task.paths.exit, Duration::from_secs(60));
    assert_eq!(
        marker.as_deref().map(str::trim),
        Some("0"),
        "{command}: expected zero exit in {} (None means timed out waiting for non-empty marker)\n{}",
        task.paths.exit.display(),
        windows_probe_diagnostics(&task.paths, launched_at_ms, shell),
    );
    let stdout =
        read_file_tail_capped(&task.paths, TaskArtifact::Stdout, expected_stdout.len() + 1);
    assert!(
        stdout
            .as_deref()
            .is_ok_and(|bytes| bytes == expected_stdout),
        "{command}: expected stdout {:?}\n{}",
        String::from_utf8_lossy(expected_stdout),
        windows_probe_diagnostics(&task.paths, launched_at_ms, shell),
    );
}

#[cfg(windows)]
#[test]
fn windows_piped_background_stdin_cat_reaches_eof() {
    assert_windows_piped_background_stdin_eof("command -p cat", b"");
}

#[cfg(windows)]
#[test]
fn windows_piped_background_stdin_read_reaches_eof() {
    assert_windows_piped_background_stdin_eof(
        r#"read -r x; result=$?; [ "$result" -eq 1 ] && [ -z "$x" ]"#,
        b"",
    );
}

#[cfg(windows)]
const POWERSHELL_STDIN_PROBE: &str = concat!(
    "[Console]::Error.WriteLine(('AFT_POWERSHELL_WITNESS_STARTED_MS={0}' -f ",
    "[DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds())); ",
    "[Console]::Write([Console]::In.Read())",
);

#[cfg(windows)]
#[test]
fn windows_piped_background_stdin_powershell_reaches_eof() {
    assert_windows_piped_background_stdin_eof(
        &format!(
            r#"powershell.exe -NoProfile -NonInteractive -Command "{POWERSHELL_STDIN_PROBE}""#
        ),
        b"-1",
    );
}

#[cfg(windows)]
#[test]
fn windows_piped_background_stdin_powershell_shell_reaches_eof() {
    assert_windows_piped_command_stdout(
        crate::bash_background::BashShell::Powershell,
        POWERSHELL_STDIN_PROBE,
        HashMap::new(),
        b"-1",
    );
}

#[cfg(windows)]
#[test]
fn windows_piped_background_stdin_direct_powershell_shell_reaches_eof() {
    // An environment variable above cmd.exe's limit bypasses the waiter.
    let environment = HashMap::from([("AFT_LONG_PIPE_ENV".into(), "x".repeat(8192))]);
    assert_windows_piped_command_stdout(
        crate::bash_background::BashShell::Powershell,
        POWERSHELL_STDIN_PROBE,
        environment,
        b"-1",
    );
}

#[cfg(windows)]
#[test]
fn windows_relaxed_unenforced_pipe_spawn_strips_daemon_environment() {
    use crate::sandbox_spawn::environment_tests::{
        assert_stripped_environment_with_path_check, request_environment,
        with_configured_daemon_environment,
    };
    use std::collections::BTreeSet;
    use std::io::Write as _;

    // libtest's exact name for this test; `module_path!()` would add the
    // crate name, which `--exact` doesn't match, and the child would run nothing.
    const TEST: &str =
        "bash_background::registry::tests::windows_relaxed_unenforced_pipe_spawn_strips_daemon_environment";
    const WITNESS: &str = "AFT_TEST_WINDOWS_PIPE_ENV_WITNESS";
    if std::env::var_os(WITNESS).as_deref() == Some(std::ffi::OsStr::new("1")) {
        eprintln!("AFT_RUST_WITNESS_STARTED_MS={}", unix_millis());
        let mut stdout = std::io::stdout().lock();
        // Frame the native environment separately from libtest's status text.
        stdout.write_all(b"\0").unwrap();
        for (key, value) in std::env::vars() {
            write!(stdout, "{key}\0{value}\0").unwrap();
        }
        return;
    }

    with_configured_daemon_environment(
        TEST,
        |command| {
            // Put a unique directory at each end of the controlled PATH
            // so a reset or truncation cannot pass the membership check.
            let fixture = tempfile::tempdir().unwrap();
            let first = fixture.path().join("first tools");
            let last = fixture.path().join("last tools");
            fs::create_dir(&first).unwrap();
            fs::create_dir(&last).unwrap();
            let system = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32");
            let mut entries = vec![
                first.join(""),
                PathBuf::new(),
                system.join("WindowsPowerShell").join("v1.0"),
                system.clone(),
            ];
            for binary in ["git.exe", "pwsh.exe"] {
                if let Ok(path) = which::which(binary) {
                    entries.extend(path.parent().map(Path::to_path_buf));
                }
            }
            entries.extend(
                (0..160)
                    .map(|i| system.join(format!("unused tool directory with long name {i:03}"))),
            );
            entries.push(last);
            let path = std::env::join_paths(entries)
                .unwrap()
                .into_string()
                .unwrap();
            assert!(path.encode_utf16().count() > 8191 && path.contains(";;"));
            command.env("PATH", path);
            fixture
        },
        || {
            // Read the native environment after Git Bash converts PATH back
            // to Windows form. Re-enter the test binary to avoid PowerShell's
            // cold start and cmd.exe's 8191-character environment limit.
            let exe = std::env::current_exe().unwrap();
            let exe = exe.to_str().unwrap().replace('\'', "'\\''");
            let probe = windows_bash_witness_command(&format!(
                "{WITNESS}=1 '{exe}' --exact {TEST} --nocapture"
            ));
            let launched_at_ms = unix_millis();
            let (registry, _dir, task_id) = spawn_windows_registry_command_with_plan(
                SpawnPlan::Unenforced {
                    mode: crate::config::SandboxMode::Standard,
                    worker_gh_fence: true,
                },
                crate::bash_background::BashShell::Bash,
                &probe,
                request_environment(),
            );
            let _reap = super::test_support::KillTasksOnDrop::new(registry.clone());
            let task = registry.task_for_session(&task_id, "session").unwrap();
            let marker = wait_for_nonempty_file(&task.paths.exit, Duration::from_secs(30));
            assert_eq!(
                marker.as_deref().map(str::trim),
                Some("0"),
                "expected zero exit in {} (None means timed out waiting for non-empty marker)\n{}",
                task.paths.exit.display(),
                windows_probe_diagnostics(
                    &task.paths,
                    launched_at_ms,
                    crate::bash_background::BashShell::Bash,
                ),
            );
            let stdout = registry
                .read_artifact(&task_id, "session", TaskArtifact::Stdout)
                .unwrap();
            // NUL separates exact key and value fields, including multiline values.
            let stdout = String::from_utf8(stdout).unwrap();
            let (_, dump) = stdout.split_once('\0').expect("missing environment dump");
            let (dump, _) = dump
                .rsplit_once('\0')
                .expect("unterminated environment dump");
            let mut fields = dump.split('\0');
            let mut environment = HashMap::new();
            while let Some(key) = fields.next() {
                let value = fields.next().expect("environment key without a value");
                environment.insert(key.to_ascii_uppercase(), value.to_owned());
            }
            assert_stripped_environment_with_path_check(environment, true, |path, expected| {
                // Shells may add their own bins. MSYS can also drop empty
                // list fields and normalize the spelling of directory paths.
                let entries = |value: &str| -> BTreeSet<PathBuf> {
                    std::env::split_paths(value)
                        .filter(|entry| !entry.as_os_str().is_empty())
                        .map(|entry| {
                            PathBuf::from(
                                entry
                                    .to_string_lossy()
                                    .replace('/', "\\")
                                    .to_ascii_lowercase(),
                            )
                        })
                        .collect()
                };
                let actual = entries(path);
                let expected = entries(expected);
                let missing = expected.difference(&actual).collect::<Vec<_>>();
                assert!(
                    missing.is_empty(),
                    "child lost AFT's effective PATH entries: {missing:?}\nexpected: {expected:?}\nactual: {actual:?}"
                );
            });
        },
    );
}

#[cfg(windows)]
#[test]
fn windows_spawn_writes_exit_marker_for_zero_exit() {
    let (registry, _dir, task_id) = spawn_windows_registry_command("exit 0");
    let exit_path = registry.task_exit_path(&task_id, "session").unwrap();

    let content = wait_for_file(&exit_path);

    assert_eq!(content.trim(), "0");
}

#[cfg(windows)]
#[test]
fn windows_spawn_writes_exit_marker_for_nonzero_exit() {
    let (registry, _dir, task_id) = spawn_windows_registry_command("exit 42");
    let exit_path = registry.task_exit_path(&task_id, "session").unwrap();

    let content = wait_for_file(&exit_path);

    assert_eq!(content.trim(), "42");
}

#[cfg(windows)]
#[test]
fn windows_restart_recovers_explicit_exit_status_without_daemon() {
    for slot in [
        super::super::TaskSlot::Foreground,
        super::super::TaskSlot::Background { max: 10 },
    ] {
        let dir = tempfile::tempdir().unwrap();
        let release = dir.path().join("release");
        let original = BgTaskRegistry::default();
        let command = format!(
                "while (!(Test-Path -LiteralPath '{}')) {{ Start-Sleep -Milliseconds 20 }}; Write-Output hi; exit 3",
                release.display().to_string().replace('\'', "''")
            );
        let task_id = original
            .spawn_with_shell_in_slot_typed(
                SpawnPlan::Unsandboxed,
                &command,
                crate::bash_background::BashShell::Powershell,
                PathBuf::from("pwsh.exe"),
                "session".into(),
                dir.path().into(),
                HashMap::new(),
                crate::bash_background::HardKill::After(Duration::from_secs(30)),
                None,
                dir.path().into(),
                slot,
                true,
                false,
                Some(dir.path().into()),
                false,
            )
            .unwrap();
        let paths = original.task(&task_id).unwrap().paths.clone();
        let before = read_task(&paths.json).unwrap();
        original.detach();
        drop(original);
        let restarted = BgTaskRegistry::default();
        let replayed = restarted.replay_session(dir.path(), "session");
        let during = restarted.status(
            &task_id,
            "session",
            Some(dir.path()),
            Some(dir.path()),
            8192,
        );
        fs::write(&release, "finish").unwrap();
        assert_eq!(before.status, BgTaskStatus::Running);
        replayed.unwrap();
        assert_eq!(during.unwrap().info.status, BgTaskStatus::Running);
        assert_eq!(wait_for_file(&paths.exit).trim(), "3");
        let done = restarted
            .status(
                &task_id,
                "session",
                Some(dir.path()),
                Some(dir.path()),
                8192,
            )
            .unwrap();
        assert_eq!(done.exit_code, Some(3), "{done:?}");
        assert_eq!(done.info.status, BgTaskStatus::Failed);
        assert!(done.output_preview.contains("hi"), "{done:?}");
    }
}

#[cfg(windows)]
#[test]
fn windows_spawn_captures_stdout_to_disk() {
    let (registry, _dir, task_id) = spawn_windows_registry_command("echo hello");
    let task = registry.task_for_session(&task_id, "session").unwrap();
    let stdout_path = task.paths.stdout.clone();
    let exit_path = task.paths.exit.clone();

    let _ = wait_for_file(&exit_path);
    let stdout = fs::read_to_string(stdout_path).expect("read stdout");

    assert!(stdout.contains("hello"), "stdout was {stdout:?}");
}

#[cfg(windows)]
#[test]
fn windows_prefers_pwsh_when_no_posix_shell_is_available() {
    // Simulate a host that has both PowerShell versions but no POSIX shell.
    let candidates = crate::windows_shell::shell_candidates_with(
        |binary| match binary {
            "pwsh.exe" => Some(std::path::PathBuf::from(r"C:\pwsh\pwsh.exe")),
            "powershell.exe" => Some(std::path::PathBuf::from(r"C:\ps\powershell.exe")),
            _ => None,
        },
        || None,
    );
    let shell = candidates.first().expect("at least one candidate").clone();
    assert_eq!(shell, crate::windows_shell::WindowsShell::Pwsh);
    assert_eq!(shell.binary().as_ref(), "pwsh.exe");
}

/// Windows wrappers return the command's status; the daemon writes the
/// authoritative exit marker through its retained handle.
#[cfg(windows)]
#[test]
fn windows_shell_cmd_wrapper_writes_marker_via_temp_rename() {
    let exit_path = Path::new(r"C:\Temp\bash-test.exit");
    let script =
        crate::windows_shell::WindowsShell::Cmd.wrapper_script("cmd /c exit 42", exit_path);

    assert!(
        script.contains("set CODE=%ERRORLEVEL%"),
        "wrapper must capture the child exit code: {script}"
    );
    assert!(
        script.contains("exit /B %CODE%"),
        "wrapper must propagate the child exit code: {script}"
    );
    // The child records its own exit marker into io/ via temp-file +
    // rename so detached tasks whose spawning daemon is gone still report
    // exit. In-place writes are blocked by the daemon's retained io/exit
    // handle; the rename succeeds (FILE_SHARE_DELETE) and swaps atomically.
    assert!(
        script.contains("bash-test.exit"),
        "wrapper must target the exit marker path: {script}"
    );
    assert!(
        script.contains("move /Y"),
        "wrapper must write the marker atomically via temp-file + rename: {script}"
    );
}

/// `bg_command()` for Cmd no longer needs `/V:ON` — the wrapper is now
/// written to a `.bat` file where batch-line evaluation captures
/// `%ERRORLEVEL%` correctly without delayed expansion. We still need
/// `/D` (skip AutoRun) and `/S` (simple quote-stripping for paths with
/// internal `"`-quoting from `cmd_quote`).
#[cfg(windows)]
#[test]
fn windows_shell_cmd_bg_command_uses_minimal_cmd_flags() {
    use crate::windows_shell::WindowsShell;
    let cmd = WindowsShell::Cmd.bg_command("echo wrapped");
    let args: Vec<&std::ffi::OsStr> = cmd.get_args().collect();
    let args_strs: Vec<&str> = args.iter().filter_map(|a| a.to_str()).collect();
    assert_eq!(
        args_strs,
        vec!["/D", "/S", "/C", "echo wrapped"],
        "Cmd::bg_command must prepend /D /S /C"
    );
}

/// PowerShell variants don't need `/V:ON`-style flags; their
/// `bg_command()` args stay on the standard `-Command` path.
#[cfg(windows)]
#[test]
fn windows_shell_pwsh_bg_command_uses_standard_args() {
    use crate::windows_shell::WindowsShell;
    let cmd = WindowsShell::Pwsh.bg_command("Get-Date");
    let args: Vec<&std::ffi::OsStr> = cmd.get_args().collect();
    let args_strs: Vec<&str> = args.iter().filter_map(|a| a.to_str()).collect();
    assert!(
        args_strs.contains(&"-Command"),
        "Pwsh::bg_command must use -Command: {args_strs:?}"
    );
    assert!(
        args_strs.contains(&"Get-Date"),
        "Pwsh::bg_command must include the user command body"
    );
}

#[cfg(unix)]
fn spawn_long_running_task(
    registry: &BgTaskRegistry,
    session: &str,
    storage: &Path,
    project: &Path,
) -> String {
    registry
        .spawn(
            SpawnPlan::Unsandboxed,
            "sleep 30",
            session.to_string(),
            project.to_path_buf(),
            HashMap::new(),
            crate::bash_background::HardKill::After(Duration::from_secs(60)),
            None,
            storage.to_path_buf(),
            10,
            true,
            false,
            Some(project.to_path_buf()),
        )
        .unwrap()
}

#[cfg(unix)]
#[test]
fn log_capture_spawned_bash_pid_and_truncated_command() {
    let storage = tempfile::tempdir().expect("storage dir");
    let root = storage.path().join("project");
    fs::create_dir_all(&root).unwrap();
    let registry = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
    let session = "spawn-log-session";
    let command = format!("sleep 30\n#{}", "x".repeat(220));
    let ((task_id, child_pid), lines) = crate::logging::capture_log_lines(|| {
        let task_id = registry
            .spawn(
                SpawnPlan::Unsandboxed,
                &command,
                session.to_string(),
                root.clone(),
                HashMap::new(),
                super::super::HardKill::After(Duration::from_secs(60)),
                None,
                storage.path().to_path_buf(),
                10,
                true,
                false,
                Some(root.clone()),
            )
            .unwrap();
        let child_pid = registry
            .task_for_session(&task_id, session)
            .unwrap()
            .lock_state()
            .unwrap()
            .metadata
            .child_pid
            .unwrap();
        (task_id, child_pid)
    });

    let expected_command: String = command
        .chars()
        .take(200)
        .map(|character| match character {
            '\n' | '\r' => ' ',
            other => other,
        })
        .collect();
    let spawn_logs: Vec<_> = lines
        .iter()
        .filter(|line| line.contains("bash spawned task="))
        .collect();
    assert_eq!(spawn_logs.len(), 1, "captured spawn logs: {lines:?}");
    assert!(
            spawn_logs[0].ends_with(&format!(
                "bash spawned task={task_id} pid={child_pid} session={session} root={} cmd={expected_command}",
                root.display()
            )),
            "{}",
            spawn_logs[0]
        );
    assert!(registry.kill(&task_id, session).is_ok());
    registry.shutdown();
}

#[test]
fn spawn_log_includes_the_provider_route_when_bound() {
    use crate::bash_background::{with_spawn_receipt, SpawnReceipt};

    let receipt = std::sync::Arc::new(
        SpawnReceipt::new(std::time::Instant::now()).with_log_route(45, 2, 123),
    );
    let ((), lines) = crate::logging::capture_log_lines(|| {
        with_spawn_receipt(receipt, || {
            log_bash_spawn("bash-abc", 1, "ses-test", Path::new("/project"), "ls");
        });
    });
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains(
        "bash spawned task=bash-abc pid=1 session=ses-test channel=45 epoch=2 corr=123 root="
    ));
    assert!(lines[0].ends_with(" cmd=ls"));
}

/// What the durable log file receives for a background spawn: the captured
/// line passed through the same redactor `TeeWriter` applies. Inline
/// credentials in common shell shapes must not reach the file, and the
/// ordinary commands beside them must survive unchanged.
#[test]
fn spawn_log_masks_inline_command_credentials() {
    let root = Path::new("/project");
    let durable = |command: &str| -> String {
        let ((), lines) = crate::logging::capture_log_lines(|| {
            log_bash_spawn("bgb_0123456789", 1, "ses_abcDEF0123456789", root, command)
        });
        assert_eq!(lines.len(), 1, "{lines:?}");
        crate::log_redact::aft_redactor(&lines[0]).into_owned()
    };
    // The token body is 36 characters; only 15 survive the 200-character
    // cut, too few for the GitHub token pattern to recognise.
    let cut_token_body = "A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8";
    let cut_token_command = format!("#{} ghp_{cut_token_body}", "x".repeat(179));
    let inline_password = "Ab3dEfGhIjKlMnOpQrStUvWxYz0123456789-_aBcDe";
    assert_eq!(inline_password.len(), 43);
    let inline_command = format!(
            "cd /work/x/opencode PW={inline_password} curl -s -u \"opencode:$PW\" http://127.0.0.1:4599/api/status"
        );
    // Only ten value characters would survive a cut made before masking.
    let cut_assignment = format!("#{} X={inline_password}", "x".repeat(186));
    let mut problems = Vec::new();
    for (command, secret) in [
        ("GITHUB_TOKEN=plainvalue123 gh api /user", "plainvalue123"),
        ("export OPENAI_API_KEY=plainvalue123", "plainvalue123"),
        ("export DB_PASSWORD='plain value 123'", "plain value 123"),
        ("PGPASSWORD=plainvalue123 psql -h db", "plainvalue123"),
        ("PASS=plainvalue123 ./run", "plainvalue123"),
        ("DB_PW=plainvalue123 ./run", "plainvalue123"),
        ("DB_PASS=plainvalue123 ./run", "plainvalue123"),
        (inline_command.as_str(), inline_password),
        (cut_assignment.as_str(), &inline_password[..10]),
        (
            "docker login --password plainvalue123 -u me",
            "plainvalue123",
        ),
        ("cargo login --token plainvalue123", "plainvalue123"),
        ("mysql -u root -pplainvalue123 app", "plainvalue123"),
        (cut_token_command.as_str(), &cut_token_body[..15]),
    ] {
        let line = durable(command);
        if line.contains(secret) {
            problems.push(format!("secret survived: {line}"));
        }
    }
    for command in [
        "cargo test -p agent-file-tools --lib -- log_redact",
        "git log -p -3 -- crates/aft/src/log_redact.rs",
        "ssh -p 2222 deploy@host",
        "TOKENIZERS_PARALLELISM=false MAX_TOKENS=4096 python train.py",
        "GIT_AUTHOR_NAME=Someone GH_SHIM_BYPASS=1 git commit -m x",
        "export GITHUB_TOKEN=$GH_TOKEN",
        "gcloud secrets versions access latest --secret=prod-db",
        "PWD=/tmp/x SHA=3f2c9a1b7e4d5c6a8b9f0e1d2c3b4a5968778695 ./run",
        "COUNT=12345678901234567 URL=https://example.com/a ./run",
    ] {
        let line = durable(command);
        if !line.ends_with(&format!("cmd={command}")) {
            problems.push(format!("mangled: {line}"));
        }
    }
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../fixtures/log_redaction_cases.json")).unwrap();
    let command_logs = fixture["command_logs"].as_array().unwrap();
    assert!(!command_logs.is_empty());
    for case in command_logs {
        let input = case["input"].as_str().unwrap();
        let (_, command) = input.split_once(" cmd=").unwrap();
        let line = durable(command);
        assert!(line.ends_with(case["expected"].as_str().unwrap()), "{line}");
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}
