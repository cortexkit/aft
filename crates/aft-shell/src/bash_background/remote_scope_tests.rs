use super::*;

// Only the Linux scope tests below persist scoped launches.
#[cfg(target_os = "linux")]
use super::super::fixture::persist_accepted_with_snapshot_scope;

#[tokio::test]
async fn local_fallback_records_and_masks_credentials_not_forwarded_to_runon() {
    const TOKEN: &str = "synthetic-local-credential";
    let daemon = daemon(Script::KnownRefused, "exec-remote/v1").await;
    let dir = tempfile::tempdir().unwrap();
    ensure_git_fixture(dir.path());
    let registry = registry();
    let task_id = registry
        .spawn_remote(
            launch(daemon.connection.clone()),
            SpawnPlan::Unsandboxed,
            "printf 'fallback length=%s value=%s\\n' \"${#AFT_TEST_FALLBACK_API_TOKEN}\" \"$AFT_TEST_FALLBACK_API_TOKEN\"",
            resolve_posix_shell(),
            "session".into(),
            dir.path().into(),
            HashMap::from([("AFT_TEST_FALLBACK_API_TOKEN".into(), TOKEN.into())]),
            crate::bash_background::HardKill::After(Duration::from_secs(30)),
            None,
            dir.path().into(),
            crate::bash_background::TaskSlot::Background { max: 10 },
            true,
            false,
            Some(dir.path().into()),
        )
        .unwrap();
    let done = terminal(&registry, &task_id).await;
    assert_eq!(done.info.status, BgTaskStatus::Completed, "{done:?}");
    assert!(done
        .output_preview
        .contains(&format!("fallback length={}", TOKEN.len())));
    assert!(done
        .output_preview
        .contains(crate::log_redact::SECRET_PLACEHOLDER));
    assert!(!done.output_preview.contains(TOKEN));

    let task = registry.task(&task_id).unwrap();
    let saved = read_task(&task.paths.json).unwrap();
    assert!(saved.local_fallback_started);
    assert_eq!(saved.completion_has_env_secrets, Some(true));
    assert_eq!(saved.completion_has_non_ticket_env_secrets, Some(true));
    let notice = registry.completion_snapshot_for_task(&task).unwrap();
    assert!(notice
        .output_preview
        .contains(crate::log_redact::SECRET_PLACEHOLDER));
    assert!(!notice.output_preview.contains(TOKEN));
}

#[test]
fn remote_fallback_arms_a_local_timeout_without_charging_remote_time() {
    let dir = tempfile::tempdir().unwrap();
    let (registry, task_id, paths) = persist_accepted_with_snapshot(
        dir.path(),
        dir.path().join("unused-connection"),
        "sleep 30",
    );
    let task = registry.task(&task_id).unwrap();
    let remote = {
        let mut state = task.state.lock().unwrap();
        // The remote admission happened two minutes ago. The local command's
        // 30-second timeout starts with its own spawn, not that remote wait.
        state.metadata.started_at = unix_millis().saturating_sub(120_000);
        write_task(&paths.json, &state.metadata).unwrap();
        state.metadata.remote.clone().unwrap()
    };
    let fallback_started_at = unix_millis();
    registry
        .restored_remote_fallback(&task, &remote, "capacity", None)
        .unwrap();
    let remaining = crate::bash_background::hard_kill_timer::armed_remaining_for_test(&task);
    let local_started_at = task.lock_state().unwrap().metadata.started_at;
    let _ = registry.kill(&task_id, "session");

    let remaining = remaining.expect("the running local fallback had no hard-kill deadline");
    assert!(local_started_at >= fallback_started_at);
    assert!(
        remaining > Duration::from_secs(20) && remaining <= Duration::from_secs(30),
        "local fallback received {remaining:?} instead of its own 30-second budget"
    );
}

/// Waits for `task` to finish and returns its status, stopping it through
/// `live` if it is still running after ten seconds.
fn status_after_deadline(
    live: &BgTaskRegistry,
    task: &crate::bash_background::registry::BgTask,
) -> BgTaskStatus {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !task.is_terminal() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let status = task.lock_state().unwrap().metadata.status.clone();
    if !status.is_terminal() {
        let _ = live.kill(&task.task_id, "session");
    }
    status
}

/// A restored remote task with a two-second limit, and a second registry that
/// can hold the same task. A shorter limit can pass on a busy computer before
/// the second registry has taken part.
struct SharedFallback {
    _dir: tempfile::TempDir,
    original: BgTaskRegistry,
    adopter: BgTaskRegistry,
    task: std::sync::Arc<crate::bash_background::registry::BgTask>,
    remote: RemoteTask,
}

impl SharedFallback {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (original, task_id, paths) = persist_accepted_with_snapshot(
            dir.path(),
            dir.path().join("unused-connection"),
            "sleep 30",
        );
        let adopter = registry();
        let task = original.task(&task_id).unwrap();
        let remote = {
            let mut state = task.state.lock().unwrap();
            state.metadata.timeout_ms = Some(2_000);
            write_task(&paths.json, &state.metadata).unwrap();
            state.metadata.remote.clone().unwrap()
        };
        Self {
            _dir: dir,
            original,
            adopter,
            task,
            remote,
        }
    }

    /// Makes both registries' watchdog passes skip their hard-kill check, so
    /// only the hard-kill timer can stop the local fallback in time.
    fn stall_watchdogs(&self) -> (impl Drop, impl Drop) {
        (
            crate::bash_background::watchdog::stall_timeout_checks_for_test(&self.original),
            crate::bash_background::watchdog::stall_timeout_checks_for_test(&self.adopter),
        )
    }

    fn start_local_fallback(&self) {
        self.original
            .restored_remote_fallback(&self.task, &self.remote, "capacity", None)
            .unwrap();
        assert!(
            crate::bash_background::hard_kill_timer::is_armed_for_test(&self.task),
            "the local fallback armed no hard-kill deadline"
        );
    }
}

/// A project's replay adopts the task while it still runs remotely, so it
/// arms no deadline of its own. The local fallback then arms the deadline
/// under the registry that restored the task, and that registry detaches.
/// The adopting registry still watches the command, so the deadline must
/// still kill it on time.
#[test]
fn a_fallback_deadline_outlives_its_registry_after_a_remote_adoption() {
    let shared = SharedFallback::new();
    let _stalled = shared.stall_watchdogs();
    shared
        .adopter
        .adopt_claimed_task_for_test(&shared.task)
        .unwrap();
    shared.start_local_fallback();
    shared.original.detach();
    assert_eq!(
        status_after_deadline(&shared.adopter, &shared.task),
        BgTaskStatus::TimedOut,
        "the fallback outlived its two-second hard kill once its arming registry detached"
    );
}

/// A registry adopts the task after its local fallback started, which arms
/// the deadline again under that registry. When it detaches, the registry
/// that restored the task still watches the command and must kill it on time.
#[test]
fn a_fallback_deadline_outlives_a_detaching_adopter() {
    let shared = SharedFallback::new();
    let _stalled = shared.stall_watchdogs();
    shared.start_local_fallback();
    shared
        .adopter
        .adopt_claimed_task_for_test(&shared.task)
        .unwrap();
    shared.adopter.detach();
    assert_eq!(
        status_after_deadline(&shared.original, &shared.task),
        BgTaskStatus::TimedOut,
        "the fallback outlived its two-second hard kill once the adopting registry detached"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires a systemd user manager"]
async fn task_scope_remote_fallback_deadline_survives_reload() {
    super::super::super::super::task_scope::probe_user_manager(Duration::from_secs(1))
        .expect("requires a systemd user manager");
    let dir = tempfile::tempdir().unwrap();
    let (original, task_id, paths) = persist_accepted_with_snapshot_scope(
        dir.path(),
        dir.path().join("unused-connection"),
        "sleep 60",
        None,
        true,
        60,
    );
    original.configure_task_scope_runtime(true, Duration::from_secs(60));
    struct Stop(BgTaskRegistry, String);
    impl Drop for Stop {
        fn drop(&mut self) {
            let _ = self.0.kill_task_scope(&self.1);
        }
    }
    let _stop = Stop(original.clone(), task_id.clone());
    let task = original.task(&task_id).unwrap();
    let remote = {
        let mut state = task.state.lock().unwrap();
        state.metadata.default_hard_kill = true;
        state.metadata.timeout_ms = Some(DEFAULT_BG_TIMEOUT.as_millis() as u64);
        write_task(&paths.json, &state.metadata).unwrap();
        state.metadata.remote.clone().unwrap()
    };
    let (_, logs) = crate::logging::capture_log_lines(|| {
        original
            .restored_remote_fallback(&task, &remote, "capacity", None)
            .unwrap();
    });
    assert!(
        original.inner.task_scopes.get(&task_id).is_some(),
        "fallback did not enter a scope: {:?}; {logs:?}",
        task.state.lock().unwrap().metadata.execution_note
    );
    let saved = read_task(&paths.json).unwrap();
    assert!(saved.local_fallback_started);
    assert!(saved.remote.is_none());
    let recovered = registry();
    recovered.inner.shutdown.store(true, Ordering::SeqCst);
    recovered
        .insert_rehydrated_task(saved, paths, true)
        .unwrap();
    assert_eq!(
        recovered
            .hard_kill_deadline(&task_id, "session")
            .unwrap()
            .limit_ms,
        60000,
        "reloaded local fallback lost the earlier scope deadline"
    );
    original.kill(&task_id, "session").unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn task_scope_remote_failed_unscoped_retry_clears_saved_deadline() {
    for failure in ["unscoped retry", "initial spawn", "scope placement"] {
        let root = tempfile::tempdir().unwrap();
        let (registry, id, paths) = persist_accepted_with_snapshot_scope(
            root.path(),
            root.path().join("unused-connection"),
            "true",
            None,
            true,
            60,
        );
        let task = registry.task(&id).unwrap();
        let digest = task
            .state
            .lock()
            .unwrap()
            .metadata
            .remote
            .as_ref()
            .unwrap()
            .fallback_digest
            .clone()
            .unwrap();
        let layout = resolve_task_layout(&paths.session_dir, &id).unwrap();
        let (plan, shell_path, env, linux_scope, memory_limit_mib, linux_scope_max_runtime_secs) =
            crate::sandbox_spawn::restore_local_launch(&layout, &digest).unwrap();
        let workdir = root.path().join("workdir");
        if failure != "initial spawn" {
            fs::create_dir(&workdir).unwrap();
        }
        {
            let mut state = task.state.lock().unwrap();
            state.metadata.workdir = workdir;
            write_task(&paths.json, &state.metadata).unwrap();
        }
        let launcher = root.path().join("systemd-run");
        let script = format!(
            r#"#!/bin/bash
if [[ $1 == --version ]]; then echo 'systemd 254'; exit 0; fi
while [[ $1 == --* ]]; do shift; done
if [[ $1 == /bin/true ]]; then exec "$@"; fi
echo launch >> "${{0%/*}}/calls"
if [[ '{failure}' == 'scope placement' ]]; then exec sleep 60; fi
rmdir "${{0%/*}}/workdir"
exit 97
"#,
        );
        crate::executable_cache::write_executable(&launcher, script.as_bytes()).unwrap();
        registry.inner.task_scopes.set_launcher_for_test(launcher);
        registry.configure_task_scope_runtime(true, Duration::from_secs(60));
        let launch = || {
            registry.remote_fallback(
                &task,
                LocalFallback {
                    plan,
                    shell_path,
                    env,
                    capture_pipeline: false,
                    memory_limit_mib,
                    linux_scope,
                    linux_scope_max_runtime_secs,
                },
                "capacity",
                None,
            )
        };
        let result = if failure == "scope placement" {
            let metadata_path = paths.json.clone();
            let observed = Arc::new(AtomicBool::new(false));
            let observed_in_probe = Arc::clone(&observed);
            let result = super::super::super::super::task_scope::with_placement_reader_for_test(
                move |_, _| {
                    assert_eq!(
                        read_task(&metadata_path).unwrap().task_scope_runtime_ms,
                        Some(90_000),
                        "scope runtime must be durable before placement"
                    );
                    observed_in_probe.store(true, Ordering::SeqCst);
                    Err("forced scope placement error".into())
                },
                launch,
            );
            assert!(observed.load(Ordering::SeqCst));
            assert!(result
                .as_ref()
                .unwrap_err()
                .contains("forced scope placement error"));
            result
        } else {
            launch()
        };
        assert!(
            result.is_err(),
            "{failure}: failed fallback unexpectedly spawned"
        );
        if failure == "unscoped retry" {
            assert_eq!(
                fs::read_to_string(root.path().join("calls")).unwrap(),
                "launch\n"
            );
        } else if failure == "initial spawn" {
            assert!(!root.path().join("calls").exists());
        }
        let saved = read_task(&paths.json).unwrap();
        assert!(saved.local_fallback_started);
        assert_eq!(
            saved.task_scope_runtime_ms, None,
            "{failure}: failed fallback retained a scope deadline"
        );
        assert_eq!(
            task.state.lock().unwrap().metadata.task_scope_runtime_ms,
            None
        );
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn task_scope_standalone_fallback_never_starts_systemd_run() {
    const ROOT: &str = "AFT_TEST_STANDALONE_FALLBACK_SCOPE_ROOT";
    if let Some(root) = std::env::var_os(ROOT) {
        let root = PathBuf::from(root);
        for restarted in [false, true] {
            let daemon = daemon(
                if restarted {
                    Script::AttachRefused
                } else {
                    Script::Refused
                },
                "exec-remote/v1",
            )
            .await;
            let dir = root.join(if restarted { "restored" } else { "fresh" });
            fs::create_dir(&dir).unwrap();
            let counter = dir.join("local-count");
            let command = format!("printf x >> '{}'", counter.display());
            let (original, task_id, paths) = persist_accepted_with_snapshot_scope(
                &dir,
                daemon.connection.clone(),
                &command,
                None,
                true,
                7200,
            );
            original.configure_task_scope_runtime(false, Duration::from_secs(86400));
            original
                .inner
                .task_scopes
                .set_launcher_for_test(root.join("systemd-run"));
            if restarted {
                drop(original);
                ensure_git_fixture(&dir);
                let restored = registry();
                restored.configure_task_scope_runtime(false, Duration::from_secs(86400));
                restored
                    .inner
                    .task_scopes
                    .set_launcher_for_test(root.join("systemd-run"));
                restored.replay_session(&dir, "session").unwrap();
                let done = terminal(&restored, &task_id).await;
                assert_eq!(done.exit_code, Some(0));
            } else {
                let task = original.task(&task_id).unwrap();
                let layout = resolve_task_layout(&paths.session_dir, &task_id).unwrap();
                let remote = task.state.lock().unwrap().metadata.remote.clone().unwrap();
                let (
                    plan,
                    shell_path,
                    env,
                    linux_scope,
                    memory_limit_mib,
                    linux_scope_max_runtime_secs,
                ) = crate::sandbox_spawn::restore_local_launch(
                    &layout,
                    remote.fallback_digest.as_deref().unwrap(),
                )
                .unwrap();
                assert!(linux_scope);
                assert_eq!(linux_scope_max_runtime_secs, 7200);
                let request = exec::build_request(
                    &dir,
                    &dir,
                    &dir,
                    &command,
                    BTreeMap::new(),
                    Some(30),
                    &exec::PresetParams::default(),
                );
                original
                    .start_remote_worker(
                        task,
                        Some((
                            preflight::Request::Ready(request.map_err(RemoteRequestError::Build)),
                            LocalFallback {
                                plan,
                                shell_path,
                                env,
                                linux_scope,
                                memory_limit_mib,
                                linux_scope_max_runtime_secs,
                                capture_pipeline: false,
                            },
                        )),
                        None,
                    )
                    .unwrap();
                original.start_watchdog();
                let done = terminal(&original, &task_id).await;
                assert_eq!(done.exit_code, Some(0));
            }
            assert_eq!(fs::read_to_string(counter).unwrap(), "x");
        }
        fs::write(root.join("inner-ran"), "ran").unwrap();
        assert!(!root.join("systemd-calls").exists());
        return;
    }
    let root = tempfile::tempdir().unwrap();
    crate::executable_cache::write_executable(
        &root.path().join("systemd-run"),
        b"#!/bin/sh\nprintf called >> \"${0%/*}/systemd-calls\"\nexit 97\n",
    )
    .unwrap();
    let path = std::env::join_paths(std::iter::once(root.path().to_owned()).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .unwrap();
    let out = std::process::Command::new(std::env::current_exe().unwrap()).args(["--exact", "bash_background::registry::remote::tests::scope_tests::task_scope_standalone_fallback_never_starts_systemd_run", "--nocapture"]).env(ROOT, root.path()).env("PATH", path).output().unwrap();
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read_to_string(root.path().join("inner-ran")).unwrap(),
        "ran"
    );
    assert!(!root.path().join("systemd-calls").exists());
}
