use super::super::store_writes::{self, Ticket};
use super::tests::{
    assert_scope_task_store_gap, scope_task_store_fixture, scope_task_store_selector,
};
use super::*;

#[test]
fn mirroring_completion_revokes_the_exact_ticket_left_by_a_previous_daemon() {
    let (_storage, registry, db, task) = scope_task_store_fixture();
    let metadata = task.lock_state().unwrap().metadata.clone();
    let harness = metadata.harness.as_deref().unwrap();
    {
        let conn = db.lock().unwrap();
        for (incarnation, owner) in [("ended", metadata.session_id.as_str()), ("other", "other")] {
            conn.execute(
                "INSERT INTO gh_speech_authorities(incarnation, minting_run, harness, session_id, task_id, record_json, record_digest, phase)
                 VALUES (?1, 'previous-daemon', ?2, ?3, ?4, '{}', zeroblob(32), 'active')",
                rusqlite::params![incarnation, harness, owner, metadata.task_id],
            ).unwrap();
        }
    }

    registry.dual_write_task(&task.paths, &metadata);

    let conn = db.lock().unwrap();
    let row = |id: &str| {
        conn.query_row(
        "SELECT phase, EXISTS(SELECT 1 FROM gh_speech_task_revocations r WHERE r.incarnation = a.incarnation)
         FROM gh_speech_authorities a WHERE a.incarnation = ?1",
        [id],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?)),
    ).unwrap()
    };
    assert_eq!(row("ended"), ("revoked".into(), true));
    assert_eq!(row("other"), ("active".into(), false));
}

#[test]
fn scope_background_tasks_store_no_ticket_for_unconfigured_registry_even_with_task_harness() {
    let (storage, _, _, task) = scope_task_store_fixture();
    let metadata = task.lock_state().unwrap().metadata.clone();
    assert_eq!(metadata.harness.as_deref(), Some("opencode"));
    let registry = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
    assert!(registry.task_row_ticket(&task.paths, &metadata).is_none());
    let (_, lines) = crate::logging::capture_log_lines(|| {
        registry.dual_write_task(&task.paths, &metadata);
    });
    assert!(lines.is_empty(), "{lines:?}");
    assert_eq!(store_writes::outstanding(storage.path()), 0);
    assert!(store_writes::authoritative(
        storage.path(),
        &scope_task_store_selector()
    ));
}

#[test]
fn scope_background_tasks_store_writer_early_exit_paths_are_scoped_and_warn_once() {
    for reason in [
        "db_harness_not_configured",
        "db_pool_detached_without_fallback_harness",
        "db_pool_lock_poisoned",
        "db_connection_mutex_poisoned",
        "awaiting_pool_mutex_poisoned",
    ] {
        let (storage, registry, db, task) = scope_task_store_fixture();
        let mut metadata = task.lock_state().unwrap().metadata.clone();
        metadata.command = "private command omitted".into();
        if reason == "db_harness_not_configured" {
            *registry.inner.db_harness.write().unwrap() = None;
            metadata.harness = None;
        }
        let tickets = [(); 2].map(|()| registry.task_row_ticket(&task.paths, &metadata));
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match reason {
            "db_pool_detached_without_fallback_harness" => {
                *registry.inner.db_harness.write().unwrap() = None;
                registry.clear_db_pool();
            }
            "db_pool_lock_poisoned" => {
                let _slot = registry.inner.db_pool.write().unwrap();
                panic!("poison the pool lock");
            }
            "db_connection_mutex_poisoned" => {
                let _conn = db.lock().unwrap();
                panic!("poison the connection lock");
            }
            "awaiting_pool_mutex_poisoned" => {
                registry.clear_db_pool();
                let _awaiting = registry.inner.db_writes_awaiting_pool.lock().unwrap();
                panic!("poison the queue lock");
            }
            _ => {}
        }));
        assert_scope_task_store_gap(&storage, &task.task_id, reason, || {
            for ticket in tickets {
                registry.dual_write_task_tracked(&task.paths, &metadata, ticket);
            }
        });
        assert_eq!(store_writes::outstanding(storage.path()), 0, "{reason}");
    }
}

#[cfg(unix)]
#[test]
fn scope_background_tasks_store_unencodable_row_is_a_scoped_gap() {
    use std::os::unix::ffi::OsStringExt;

    let (storage, registry, _, task) = scope_task_store_fixture();
    let mut metadata = task.lock_state().unwrap().metadata.clone();
    metadata.workdir = PathBuf::from(OsString::from_vec(vec![0xff]));
    assert_scope_task_store_gap(&storage, &task.task_id, "task_row_encoding_failed", || {
        registry.dual_write_task(&task.paths, &metadata);
        registry.dual_write_task(&task.paths, &metadata);
    });
    assert_eq!(store_writes::outstanding(storage.path()), 0);
}

#[test]
fn scope_background_tasks_store_registry_drop_releases_queued_ticket_and_warns_once() {
    let (storage, registry, _, task) = scope_task_store_fixture();
    let metadata = task.lock_state().unwrap().metadata.clone();
    registry.clear_db_pool();
    registry.dual_write_task(&task.paths, &metadata);
    registry.dual_write_task(&task.paths, &metadata);
    assert_eq!(store_writes::outstanding(storage.path()), 1);
    assert_scope_task_store_gap(
        &storage,
        &task.task_id,
        "registry_dropped_before_pool_attach",
        || drop(registry),
    );
    assert_eq!(store_writes::outstanding(storage.path()), 0);
}

#[test]
fn scope_background_tasks_store_queue_pruning_preserves_only_evicted_tasks_gaps() {
    let (storage, registry, db, held) = scope_task_store_fixture();
    let evicted = store_writes::test_selector("evicted");
    let stamp = store_writes::test_stamp(&evicted);
    registry.clear_db_pool();
    for index in 0..1024 {
        let id = format!("evicted-{index}");
        registry
            .queue_task_row_until_db_attaches(&id, Ticket::new(storage.path(), &id, Some(&stamp)));
    }
    let metadata = held.lock_state().unwrap().metadata.clone();
    let (_, lines) = crate::logging::capture_log_lines(|| {
        registry.dual_write_task(&held.paths, &metadata);
    });
    assert_eq!(lines.len(), 1024);
    let lines: HashSet<_> = lines.iter().map(String::as_str).collect();
    for index in 0..1024 {
        let line = format!("WARN bash_task mirror gap: task_id=evicted-{index} reason=evicted_while_awaiting_pool failure_limit_exceeded=false");
        assert!(
            lines.contains(line.as_str()),
            "missing warning for evicted-{index}"
        );
    }
    registry.set_db_pool(db);
    assert_eq!(store_writes::outstanding(storage.path()), 0);
    assert!(store_writes::authoritative(
        storage.path(),
        &scope_task_store_selector()
    ));
    assert!(!store_writes::authoritative(storage.path(), &evicted));
}

#[test]
fn scope_background_tasks_store_registry_drop_releases_pending_watch_ack() {
    let (storage, registry, _, task) = scope_task_store_fixture();
    let mut state = task.lock_state().unwrap();
    state.metadata.completion_delivered = false;
    let layout = resolve_task_layout(&task.paths.session_dir, &task.task_id).unwrap();
    write_task_at(&layout, &state.metadata).unwrap();
    drop(state);

    // Keep the acknowledgement queued so destruction, not the watchdog,
    // decides its fate.
    registry
        .inner
        .watchdog_started
        .store(true, Ordering::SeqCst);
    registry.ack_terminal_watch_reply(&task.task_id, &task.session_id);
    assert_eq!(store_writes::outstanding(storage.path()), 1);
    assert_scope_task_store_gap(
        &storage,
        &task.task_id,
        "registry_dropped_with_pending_watch_ack",
        || drop(registry),
    );
    assert_eq!(store_writes::outstanding(storage.path()), 0);
}

/// A real piped launch saves its row as starting, then with the child's PID
/// before the child may run, then as running. The save in the middle must not
/// rewrite the columns and indexes that it leaves unchanged.
#[cfg(unix)]
#[test]
fn piped_launch_checkpoints_the_child_pid_without_rewriting_the_row() {
    use rusqlite::trace::{TraceEvent, TraceEventCodes};
    static SAVES: Mutex<Vec<String>> = Mutex::new(Vec::new());

    let (storage, registry, db, _) = scope_task_store_fixture();
    db.lock()
        .unwrap()
        .trace_v2(
            TraceEventCodes::SQLITE_TRACE_PROFILE,
            Some(|event: TraceEvent<'_>| {
                if let TraceEvent::Profile(statement, _) = event {
                    let sql = statement.expanded_sql().unwrap_or_default();
                    if sql.contains("bash_tasks") && !sql.starts_with("SELECT") {
                        SAVES.lock().unwrap().push(sql);
                    }
                }
            }),
        )
        .unwrap();
    let task_id = registry
        .spawn(
            SpawnPlan::Unsandboxed,
            "true",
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
    // `spawn` returns after the running row is saved.
    let saves: Vec<_> = SAVES
        .lock()
        .unwrap()
        .iter()
        .filter(|sql| sql.contains(&task_id))
        .cloned()
        .collect();
    let pid = registry
        .task(&task_id)
        .unwrap()
        .lock_state()
        .unwrap()
        .metadata
        .child_pid;
    let _ = registry.kill(&task_id, "session");

    let pid = pid.expect("a piped launch has a child");
    // A save first tries to update the task's row, which finds none before the
    // first insert.
    let first = saves
        .iter()
        .position(|sql| sql.starts_with("INSERT INTO bash_tasks"))
        .unwrap_or_else(|| panic!("{saves:?}"));
    let saves = &saves[first..];
    assert!(saves.len() >= 2, "{saves:?}");
    assert!(
        saves[0].starts_with("INSERT INTO bash_tasks") && saves[0].contains("'starting'"),
        "{saves:?}"
    );
    assert!(
        saves[1].starts_with("UPDATE bash_tasks") && saves[1].contains(&format!("pid = {pid}")),
        "{saves:?}"
    );
    assert!(
        saves[2..].iter().all(|sql| !sql.contains("'starting'")),
        "the PID checkpoint was saved twice: {saves:?}"
    );
}
