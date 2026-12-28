// Task rows, runtime bookkeeping, and caller identity tests.

#[test]
fn shared_database_install_does_not_recover_another_live_actor_call() {
    use crate::db::call_ledger::{self as ledger, Key, State};
    let dir = tempfile::tempdir().unwrap();
    let pool = Arc::new(crate::db::DbMutex::new(
        crate::db::open(&dir.path().join("aft.db")).unwrap(),
    ));
    let first = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
    first.set_db_pool(pool.clone());
    let key = Key {
        carrier: "direct".into(),
        call_key: "live".into(),
    };
    ledger::admit(&pool.lock().unwrap(), &key, "digest", None, State::Prepared).unwrap();
    let second = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
    second.set_db_pool(pool.clone());
    assert_eq!(
        ledger::get(&pool.lock().unwrap(), &key)
            .unwrap()
            .unwrap()
            .state,
        State::Prepared
    );
    first.clear_db_pool();
    first.set_db_pool(pool.clone());
    assert_eq!(
        ledger::get(&pool.lock().unwrap(), &key)
            .unwrap()
            .unwrap()
            .state,
        State::Prepared
    );
}

#[test]
fn bash_memory_estimate_is_zero_when_empty_and_nonzero_for_completion_cache() {
    let registry = BgTaskRegistry::default();
    assert_eq!(registry.estimated_memory().estimated_bytes, Some(0));
    registry
        .inner
        .completions
        .lock()
        .unwrap()
        .push_back(BgCompletion {
            ingress_missed: Default::default(),
            changed_files: None,
            task_id: "bash-memory".to_string(),
            session_id: "session-memory".to_string(),
            launching_identity: None,
            status: BgTaskStatus::Completed,
            exit_code: Some(0),
            command: "printf memory".to_string(),
            display_command: None,
            output_preview: "resident completion output".to_string(),
            bash_output_list_envelope: None,
            output_truncated: false,
            original_tokens: None,
            compressed_tokens: None,
            tokens_skipped: false,
            status_reason: None,
            remote_oom_kill: None,
            remote_result_warning: None,
            output_incomplete: false,
            live_descendants: Some(Vec::new()),
            live_descendants_omitted: 0,
            live_descendants_unavailable: None,
            live_descendants_summary: None,
        });
    let estimate = registry.estimated_memory();
    assert!(estimate.estimated_bytes.unwrap() > 0);
    assert_eq!(estimate.counts["completion_caches"], 1);
    assert_eq!(estimate.counts["sessions"], 1);
}

#[test]
fn bash_memory_terminal_payload_matches_recount_after_refill() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let (_, task) = insert_terminal_piped_task(
        &registry,
        &dir,
        QUICK_SUCCESS_COMMAND,
        "retained output\nlast line\n",
        "warning\n",
        false,
    );
    for _ in 0..2 {
        let cache = registry.ensure_terminal_output_cache(&task).unwrap();
        let expected = terminal_output_cache_estimated_bytes(&cache);
        assert_eq!(registry.estimated_memory().estimated_bytes, Some(expected));
        assert_eq!(
            registry.estimated_memory().counts["terminal_output_caches"],
            1
        );
        task.lock_state().unwrap().terminal_output_cache = None;
        assert_eq!(registry.estimated_memory().estimated_bytes, Some(0));
    }
}

#[test]
fn live_scope_stamps_skips_terminal_history_outside_watchdog() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let scope = subc_protocol::scope::ScopeStamp::new(
        subc_protocol::Principal::Reserved {
            module_id: "owner".into(),
        },
        "retained",
        1,
        subc_protocol::scope::ScopeKind::Head,
    )
    .with_owner_authorized(true);
    // Unknown descendants require a process-group sample if retained pipe
    // history is mistakenly included in scope discovery.
    for _ in 0..200 {
        let (_, task) = insert_terminal_piped_task(&registry, &dir, "true", "", "", false);
        let mut state = task.lock_state().unwrap();
        assert_eq!(state.metadata.mode, BgMode::Pipes);
        state.metadata.scope = Some(scope.clone());
        state.metadata.pgid = Some(i32::MAX);
        state.metadata.live_descendants = None;
    }
    assert_eq!(registry.task_arcs().len(), 200);
    assert!(registry.running_tasks().is_empty());
    assert!(registry.live_scope_stamps().is_empty());
    assert_eq!(
        registry
            .inner
            .process_group_sample_count
            .load(Ordering::SeqCst),
        0
    );

    // Watchdog-owned terminal candidates still need the original liveness
    // check. This also proves the counter observes a sampling attempt.
    let task = registry.task_arcs().pop().unwrap();
    registry
        .inner
        .watchdog_tasks
        .lock()
        .unwrap()
        .insert(task.task_id.clone(), task);
    let _ = registry.live_scope_stamps();
    assert_eq!(
        registry
            .inner
            .process_group_sample_count
            .load(Ordering::SeqCst),
        1
    );
}

#[test]
fn scope_census_takes_no_state_lock_for_finished_history() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    for _ in 0..200 {
        insert_terminal_piped_task(&registry, &dir, "true", "", "", false);
    }
    assert_eq!(registry.task_arcs().len(), 200);
    assert!(registry.running_tasks().is_empty());
    let locks = task_index::TASK_STATE_LOCKS.with(|locks| {
        let before = locks.get();
        assert!(registry.live_scope_stamps().is_empty());
        locks.get() - before
    });
    assert_eq!(locks, 0, "a census must not visit finished history");
}

/// Hold a real launch between publication and watchdog registration. The scope
/// must be found there, after registration, and after an early retirement.
#[cfg(unix)]
#[test]
fn scope_census_finds_an_unfinished_task_on_both_sides_of_watchdog_registration() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let _stop = KillTasksOnDrop::new(registry.clone());
    let scope = subc_protocol::scope::ScopeStamp::new(
        subc_protocol::Principal::Direct,
        "launching-scope",
        1,
        subc_protocol::scope::ScopeKind::Worker,
    );
    let unwatched = || registry.inner.tasks.lock().unwrap().unwatched().count();
    let (published, gate) = registry.pause_watchdog_registration_for_test();
    let launching = registry.clone();
    let (root, stamp) = (dir.path().to_path_buf(), scope.clone());
    let launch = std::thread::spawn(move || {
        with_scope_spawn(Some(stamp), || {
            launching.spawn(
                SpawnPlan::Unsandboxed,
                LONG_RUNNING_COMMAND,
                "session".to_string(),
                root.clone(),
                HashMap::new(),
                crate::bash_background::HardKill::After(Duration::from_secs(30)),
                None,
                root.clone(),
                10,
                true,
                false,
                Some(root),
            )
        })
        .unwrap()
    });
    let task_id = published.blocking_recv().unwrap();
    assert!(registry.running_tasks().is_empty());
    assert_eq!(unwatched(), 1);
    assert_eq!(registry.live_scope_stamps(), vec![scope.clone()]);
    drop(gate);
    assert_eq!(launch.join().unwrap(), task_id);
    assert_eq!(registry.running_tasks().len(), 1);
    assert_eq!(unwatched(), 0, "the watchdog now owns the task");
    assert_eq!(registry.live_scope_stamps(), vec![scope.clone()]);
    // An unfinished task the watchdog lets go of is still found.
    registry.retire_watchdog_task(&task_id);
    assert!(registry.running_tasks().is_empty());
    assert_eq!(registry.live_scope_stamps(), vec![scope]);
    // Once it is killed without the watchdog, the census drops it for good.
    registry.kill(&task_id, "session").unwrap();
    assert!(registry.live_scope_stamps().is_empty());
    assert_eq!(unwatched(), 0);
}

#[test]
fn scope_watch_nonterminal_publication_keeps_scope_before_process_discovery() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let scope = subc_protocol::scope::ScopeStamp::new(
        subc_protocol::Principal::Direct,
        "starting-scope",
        1,
        subc_protocol::scope::ScopeKind::Head,
    );
    let (_, task) = insert_terminal_piped_task(&registry, &dir, "true", "", "", false);
    {
        let mut state = task.lock_state().unwrap();
        state.metadata.scope = Some(scope.clone());
        state.metadata.status = BgTaskStatus::Running;
        state.metadata.pgid = None;
    }
    // The fixture published a finished task. Publish it again as the running
    // one it now models, the way a launch does before the watchdog takes it.
    task.terminal_published.store(false, Ordering::SeqCst);
    registry
        .inner
        .tasks
        .lock()
        .unwrap()
        .insert(task.task_id.clone(), Arc::clone(&task));
    assert_eq!(registry.live_scope_stamps(), vec![scope]);
    assert_eq!(
        registry
            .inner
            .process_group_sample_count
            .load(Ordering::SeqCst),
        0
    );
    task.lock_state().unwrap().metadata.status = BgTaskStatus::Completed;
    assert!(registry.live_scope_stamps().is_empty());
}

pub(super) fn scope_task_store_fixture() -> (
    tempfile::TempDir,
    BgTaskRegistry,
    Arc<crate::db::DbMutex>,
    Arc<BgTask>,
) {
    let storage = tempfile::tempdir().unwrap();
    let (registry, db, _) = registry_with_db_and_frames(storage.path());
    let layout =
        super::super::persistence::allocate_task_layout(storage.path(), "session").unwrap();
    let mut metadata = PersistedTask::starting(
        layout.paths.task_id.clone(),
        "session".into(),
        "true".into(),
        storage.path().into(),
        None,
        None,
        true,
        false,
    );
    metadata.harness = Some("opencode".into());
    metadata.lifecycle_scope = Some(super::super::store_writes::test_stamp(
        &scope_task_store_selector(),
    ));
    metadata.mark_terminal(BgTaskStatus::Completed, Some(0), None);
    metadata.completion_delivered = true;
    write_task_at(&layout, &metadata).unwrap();
    registry.dual_write_task(&layout.paths, &metadata);
    registry
        .insert_registered_task(
            metadata,
            layout.paths.clone(),
            false,
            None,
            storage.path().into(),
            None,
        )
        .unwrap();
    let task = registry.task(&layout.paths.task_id).unwrap();
    assert_eq!(super::super::store_writes::outstanding(storage.path()), 0);
    (storage, registry, db, task)
}

pub(super) fn scope_task_store_selector() -> scoped_tasks::Selector {
    super::super::store_writes::test_selector("mirror-worker")
}

fn scope_task_store_authoritative(storage: &Path) -> bool {
    super::super::store_writes::authoritative(storage, &scope_task_store_selector())
}

pub(super) fn assert_scope_task_store_gap(
    storage: &tempfile::TempDir,
    task_id: &str,
    reason: &str,
    operation: impl FnOnce(),
) {
    let (_, lines) = crate::logging::capture_log_lines(operation);
    assert!(!scope_task_store_authoritative(storage.path()));
    assert!(super::super::store_writes::authoritative(
        storage.path(),
        &super::super::store_writes::test_selector("other-worker")
    ));
    let warnings: Vec<_> = lines
        .iter()
        .filter(|line| line.starts_with("WARN") && line.contains("bash_task mirror gap:"))
        .collect();
    assert_eq!(warnings.len(), 1, "{lines:?}");
    assert!(warnings[0].contains(&format!("task_id={task_id} reason={reason}")));
    assert!(!warnings[0].contains("private command omitted"));
}

#[test]
fn scope_background_tasks_store_coalesced_writes_release_tickets() {
    let (storage, registry, db, task) = scope_task_store_fixture();
    let mut metadata = task.lock_state().unwrap().metadata.clone();
    let mut older = DeferredDbWrites::new(&registry, &task);
    older.capture(&metadata);
    assert_eq!(super::super::store_writes::outstanding(storage.path()), 1);
    let mut newer = DeferredDbWrites::new(&registry, &task);
    metadata.command = "newer snapshot".into();
    newer.capture(&metadata);
    assert_eq!(super::super::store_writes::outstanding(storage.path()), 1);
    drop(newer);
    drop(older);
    assert_eq!(super::super::store_writes::outstanding(storage.path()), 0);
    assert!(scope_task_store_authoritative(storage.path()));
    assert_eq!(
        crate::db::bash_tasks::get_bash_task(
            &db.lock().unwrap(),
            "opencode",
            "session",
            &task.task_id
        )
        .unwrap()
        .unwrap()
        .command,
        "newer snapshot"
    );
}

#[test]
fn scope_background_tasks_store_deferred_until_attach_releases_tickets() {
    let (storage, registry, db, task) = scope_task_store_fixture();
    task.lock_state().unwrap().metadata.command = "attach landed".into();
    let metadata = task.lock_state().unwrap().metadata.clone();
    registry.clear_db_pool();
    registry.dual_write_task(&task.paths, &metadata);
    registry.dual_write_task(&task.paths, &metadata);
    assert_eq!(super::super::store_writes::outstanding(storage.path()), 1);
    assert!(!scope_task_store_authoritative(storage.path()));
    assert!(super::super::store_writes::authoritative(
        storage.path(),
        &super::super::store_writes::test_selector("other-worker")
    ));
    registry.set_db_pool(db.clone());
    assert_eq!(super::super::store_writes::outstanding(storage.path()), 0);
    assert!(scope_task_store_authoritative(storage.path()));
    assert_eq!(
        crate::db::bash_tasks::get_bash_task(
            &db.lock().unwrap(),
            "opencode",
            "session",
            &task.task_id
        )
        .unwrap()
        .unwrap()
        .command,
        "attach landed"
    );
}

#[test]
fn scope_background_tasks_store_evicted_queued_task_releases_ticket_but_retains_gap() {
    let (storage, registry, db, task) = scope_task_store_fixture();
    let metadata = task.lock_state().unwrap().metadata.clone();
    registry.clear_db_pool();
    registry.dual_write_task(&task.paths, &metadata);
    assert_eq!(super::super::store_writes::outstanding(storage.path()), 1);
    registry.inner.tasks.lock().unwrap().remove(&task.task_id);
    assert_scope_task_store_gap(
        &storage,
        &task.task_id,
        "evicted_before_pool_attached",
        || {
            registry.set_db_pool(db);
        },
    );
    assert_eq!(super::super::store_writes::outstanding(storage.path()), 0);
}

#[test]
fn scope_background_tasks_store_harness_layout_counts_against_database_root() {
    let (storage, registry, db, task) = scope_task_store_fixture();
    let harness_root = storage.path().join("opencode");
    let layout =
        super::super::persistence::allocate_task_layout(&harness_root, "other-session").unwrap();
    let mut metadata = task.lock_state().unwrap().metadata.clone();
    metadata.task_id = layout.paths.task_id.clone();
    metadata.session_id = "other-session".into();
    registry.clear_db_pool();
    registry.dual_write_task(&layout.paths, &metadata);
    assert_eq!(super::super::store_writes::outstanding(storage.path()), 1);
    assert_eq!(super::super::store_writes::outstanding(&harness_root), 0);
    registry.set_db_pool(db);
    assert_eq!(super::super::store_writes::outstanding(storage.path()), 0);
    assert!(!scope_task_store_authoritative(storage.path()));
}

#[test]
fn scope_background_tasks_store_successful_retry_releases_tickets_and_clears_failure() {
    let (storage, registry, db, task) = scope_task_store_fixture();
    let mut metadata = task.lock_state().unwrap().metadata.clone();
    db.lock()
        .unwrap()
        .execute_batch("ALTER TABLE bash_tasks RENAME TO hidden_bash_tasks")
        .unwrap();
    assert_scope_task_store_gap(
        &storage,
        &task.task_id,
        "task_row_transaction_failed",
        || {
            registry.dual_write_task(&task.paths, &metadata);
            registry.dual_write_task(&task.paths, &metadata);
        },
    );
    assert_eq!(super::super::store_writes::outstanding(storage.path()), 0);
    db.lock()
        .unwrap()
        .execute_batch("ALTER TABLE hidden_bash_tasks RENAME TO bash_tasks")
        .unwrap();
    metadata.command = "retry landed".into();
    registry.dual_write_task(&task.paths, &metadata);
    assert_eq!(super::super::store_writes::outstanding(storage.path()), 0);
    assert!(scope_task_store_authoritative(storage.path()));
    assert_eq!(
        crate::db::bash_tasks::get_bash_task(
            &db.lock().unwrap(),
            "opencode",
            "session",
            &task.task_id
        )
        .unwrap()
        .unwrap()
        .command,
        "retry landed"
    );
}

/// A deferred aft.db write that reaches the database after a newer one
/// for the same task must be dropped, not replace the newer row.
#[cfg(unix)]
#[test]
fn deferred_db_write_never_replaces_a_newer_row() {
    let storage = tempfile::tempdir().unwrap();
    let (registry, db, _frames) = registry_with_db_and_frames(storage.path());
    let task_id = registry
        .spawn(
            SpawnPlan::Unsandboxed,
            LONG_RUNNING_COMMAND,
            "session".to_string(),
            storage.path().to_path_buf(),
            HashMap::new(),
            crate::bash_background::HardKill::After(Duration::from_secs(30)),
            None,
            storage.path().to_path_buf(),
            10,
            true,
            false,
            Some(storage.path().to_path_buf()),
        )
        .unwrap();
    let task = registry.task_for_session(&task_id, "session").unwrap();
    let running = task.lock_state().unwrap().metadata.clone();
    let mut completed = running.clone();
    completed.mark_terminal(BgTaskStatus::Completed, Some(0), None);

    // Capture order is running then completed; flush order is reversed.
    let mut older = DeferredDbWrites::new(&registry, &task);
    older.capture(&running);
    let mut newer = DeferredDbWrites::new(&registry, &task);
    newer.capture(&completed);
    drop(newer);
    drop(older);

    let row =
        crate::db::bash_tasks::get_bash_task(&db.lock().unwrap(), "opencode", "session", &task_id)
            .unwrap()
            .expect("bash_tasks row");
    assert_eq!(row.status, "completed");
    let _ = registry.kill(&task_id, "session");
}

/// A configured registry can write tasks while it has no aft.db handle:
/// the database opens after the bind is acknowledged and is released
/// while the root is unbound. Those skipped row writes must land when a
/// handle is installed, including for tasks that finished in the gap.
#[cfg(unix)]
#[test]
fn bash_task_rows_skipped_without_aft_db_are_written_when_it_attaches() {
    let storage = tempfile::tempdir().unwrap();
    let (registry, db, _frames) = registry_with_db_and_frames(storage.path());
    let spawn = |command: &str| {
        registry
            .spawn(
                SpawnPlan::Unsandboxed,
                command,
                "session".to_string(),
                storage.path().to_path_buf(),
                HashMap::new(),
                crate::bash_background::HardKill::After(Duration::from_secs(30)),
                None,
                storage.path().to_path_buf(),
                10,
                true,
                false,
                Some(storage.path().to_path_buf()),
            )
            .unwrap()
    };
    let row_status = |task_id: &str| {
        crate::db::bash_tasks::get_bash_task(&db.lock().unwrap(), "opencode", "session", task_id)
            .unwrap()
            .map(|row| row.status)
    };

    // Written as running while attached, then killed while detached.
    let killed = spawn(LONG_RUNNING_COMMAND);
    let attached_status = row_status(&killed).expect("row written while attached");
    assert!(
        !matches!(attached_status.as_str(), "killed" | "completed"),
        "{attached_status}"
    );
    registry.clear_db_pool();
    let _ = registry.kill(&killed, "session");
    wait_for_terminal_snapshot(
        &registry,
        &killed,
        "session",
        storage.path(),
        storage.path(),
    );
    // Started and finished entirely while detached.
    let finished = spawn(QUICK_SUCCESS_COMMAND);
    wait_for_terminal_snapshot(
        &registry,
        &finished,
        "session",
        storage.path(),
        storage.path(),
    );
    assert_eq!(row_status(&killed), Some(attached_status));
    assert_eq!(row_status(&finished), None);

    registry.set_db_pool(Arc::clone(&db));

    assert_eq!(row_status(&killed).as_deref(), Some("killed"));
    assert_eq!(row_status(&finished).as_deref(), Some("completed"));
}

/// A kill holds the task's state lock while it signals and reaps the
/// process group, which can take seconds. The health rollup reads these
/// counts while holding root-level locks that the frame loop also reads,
/// so the counts must not wait for a task's state lock.
#[test]
fn try_health_counts_does_not_wait_for_a_held_task_state_lock() {
    let registry = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
    let dir = tempfile::tempdir().unwrap();
    let task_id = registry
        .spawn(
            SpawnPlan::Unsandboxed,
            LONG_RUNNING_COMMAND,
            "session".to_string(),
            dir.path().to_path_buf(),
            HashMap::new(),
            crate::bash_background::HardKill::After(Duration::from_secs(30)),
            None,
            dir.path().to_path_buf(),
            10,
            true,
            false,
            Some(dir.path().to_path_buf()),
        )
        .unwrap();
    let task = registry.task_for_test(&task_id).expect("registered task");

    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        let _state = task.lock_state().expect("task state");
        held_tx.send(()).expect("held signal");
        let _ = release_rx.recv();
    });
    held_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("holder took the task state lock");

    // Count on another thread so a count that waits shows up as a missed
    // deadline rather than hanging the test.
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let counting_registry = registry.clone();
    let counter = std::thread::spawn(move || {
        let _ = done_tx.send(counting_registry.try_health_counts());
    });
    let counts = done_rx.recv_timeout(Duration::from_secs(30));
    release_tx.send(()).expect("release signal");
    holder.join().expect("holder thread");
    counter.join().expect("counter thread");

    let counts = counts
        .expect("try_health_counts waited for a held task state lock")
        .expect("the task map and completion queue are uncontended");
    assert_eq!(
        counts.running, 1,
        "a task whose state is held has not been observed terminal"
    );
    let _ = registry.kill(&task_id, "session");
}

#[cfg(unix)]
fn spawn_unsandboxed_for_kill_test(registry: &BgTaskRegistry, dir: &Path, command: &str) -> String {
    registry
        .spawn(
            SpawnPlan::Unsandboxed,
            command,
            "session".to_string(),
            dir.to_path_buf(),
            HashMap::new(),
            crate::bash_background::HardKill::After(Duration::from_secs(30)),
            None,
            dir.to_path_buf(),
            10,
            true,
            false,
            Some(dir.to_path_buf()),
        )
        .unwrap()
}

#[cfg(target_os = "linux")]
#[test]
fn shutdown_during_registered_spawn_does_not_abort_identity_gate() {
    let registry = BgTaskRegistry::default();
    let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    *registry.inner.before_bootstrap_release.lock().unwrap() = Some((arrived_tx, release_rx));
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().to_path_buf();
    let marker = project.join("command-ran");
    let command = format!("printf ran > '{}'", marker.display());
    let spawning = registry.clone();
    let worker =
        std::thread::spawn(move || spawn_unsandboxed_for_kill_test(&spawning, &project, &command));
    let task_id = arrived_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("task must register before the identity gate is released");
    let _cleanup = {
        struct KillTaskOnDrop(BgTaskRegistry, String);
        impl Drop for KillTaskOnDrop {
            fn drop(&mut self) {
                let _ = self.0.kill(&self.1, "session");
            }
        }
        KillTaskOnDrop(registry.clone(), task_id.clone())
    };

    // The shutdown flag also stops the watchdog. This child is already
    // registered, so spawning must write the release line rather than abort it.
    registry.inner.shutdown.store(true, Ordering::SeqCst);
    release_tx.send(()).unwrap();
    assert_eq!(worker.join().unwrap(), task_id);

    let deadline = Instant::now() + Duration::from_secs(15);
    while std::fs::read_to_string(&marker).ok().as_deref() != Some("ran") {
        assert!(
            Instant::now() < deadline,
            "the accepted command did not run after identity release"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let task = registry.task_for_test(&task_id).unwrap();
    let exit_deadline = Instant::now() + Duration::from_secs(15);
    while read_exit_marker(&task.paths).unwrap().is_none() {
        assert!(
            Instant::now() < exit_deadline,
            "accepted command did not publish its exit marker"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let snapshot = registry.kill(&task_id, "session").unwrap();
    assert_eq!(snapshot.info.status, BgTaskStatus::Completed);
}

#[cfg(unix)]
fn completions_for(registry: &BgTaskRegistry, task_id: &str) -> Vec<BgCompletion> {
    registry
        .pending_completions_for_session("session")
        .into_iter()
        .filter(|completion| completion.task_id == task_id)
        .collect()
}

pub(crate) use super::test_support::registry_with_db_and_frames;
fn task_caller(
    root: &Path,
    principal: &str,
    harness: &str,
    epoch: u32,
) -> crate::sandbox_spawn::AuthenticatedPrincipal {
    crate::sandbox_spawn::AuthenticatedPrincipal::RouteBind {
        trust: crate::sandbox_spawn::PrincipalTrust::FirstParty,
        route_channel: 7,
        route_epoch: epoch,
        project_root: root.to_path_buf(),
        harness: harness.to_string(),
        session_id: "session".to_string(),
        principal_id: Some(principal.to_string()),
    }
}

fn with_task_caller<T>(
    caller: crate::sandbox_spawn::AuthenticatedPrincipal,
    run: impl FnOnce() -> T,
) -> T {
    let _identity =
        super::super::task_identity_scope(super::super::TaskIdentity::from_principal(&caller));
    run()
}

fn assert_task_caller_isolation(principal: &str, harness: &str) {
    use crate::sandbox_spawn::with_authenticated_principal;
    let dir = tempfile::tempdir().unwrap();
    let (registry, _db, frames) = registry_with_db_and_frames(dir.path());
    let owner = task_caller(dir.path(), "reserved:thalamus-harness", "opencode", 1);
    let other = task_caller(dir.path(), principal, harness, 2);
    let (task_id, task) = with_authenticated_principal(owner.clone(), || {
        insert_terminal_piped_task(&registry, &dir, "printf ready", "ready\n", "", false)
    });
    let identity = task
        .launching_identity
        .clone()
        .expect("launch identity captured");
    assert!(registry.ensure_task_row(&task));
    let (pattern_task_id, pattern_task) = with_authenticated_principal(owner.clone(), || {
        insert_terminal_piped_task(&registry, &dir, "printf ready", "ready\n", "", false)
    });
    assert!(registry.ensure_task_row(&pattern_task));
    registry.record_live_delivery_session("session");
    with_authenticated_principal(owner.clone(), || {
        registry
            .register_watch(
                pattern_task_id,
                WatchPattern::Substring("ready".into()),
                true,
            )
            .unwrap();
    });
    let metadata = task.lock_state().unwrap().metadata.clone();
    registry.enqueue_completion_if_needed(&metadata, Some(&task.paths), true);
    let notices = frames.lock().unwrap();
    assert!(notices.iter().any(|frame| matches!(frame, PushFrame::BashCompleted(frame) if frame.launching_identity.as_ref() == Some(&identity))));
    assert!(notices.iter().any(|frame| matches!(frame, PushFrame::BashPatternMatch(frame) if frame.launching_identity.as_ref() == Some(&identity))));
    drop(notices);
    assert!(registry
        .pending_pattern_matches_for_session("session")
        .is_empty());
    assert!(!registry
        .pending_pattern_matches_for_identity(&identity)
        .is_empty());
    let other_identity = super::super::TaskIdentity::from_principal(&other).unwrap();
    assert!(registry
        .pending_pattern_matches_for_identity(&other_identity)
        .is_empty());
    assert!(registry
        .drain_completions_for_session(Some("session"))
        .is_empty());
    with_authenticated_principal(owner.clone(), || {
        assert!(
            !registry
                .pending_pattern_matches_for_session("session")
                .is_empty(),
            "owner has a durable match before foreign calls"
        );
    });
    with_task_caller(other.clone(), || {
        assert_eq!(
            registry.write_pty(&task_id, "session", b"input"),
            Err("task_not_found".to_string())
        );
        assert!(registry
            .unadopted_task_message(&task_id, "session", dir.path())
            .is_none());
        assert!(registry
            .drain_completions_for_session(Some("session"))
            .is_empty());
        assert!(registry
            .pending_pattern_matches_for_session("session")
            .is_empty());
        assert!(registry
            .ack_completions_for_session(Some("session"), std::slice::from_ref(&task_id))
            .is_empty());
        assert!(registry
            .observed_status(&task_id, "session", 1024)
            .is_none());
        assert!(registry
            .observation_status(&task_id, "session", Some(dir.path()), dir.path(), 1024)
            .is_none());
        assert!(registry
            .terminal_status_from_disk(&task_id, "session", Some(dir.path()), dir.path())
            .is_none());
        assert!(registry
            .status_relaxed(
                &task_id,
                "session",
                dir.path(),
                dir.path(),
                1024,
                true,
                Duration::ZERO
            )
            .is_none());
        assert!(matches!(
            registry.kill_typed(&task_id, "session"),
            Err(RegistryError::TaskNotFound(_))
        ));
        assert!(registry
            .register_watch(
                task_id.clone(),
                WatchPattern::Substring("ready".into()),
                true
            )
            .is_err());
    });
    assert!(!task.lock_state().unwrap().metadata.completion_delivered);

    with_authenticated_principal(owner.clone(), || {
        let matches = registry.pending_pattern_matches_for_session("session");
        assert!(!matches.is_empty());
        let matched = matches
            .iter()
            .find(|frame| frame.match_text == "ready")
            .unwrap();
        with_task_caller(other.clone(), || {
            assert!(registry
                .ack_pattern_match_for_session(
                    "session",
                    &matched.task_id,
                    &matched.watch_id,
                    matched.match_offset
                )
                .unwrap()
                .is_none());
        });
        assert!(!registry
            .pending_pattern_matches_for_session("session")
            .is_empty());
    });

    // Enumeration must use the same identity gate even for a live record.
    {
        let mut state = task.lock_state().unwrap();
        state.metadata.status = BgTaskStatus::Running;
        state.metadata.cancelled_call_unannounced = true;
        write_task(&task.paths.json, &state.metadata).unwrap();
    }
    registry.emit_bash_long_running(
        &task,
        BashLongRunningFrame::new(&task_id, "session", "printf ready", 100),
    );
    assert!(frames.lock().unwrap().iter().any(|frame| matches!(frame, PushFrame::BashLongRunning(frame) if frame.launching_identity.as_ref() == Some(&identity))));
    registry.index_cancelled_call_here("session", &task_id);
    assert!(registry.take_cancelled_call_notices("session").is_empty());
    with_task_caller(other.clone(), || {
        assert!(registry.take_cancelled_call_notices("session").is_empty());
        assert!(registry
            .owned_running_task_ids(dir.path(), dir.path(), "session", None)
            .unwrap()
            .0
            .is_empty());
    });
    with_authenticated_principal(owner, || {
        assert_eq!(registry.take_cancelled_call_notices("session").len(), 1);
        assert_eq!(
            registry
                .owned_running_task_ids(dir.path(), dir.path(), "session", None)
                .unwrap()
                .0,
            vec![task_id.clone()]
        );
    });
    {
        let mut state = task.lock_state().unwrap();
        state
            .metadata
            .mark_terminal(BgTaskStatus::Completed, Some(0), None);
        write_task(&task.paths.json, &state.metadata).unwrap();
    }
    let reconnect = task_caller(dir.path(), "reserved:thalamus-harness", "opencode", 99);
    with_authenticated_principal(reconnect.clone(), || {
        assert_eq!(
            registry
                .drain_completions_for_session(Some("session"))
                .len(),
            1
        );
        assert!(registry
            .observed_status(&task_id, "session", 1024)
            .is_some());
        assert_eq!(
            registry.ack_completions_for_session(Some("session"), std::slice::from_ref(&task_id)),
            vec![task_id.clone()]
        );
    });
    assert!(read_task(&task.paths.json).unwrap().completion_delivered);
    registry.inner.tasks.lock().unwrap().remove(&task_id);
    delete_task_bundle(&task.paths).unwrap();
    with_task_caller(other, || {
        assert!(registry
            .terminal_db_status_for_session("session", &task_id, dir.path())
            .is_none());
    });
    with_authenticated_principal(reconnect, || {
        assert!(registry
            .terminal_db_status_for_session("session", &task_id, dir.path())
            .is_some());
    });
}

#[test]
fn task_launch_identity_isolates_principals() {
    assert_task_caller_isolation("direct", "opencode");
}

#[test]
fn task_launch_identity_isolates_harnesses() {
    assert_task_caller_isolation("reserved:thalamus-harness", "pi");
}

#[test]
fn task_launch_identity_survives_restart_and_legacy_records_remain_session_scoped() {
    use crate::sandbox_spawn::with_authenticated_principal;
    let dir = tempfile::tempdir().unwrap();
    let (registry, _db, _frames) = registry_with_db_and_frames(dir.path());
    let owner = task_caller(dir.path(), "reserved:thalamus-harness", "opencode", 1);
    let (task_id, task) = with_authenticated_principal(owner.clone(), || {
        insert_terminal_piped_task(&registry, &dir, "true", "done\n", "", false)
    });
    let persisted = read_task(&task.paths.json).unwrap();
    let recorded_identity = persisted.launching_identity.clone();
    assert!(recorded_identity.is_some());
    let (restarted, _db2, frames) = registry_with_db_and_frames(dir.path());
    restarted
        .insert_rehydrated_task(persisted.clone(), task.paths.clone(), true)
        .unwrap();
    restarted.clear_live_delivery_sessions();
    restarted.enqueue_completion_if_needed(&persisted, Some(&task.paths), true);
    assert!(frames.lock().unwrap().iter().any(|frame| matches!(frame, PushFrame::BashCompleted(frame) if frame.launching_identity == recorded_identity)));
    let other = task_caller(dir.path(), "direct", "opencode", 2);
    with_task_caller(other.clone(), || {
        assert!(restarted
            .drain_completions_for_session(Some("session"))
            .is_empty());
        assert!(restarted
            .ack_completions_for_session(Some("session"), std::slice::from_ref(&task_id))
            .is_empty());
        assert!(restarted
            .observed_status(&task_id, "session", 1024)
            .is_none());
    });
    with_authenticated_principal(owner, || {
        assert_eq!(
            restarted
                .drain_completions_for_session(Some("session"))
                .len(),
            1
        );
        assert!(restarted
            .observed_status(&task_id, "session", 1024)
            .is_some());
    });

    let mut legacy = serde_json::to_value(&persisted).unwrap();
    legacy.as_object_mut().unwrap().remove("launching_identity");
    fs::write(&task.paths.json, serde_json::to_vec(&legacy).unwrap()).unwrap();
    let legacy = read_task(&task.paths.json).unwrap();
    assert!(legacy.launching_identity.is_none());
    let (upgraded, _db3, _frames) = registry_with_db_and_frames(dir.path());
    upgraded
        .insert_rehydrated_task(legacy.clone(), task.paths.clone(), true)
        .unwrap();
    upgraded.enqueue_completion_if_needed(&legacy, Some(&task.paths), false);
    with_authenticated_principal(task_caller(dir.path(), "direct", "pi", 3), || {
        assert_eq!(
            upgraded
                .drain_completions_for_session(Some("session"))
                .len(),
            1
        );
        assert!(upgraded
            .observed_status(&task_id, "session", 1024)
            .is_some());
    });
    with_task_caller(other, || {
        assert_eq!(
            upgraded
                .drain_completions_for_session(Some("session"))
                .len(),
            1
        );
        assert!(upgraded
            .observed_status(&task_id, "session", 1024)
            .is_some());
        assert_eq!(
            upgraded.ack_completions_for_session(Some("session"), std::slice::from_ref(&task_id)),
            vec![task_id]
        );
    });
}

#[cfg(unix)]
fn task_row_exists(
    db: &Arc<crate::db::DbMutex>,
    harness: &str,
    session: &str,
    task_id: &str,
) -> bool {
    let conn = db.lock().unwrap();
    crate::db::bash_tasks::get_bash_task(&conn, harness, session, task_id)
        .unwrap()
        .is_some()
}

#[cfg(unix)]
fn watch_row_exists(
    db: &Arc<crate::db::DbMutex>,
    harness: &str,
    session: &str,
    task_id: &str,
    watch_id: &str,
) -> bool {
    let conn = db.lock().unwrap();
    crate::db::bash_watches::get_bash_pattern_watch(&conn, harness, session, task_id, watch_id)
        .unwrap()
        .is_some()
}

/// One project root is shared by routes from several harnesses, and each
/// configure replaces the registry's harness. A task keeps the harness of
/// the route that started it, so its watch rows and its erased-row check
/// must use that harness, not whichever harness configured the root last.
#[cfg(unix)]
#[test]
fn watch_rows_and_erased_check_use_the_harness_that_spawned_the_task() {
    let storage = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let (registry, db, _frames) = registry_with_db_and_frames(storage.path());
    let session = "ses-harness-switch";
    let task_id = spawn_long_running_task(&registry, session, storage.path(), project.path());
    assert!(task_row_exists(&db, "opencode", session, &task_id));

    // A route from a second harness configures the same root.
    registry.set_harness(Harness::Runner);
    let watch_id = registry
        .register_watch(
            task_id.clone(),
            WatchPattern::Substring("NEVER".into()),
            true,
        )
        .unwrap();

    assert!(
        watch_row_exists(&db, "opencode", session, &task_id, &watch_id),
        "the watch row must be keyed under the task's own harness"
    );
    assert!(
        !registry.has_erased_watch_reference(&task_id),
        "a running task was reported erased"
    );
    assert_eq!(registry.active_watch_count(&task_id), 1);
    registry
        .kill_with_status(&task_id, session, BgTaskStatus::Killed)
        .unwrap();
    registry.detach();
}

/// A task spawned before the registry had its aft.db handle has no row.
/// Installing the handle writes rows for running tasks, and arming a
/// watch writes a still-missing row first, so the watch row's foreign key
/// holds and the task is not reported erased.
#[cfg(unix)]
#[test]
fn watch_on_task_spawned_before_db_attach_writes_the_missing_task_row() {
    let storage = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
    registry.set_harness(Harness::Opencode);
    let session = "ses-late-db";
    let task_id = spawn_long_running_task(&registry, session, storage.path(), project.path());

    let db = Arc::new(crate::db::DbMutex::new(
        crate::db::open(&storage.path().join("aft.db")).expect("open test DB"),
    ));
    registry.set_db_pool(Arc::clone(&db));
    assert!(
        task_row_exists(&db, "opencode", session, &task_id),
        "installing the aft.db handle must write rows for running tasks"
    );
    {
        let conn = db.lock().unwrap();
        crate::db::bash_tasks::delete_bash_task(&conn, "opencode", session, &task_id).unwrap();
    }

    let watch_id = registry
        .register_watch(
            task_id.clone(),
            WatchPattern::Substring("NEVER".into()),
            true,
        )
        .unwrap();

    assert!(
        task_row_exists(&db, "opencode", session, &task_id),
        "arming a watch must write the task's missing row"
    );
    assert!(watch_row_exists(
        &db, "opencode", session, &task_id, &watch_id
    ));
    assert!(
        !registry.has_erased_watch_reference(&task_id),
        "a running task was reported erased"
    );
    registry
        .kill_with_status(&task_id, session, BgTaskStatus::Killed)
        .unwrap();
    registry.detach();
}

/// A row deleted under a running, watched task is written again from the
/// in-memory task, together with its watch rows; the task stays running
/// and its watch stays armed.
#[cfg(unix)]
#[test]
fn erased_row_under_a_running_task_is_rewritten_not_tombstoned() {
    let storage = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let (registry, db, frames) = registry_with_db_and_frames(storage.path());
    let session = "ses-erased-live";
    let task_id = spawn_long_running_task(&registry, session, storage.path(), project.path());
    let watch_id = registry
        .register_watch(
            task_id.clone(),
            WatchPattern::Substring("NEVER".into()),
            true,
        )
        .unwrap();
    {
        let conn = db.lock().unwrap();
        assert_eq!(
            crate::db::bash_tasks::delete_bash_task(&conn, "opencode", session, &task_id).unwrap(),
            1
        );
    }

    assert!(
        !registry.has_erased_watch_reference(&task_id),
        "a running task was reported erased"
    );
    assert!(task_row_exists(&db, "opencode", session, &task_id));
    assert!(watch_row_exists(
        &db, "opencode", session, &task_id, &watch_id
    ));
    assert_eq!(registry.active_watch_count(&task_id), 1);
    assert!(
        frames.lock().unwrap().iter().all(|frame| !matches!(
            frame,
            PushFrame::BashPatternMatch(frame) if frame.task_id == task_id
        )),
        "no watch frame may fire for a running task whose row was rewritten"
    );
    let snapshot = registry
        .status(&task_id, session, None, None, 0)
        .expect("running task stays addressable");
    assert_eq!(snapshot.info.status, BgTaskStatus::Running);
    registry
        .kill_with_status(&task_id, session, BgTaskStatus::Killed)
        .unwrap();
    registry.detach();
}

/// With no process left and no row, a watched task is still reported
/// erased: that is the one case where the tombstone is true.
#[cfg(unix)]
#[test]
fn erased_row_under_an_ended_task_still_tombstones_its_watch() {
    let storage = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let (registry, db, _frames) = registry_with_db_and_frames(storage.path());
    let session = "ses-erased-ended";
    let task_id = spawn_long_running_task(&registry, session, storage.path(), project.path());
    registry
        .inner
        .shutdown
        .store(true, std::sync::atomic::Ordering::SeqCst);
    registry
        .kill_with_status(&task_id, session, BgTaskStatus::Killed)
        .unwrap();
    // Killing a task retires its watches, so arm one on the ended task
    // directly: the state a watch is left in when its task ends while
    // the row is gone.
    registry
        .inner
        .watch_registry
        .lock()
        .unwrap()
        .register(
            task_id.clone(),
            WatchPattern::Substring("NEVER".into()),
            false,
        )
        .unwrap();
    {
        let conn = db.lock().unwrap();
        crate::db::bash_tasks::delete_bash_task(&conn, "opencode", session, &task_id).unwrap();
    }

    assert!(registry.has_erased_watch_reference(&task_id));
    assert!(!task_row_exists(&db, "opencode", session, &task_id));
    registry.detach();
}

#[cfg(unix)]
fn mark_watches_pending(db: &Arc<crate::db::DbMutex>, task_id: &str) {
    db.lock()
        .unwrap()
        .execute(
            "UPDATE bash_pattern_watches
                 SET pending_match = 1, match_text = 'hit', match_offset = 0
                 WHERE task_id = ?1",
            [task_id],
        )
        .unwrap();
}

/// Root-wide wake bookkeeping must count pending watch matches of every
/// harness that has run tasks on the root, not only of the harness that
/// configured it last.
#[cfg(unix)]
#[test]
fn pending_wake_keys_and_counts_cover_every_harness_on_the_root() {
    let storage = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let (registry, db, _frames) = registry_with_db_and_frames(storage.path());
    let opencode_task =
        spawn_long_running_task(&registry, "ses-oc", storage.path(), project.path());
    let opencode_watch = registry
        .register_watch(
            opencode_task.clone(),
            WatchPattern::Substring("NEVER".into()),
            true,
        )
        .unwrap();
    registry.set_harness(Harness::Runner);
    let runner_task =
        spawn_long_running_task(&registry, "ses-runner", storage.path(), project.path());
    let runner_watch = registry
        .register_watch(
            runner_task.clone(),
            WatchPattern::Substring("NEVER".into()),
            true,
        )
        .unwrap();
    assert!(task_row_exists(&db, "runner", "ses-runner", &runner_task));
    mark_watches_pending(&db, &opencode_task);
    mark_watches_pending(&db, &runner_task);

    let keys = registry.unacked_wake_keys();
    for (session, task_id, watch_id) in [
        ("ses-oc", &opencode_task, &opencode_watch),
        ("ses-runner", &runner_task, &runner_watch),
    ] {
        assert!(
            keys.contains(&format!("match\0{session}\0{task_id}\0{watch_id}")),
            "pending match of {session} missing from wake keys: {keys:?}"
        );
    }
    assert_eq!(registry.unacked_wake_count_for_session(None), 2);
    for (task_id, session) in [(&opencode_task, "ses-oc"), (&runner_task, "ses-runner")] {
        registry
            .kill_with_status(task_id, session, BgTaskStatus::Killed)
            .unwrap();
    }
    registry.detach();
}

/// The persisted-task GC and replay refuse to quarantine a layout whose
/// task has a live recorded process. That check must find the row under
/// whichever harness started the task.
#[cfg(unix)]
#[test]
fn recorded_live_process_lookup_covers_every_harness() {
    let storage = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let (registry, _db, _frames) = registry_with_db_and_frames(storage.path());
    let task_id = spawn_long_running_task(&registry, "ses-oc", storage.path(), project.path());
    registry.set_harness(Harness::Runner);

    assert!(registry.db_has_live_process_for_task(&task_id));
    assert!(registry
        .db_live_process_task_ids(std::slice::from_ref(&task_id))
        .contains(&task_id));
    registry
        .kill_with_status(&task_id, "ses-oc", BgTaskStatus::Killed)
        .unwrap();
    registry.detach();
}

/// An orphaned watch row (its task row is gone and its session has no
/// route here) is retired whichever harness it was written under.
#[cfg(unix)]
#[test]
fn orphaned_watch_retirement_covers_every_harness() {
    let storage = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let (registry, db, _frames) = registry_with_db_and_frames(storage.path());
    // Another root's registry owns the task, so this one holds no copy.
    let owner = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
    owner.set_harness(Harness::Opencode);
    owner.set_db_pool(Arc::clone(&db));
    let task_id = spawn_long_running_task(&owner, "ses-owner", storage.path(), project.path());
    let watch_id = owner
        .register_watch(
            task_id.clone(),
            WatchPattern::Substring("NEVER".into()),
            true,
        )
        .unwrap();
    owner
        .inner
        .shutdown
        .store(true, std::sync::atomic::Ordering::SeqCst);
    {
        let conn = db.lock().unwrap();
        conn.pragma_update(None, "foreign_keys", "OFF").unwrap();
        crate::db::bash_tasks::delete_bash_task(&conn, "opencode", "ses-owner", &task_id).unwrap();
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
    }
    assert!(watch_row_exists(
        &db,
        "opencode",
        "ses-owner",
        &task_id,
        &watch_id
    ));

    registry.set_harness(Harness::Runner);
    registry
        .retire_orphaned_watch_tombstones("ses-binding")
        .unwrap();

    assert!(
        !watch_row_exists(&db, "opencode", "ses-owner", &task_id, &watch_id),
        "the orphaned opencode watch row survived retirement"
    );
    owner
        .kill_with_status(&task_id, "ses-owner", BgTaskStatus::Killed)
        .unwrap();
    owner.detach();
    registry.detach();
}

/// The per-session harness map forgets a session once the registry no
/// longer holds any of its tasks.
#[cfg(unix)]
#[test]
fn session_harness_map_forgets_sessions_whose_tasks_are_removed() {
    let storage = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
    registry.set_harness(Harness::Opencode);
    let spawn_undelivered = |session: &str| {
        registry
            .spawn(
                SpawnPlan::Unsandboxed,
                "sleep 30",
                session.to_string(),
                project.path().to_path_buf(),
                HashMap::new(),
                crate::bash_background::HardKill::After(Duration::from_secs(60)),
                None,
                storage.path().to_path_buf(),
                10,
                false,
                false,
                Some(project.path().to_path_buf()),
            )
            .unwrap()
    };
    let finished = spawn_undelivered("ses-finished");
    let running = spawn_undelivered("ses-running");
    let sessions = |registry: &BgTaskRegistry| {
        let mut sessions = registry
            .inner
            .session_harnesses
            .lock()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        sessions.sort();
        sessions
    };
    assert_eq!(sessions(&registry), ["ses-finished", "ses-running"]);

    registry
        .kill_with_status(&finished, "ses-finished", BgTaskStatus::Killed)
        .unwrap();
    registry.cleanup_finished(Duration::ZERO);
    assert!(
        registry.task(&finished).is_none(),
        "finished task was not removed"
    );
    assert_eq!(sessions(&registry), ["ses-running"]);

    registry
        .kill_with_status(&running, "ses-running", BgTaskStatus::Killed)
        .unwrap();
    registry.detach();
    assert!(sessions(&registry).is_empty());
}

#[cfg(unix)]
fn files_containing(root: &Path, needle: &[u8]) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if fs::read(&path)
                .is_ok_and(|bytes| bytes.windows(needle.len()).any(|window| window == needle))
            {
                found.push(path);
            }
        }
    }
    found
}

/// A gh shim ticket stops redeeming once its task ends, and no task file
/// or aft.db row ever holds it.
#[cfg(unix)]
#[test]
fn gh_shim_ticket_is_revoked_at_task_end_and_never_persisted() {
    let storage = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let (registry, db, _frames) = registry_with_db_and_frames(storage.path());
    let session = "ses-ticket-lifecycle";
    let pending = crate::gh_shim_ticket::PendingTicket::issue(session, "/project");
    let ticket = pending.value().unwrap().to_string();
    let env = HashMap::from([(
        crate::gh_shim_paths::GH_SHIM_TICKET_ENV.to_string(),
        ticket.clone(),
    )]);
    let seen = project.path().join("seen-ticket");
    let command = format!(
        "printf %s \"$AFT_GH_SHIM_TICKET\" > '{}'; sleep 1",
        seen.display()
    );
    let task_id = registry
        .spawn(
            SpawnPlan::Unsandboxed,
            &command,
            session.to_string(),
            project.path().to_path_buf(),
            env,
            crate::bash_background::HardKill::After(Duration::from_secs(30)),
            None,
            storage.path().to_path_buf(),
            10,
            true,
            false,
            Some(project.path().to_path_buf()),
        )
        .unwrap();
    pending.bind_task(&task_id);
    assert_eq!(
        crate::gh_shim_ticket::redeem(&ticket),
        Some(crate::gh_shim_ticket::Redeemed::without_scope_for_test(
            session.to_string(),
            task_id.clone(),
            "/project".to_string(),
        )),
        "a running task's ticket redeems to its own session"
    );

    wait_for_terminal_snapshot(&registry, &task_id, session, project.path(), storage.path());
    assert_eq!(
        crate::gh_shim_ticket::redeem(&ticket),
        None,
        "an ended task's ticket must not redeem"
    );
    assert_eq!(crate::gh_shim_ticket::live_count_for_task(&task_id), 0);
    assert_eq!(
        fs::read_to_string(&seen).unwrap(),
        ticket,
        "the child receives its ticket in the environment"
    );

    let row =
        crate::db::bash_tasks::get_bash_task(&db.lock().unwrap(), "opencode", session, &task_id)
            .unwrap()
            .expect("task row written");
    assert!(!format!("{row:?}").contains(&ticket));
    let leaks = files_containing(storage.path(), ticket.as_bytes());
    assert!(leaks.is_empty(), "ticket persisted in {leaks:?}");
}

pub(super) fn pattern_match_frames(frames: &Mutex<Vec<PushFrame>>) -> Vec<BashPatternMatchFrame> {
    frames
        .lock()
        .unwrap()
        .iter()
        .filter_map(|frame| match frame {
            PushFrame::BashPatternMatch(frame) => Some(frame.clone()),
            _ => None,
        })
        .collect()
}

/// How often a task's record file was written and how many rows its database
/// connection has changed so far.
#[cfg(unix)]
pub(super) fn saves_so_far(db: &Arc<crate::db::DbMutex>, task: &BgTask) -> (usize, u64) {
    (
        super::super::persistence::record_writes::get(&task.task_id),
        db.lock().unwrap().total_changes(),
    )
}

/// A finished command that left a process running (`server &`) is checked at
/// every scope census. The first check and every change are saved; a check
/// that finds the same process again writes neither the file nor the row.
#[cfg(unix)]
#[test]
fn a_census_saves_a_survivor_once_and_again_when_it_is_gone() {
    use std::os::unix::process::CommandExt as _;
    let (_storage, registry, db, task) = scope_task_store_fixture();
    let mut survivor = std::process::Command::new("sleep")
        .arg("120")
        .process_group(0)
        .spawn()
        .unwrap();
    {
        let mut state = task.lock_state().unwrap();
        state.metadata.pgid = Some(survivor.id() as i32);
        state.descendant_sample_pending = true;
    }
    let watched = Arc::clone(&task);
    registry
        .inner
        .watchdog_tasks
        .lock()
        .unwrap()
        .insert(task.task_id.clone(), watched);
    let saved_members = || {
        read_task(&task.paths.json)
            .unwrap()
            .live_descendants
            .map(|members| members.len())
    };

    let before = saves_so_far(&db, &task);
    assert_eq!(registry.live_scope_stamps().len(), 1);
    let first = saves_so_far(&db, &task);
    assert_eq!(first.0 - before.0, 1, "the first check is saved");
    assert!(first.1 > before.1);
    assert_eq!(saved_members(), Some(1));

    // A reader may wait for a check whose result turns out to be unchanged.
    task.lock_state().unwrap().descendant_sample_pending = true;
    for _ in 0..3 {
        assert_eq!(registry.live_scope_stamps().len(), 1);
    }
    assert_eq!(
        registry
            .inner
            .process_group_sample_count
            .load(Ordering::SeqCst),
        4,
        "every census still looks at the process group"
    );
    assert_eq!(
        saves_so_far(&db, &task),
        first,
        "an unchanged check must not write the record or its row"
    );
    assert!(!task.lock_state().unwrap().descendant_sample_pending);

    survivor.kill().unwrap();
    survivor.wait().unwrap();
    assert!(registry.live_scope_stamps().is_empty());
    assert_eq!(saves_so_far(&db, &task).0 - first.0, 1);
    assert_eq!(saved_members(), Some(0));
}

/// The first check is saved even when it finds nobody, and a check whose
/// write failed is still owed: the next one writes it although it finds
/// nothing new.
#[cfg(unix)]
#[test]
fn a_check_whose_write_failed_is_written_by_the_next_unchanged_one() {
    use super::super::persistence::{with_task_io_fault, TaskIoFault};
    let (_storage, registry, db, task) = scope_task_store_fixture();
    task.lock_state().unwrap().metadata.pgid = Some(i32::MAX);
    let saved = || read_task(&task.paths.json).unwrap().live_descendants;

    with_task_io_fault(TaskIoFault::TerminalEnospc, || {
        registry.sample_task_process_group(&task).unwrap();
    });
    assert_eq!(
        task.lock_state().unwrap().metadata.live_descendants,
        Some(Vec::new())
    );
    assert_eq!(saved(), None, "the write failed");

    registry.sample_task_process_group(&task).unwrap();
    assert_eq!(saved(), Some(Vec::new()), "the empty result is saved");
    let settled = saves_so_far(&db, &task);
    registry.sample_task_process_group(&task).unwrap();
    assert_eq!(saves_so_far(&db, &task), settled);
}
