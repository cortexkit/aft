use super::*;
#[cfg(not(windows))]
use aft_engine::test_bridge::bash_remote::PersistedTaskTestExt as _;
use sha2::{Digest, Sha256};

fn selector() -> Selector {
    Selector {
        owner: Principal::Reserved {
            module_id: "prefrontal-core".into(),
        },
        scope_ref: "worker-7".into(),
        epoch: 3,
    }
}

fn observe_for_test(
    metrics: &Metrics,
    response: &Response,
    principal: Option<&Principal>,
    params: &Value,
    queued: bool,
) -> Vec<String> {
    let lines = std::cell::RefCell::new(Vec::new());
    Observation::from_response(response).record(metrics, principal, params, queued, &|line| {
        lines.borrow_mut().push(line.to_owned());
    });
    lines.into_inner()
}

#[tokio::test]
async fn scope_background_tasks_spawn_records_answers_and_refusals() {
    let dir = tempfile::tempdir().unwrap();
    let selected = selector();
    let params = json!({"scope": selected});
    let metrics = Arc::new(DispatchPathMetrics::new());
    let (writer, mut replies) = tokio::sync::mpsc::channel(8);
    let frame = Frame::build(FrameType::Request, control_flags(), 41, 1, 1, vec![]).unwrap();
    spawn(
        &writer,
        &frame,
        &metrics,
        Some(selected.owner.clone()),
        params.clone(),
        dir.path().into(),
        Ok(Expected::default()),
    );
    replies.recv().await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while metrics.scope_background_tasks.snapshot()["answered"] != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    spawn(
        &writer,
        &frame,
        &metrics,
        Some(Principal::Direct {}),
        params,
        dir.path().into(),
        Ok(Expected::default()),
    );
    replies.recv().await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while metrics.scope_background_tasks.snapshot()["refused"]["scope_owner_mismatch"] != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        metrics.snapshot_without_pending_binds_for_test()["scope_background_tasks"]["answered"],
        1
    );
    assert_eq!(
        metrics.snapshot_without_pending_binds_for_test()["scope_background_tasks"]["refused"]
            ["scope_owner_mismatch"],
        1
    );
}

#[test]
fn scope_background_tasks_empty_and_refused_observations() {
    let dir = tempfile::tempdir().unwrap();
    let scope = selector();
    let params = json!({"scope": scope});
    let metrics = Metrics::default();
    let response = answer(params.clone(), Some(&scope.owner), &[], dir.path(), &[]);
    let lines = observe_for_test(&metrics, &response, Some(&scope.owner), &params, true);
    assert_eq!(lines.len(), 1);
    assert!(lines[0].contains("running=0 complete=true outcome=answered"));
    assert!(lines[0].contains("worker-7"));
    assert!(lines[0].contains("prefrontal-core"));
    assert!(lines[0].contains("epoch=Some(3)"));
    assert_eq!(metrics.snapshot()["answered"], 1);
    assert_eq!(metrics.snapshot()["with_running"], 0);

    let caller = Principal::Direct {};
    let response = authorize(&params, Some(&caller)).unwrap_err();
    let lines = observe_for_test(&metrics, &response, Some(&caller), &params, true);
    assert_eq!(lines.len(), 1);
    assert!(lines[0].contains("outcome=refused code=Some(\"scope_owner_mismatch\")"));
    assert_eq!(metrics.snapshot()["refused"]["scope_owner_mismatch"], 1);
    assert_eq!(metrics.snapshot()["answered"], 1);
}

#[test]
fn scope_background_tasks_errors_are_counted() {
    let scope = selector();
    let params = json!({"scope": scope});
    let metrics = Metrics::default();
    let response = Response::success(
        "test",
        serde_json::to_value(Reply::incomplete("registry_busy")).unwrap(),
    );
    let lines = observe_for_test(&metrics, &response, Some(&scope.owner), &params, true);
    assert_eq!(lines.len(), 1);
    assert!(lines[0].contains("outcome=errored"));
    assert!(lines[0].contains("running=0 complete=false"));
    assert!(lines[0].contains("reason=registry_busy"));
    assert!(!lines[0].contains("reported="));
    assert_eq!(metrics.snapshot()["answered"], 1);
    assert_eq!(metrics.snapshot()["errors"], 1);
    assert_eq!(metrics.snapshot()["incomplete"]["registry_busy"], 1);
    let lines = observe_for_test(&metrics, &response, Some(&scope.owner), &params, false);
    assert_eq!(lines.len(), 1);
    assert!(lines[0].contains("outcome=errored"));
    assert_eq!(metrics.snapshot()["answered"], 1);
    assert_eq!(metrics.snapshot()["errors"], 2);
    assert_eq!(metrics.snapshot()["incomplete"]["registry_busy"], 2);
    for reason in &INCOMPLETE_REASONS[1..] {
        let response = Response::success(
            "test",
            serde_json::to_value(Reply::incomplete(if *reason == "store_read_failed" {
                "store_read_failed: command-secret"
            } else {
                reason
            }))
            .unwrap(),
        );
        let lines = observe_for_test(&metrics, &response, Some(&scope.owner), &params, true);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains(&format!("reason={reason}")));
        assert!(!lines[0].contains("command-secret"));
        assert_eq!(metrics.snapshot()["incomplete"][*reason], 1);
    }
}

#[test]
fn scope_background_tasks_serializer_vectors_do_not_drift() {
    let dir = Path::new(crate::test_support::manifest_dir())
        .join("../../test-vectors/scope-background-tasks-v1");
    let params = Params { scope: selector() };
    let request = json!({"op": OPERATION, "params": params});
    let mut sums = String::new();
    let cases = [
        (
            "running",
            Response::success(
                "management-scope-background-tasks",
                serde_json::to_value(Reply {
                    running: vec![Running {
                        task_id: "bash-0000000000000001".into(),
                        title: "cargo test".into(),
                        command: "cargo test".into(),
                        started_at_ms: 1730000000000,
                        remote: Some(remote_running(
                            "00000000-0000-4000-8000-000000000007".into(),
                        )),
                        command_truncated: false,
                    }],
                    complete: true,
                    reason: None,
                })
                .unwrap(),
            ),
        ),
        (
            "empty",
            Response::success(
                "management-scope-background-tasks",
                serde_json::to_value(Reply {
                    running: vec![],
                    complete: true,
                    reason: None,
                })
                .unwrap(),
            ),
        ),
        (
            "incomplete",
            Response::success(
                "management-scope-background-tasks",
                serde_json::to_value(Reply::incomplete("registry_not_loaded")).unwrap(),
            ),
        ),
        (
            "refused",
            authorize(&request["params"], Some(&Principal::Direct {})).unwrap_err(),
        ),
    ];
    let update = std::env::var_os("UPDATE_AFT_SCOPE_VECTORS").is_some();
    if update {
        std::fs::create_dir_all(&dir).unwrap();
    }
    for (name, response) in cases {
        for (suffix, value) in [
            ("request", request.clone()),
            ("response", management_response_body(OPERATION, response)),
        ] {
            let file = format!("{name}.{suffix}.json");
            let bytes = format!("{}\n", serde_json::to_string_pretty(&value).unwrap());
            if update {
                std::fs::write(dir.join(&file), &bytes).unwrap();
            }
            assert_eq!(
                std::fs::read_to_string(dir.join(&file)).unwrap(),
                bytes,
                "serializer drift in {file}"
            );
            sums.push_str(&format!("{:x}  {file}\n", Sha256::digest(bytes.as_bytes())));
        }
    }
    if update {
        std::fs::write(dir.join("SHA256SUMS"), &sums).unwrap();
    }
    assert_eq!(
        std::fs::read_to_string(dir.join("SHA256SUMS")).unwrap(),
        sums
    );
}

#[test]
fn scope_background_tasks_refuses_non_owner_before_reading_store() {
    let params = serde_json::to_value(Params { scope: selector() }).unwrap();
    for principal in [
        None,
        Some(Principal::Direct {}),
        Some(Principal::Reserved {
            module_id: "broca".into(),
        }),
    ] {
        let reply = answer(
            params.clone(),
            principal.as_ref(),
            &[],
            Path::new("/not-a-task-store"),
            &[],
        );
        assert!(!reply.success);
        assert_eq!(reply.data["code"], "scope_owner_mismatch");
    }
}

#[test]
fn scope_background_tasks_masks_and_caps_commands_on_utf8_boundaries() {
    let mut metadata = crate::bash_background::persistence::PersistedTask::starting(
        "bash-test".into(),
        "s".into(),
        format!("TOKEN=secret {}", "é".repeat(3000)),
        PathBuf::from("."),
        None,
        None,
        true,
        false,
    );
    metadata.command = format!(
        "curl -H 'Authorization: Bearer ghp_{}' {}",
        "X".repeat(36),
        "é".repeat(3000)
    );
    let row = running(&metadata);
    assert!(row.command_truncated);
    assert!(row.command.len() <= COMMAND_BYTES);
    assert!(!row.command.contains(&"X".repeat(36)));
    assert_eq!(row.command, row.title);
}

#[test]
fn scope_background_tasks_store_errors_are_incomplete() {
    let dir = tempfile::tempdir().unwrap();
    let storage = dir.path().join("not-a-directory");
    std::fs::write(&storage, "x").unwrap();
    let scope = selector();
    let reply = answer(
        json!({"scope":scope}),
        Some(&scope.owner),
        &[],
        &storage,
        &[],
    );
    assert!(reply.success);
    assert_eq!(reply.data["complete"], false);
    assert!(reply.data["reason"]
        .as_str()
        .unwrap()
        .starts_with("store_read_failed"));
}

fn large_saved_store(storage: &Path) {
    use crate::bash_background::persistence::PersistedTask;

    let conn = crate::db::open(&storage.join("aft.db")).unwrap();
    let tx = conn.unchecked_transaction().unwrap();
    let mut other = selector();
    other.scope_ref = "another-worker".into();
    for index in 0..435 {
        let mut metadata = PersistedTask::starting(
            format!("bash-{:016x}", 100_000 + index),
            "other-session".into(),
            "sleep 30".into(),
            storage.into(),
            None,
            None,
            true,
            false,
        );
        metadata.scope = Some(subc_protocol::scope::ScopeStamp::new(
            other.owner.clone(),
            other.scope_ref.clone(),
            other.epoch,
            subc_protocol::scope::ScopeKind::Worker,
        ));
        let paths = crate::bash_background::persistence::task_paths(
            storage,
            "other-session",
            &metadata.task_id,
        )
        .unwrap();
        crate::db::bash_tasks::upsert_bash_task(
            &tx,
            &metadata.to_bash_task_row("opencode", &paths).unwrap(),
        )
        .unwrap();
    }
    // Match the live store's 23,833 session/task entries in both layouts.
    for session in 0..233 {
        let root = if session % 2 == 0 {
            storage.to_path_buf()
        } else {
            storage.join("project-root")
        };
        let session_dir = root.join("bash-tasks").join(format!("session-{session}"));
        std::fs::create_dir_all(&session_dir).unwrap();
        let count = 101 + usize::from(session < 67);
        for task in 0..count {
            let id = format!("bash-{:016x}", session * 1000 + task);
            let mut metadata = PersistedTask::starting(
                id.clone(),
                format!("session-{session}"),
                "true".into(),
                storage.into(),
                None,
                None,
                true,
                false,
            );
            metadata.status = crate::bash_background::BgTaskStatus::Completed;
            metadata.finished_at = Some(1);
            let task_dir = session_dir.join(&id);
            std::fs::create_dir_all(task_dir.join("control")).unwrap();
            std::fs::create_dir(task_dir.join("io")).unwrap();
            std::fs::write(
                task_dir.join("control/metadata.json"),
                serde_json::to_vec(&metadata).unwrap(),
            )
            .unwrap();
            let paths =
                crate::bash_background::persistence::task_paths(storage, &metadata.session_id, &id)
                    .unwrap();
            crate::db::bash_tasks::upsert_bash_task(
                &tx,
                &metadata.to_bash_task_row("opencode", &paths).unwrap(),
            )
            .unwrap();
        }
    }
    tx.execute_batch("WITH RECURSIVE history(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM history WHERE n < 136045)
            INSERT INTO bash_tasks (harness, session_id, task_id, project_key, command, cwd, status, started_at, completed_at, metadata)
            SELECT 'opencode', 'archived', printf('bash-archive-%d', n), 'archive', 'true', '.', 'completed', 0, 1, '{}' FROM history;")
            .unwrap();
    tx.commit().unwrap();
    assert_eq!(
        conn.query_row("SELECT count(*) FROM bash_tasks", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        160_080
    );
}

#[test]
fn scope_background_tasks_large_saved_tree_and_unrelated_rows_are_complete() {
    let dir = tempfile::tempdir().unwrap();
    large_saved_store(dir.path());
    let selected = selector();
    let params = json!({"scope": selected});
    let conn = rusqlite::Connection::open(dir.path().join("aft.db")).unwrap();
    let plan: Vec<String> = conn
        .prepare(&format!("EXPLAIN QUERY PLAN {SCOPED_TASKS_SQL}"))
        .unwrap()
        .query_map(
            rusqlite::params![
                serde_json::to_string(&selected.owner).unwrap(),
                selected.scope_ref,
                selected.epoch.to_string(),
                WALK_LIMIT as i64
            ],
            |row| row.get(3),
        )
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    eprintln!("scope task query plan: {plan:?}");
    assert!(
        plan.iter()
            .any(|line| line.contains("idx_bash_tasks_status")),
        "{plan:?}"
    );
    let mut remaining = 1;
    scan_saved(
        dir.path(),
        &selected,
        &HashSet::new(),
        &mut remaining,
        Instant::now() + Duration::from_secs(1),
        &[],
    )
    .unwrap();
    assert_eq!(
        remaining, 1,
        "unrelated rows must not consume the scope budget"
    );
    let mut replies = Vec::new();
    for call in 1..=5 {
        let started = Instant::now();
        let reply = answer(
            params.clone(),
            Some(&selected.owner),
            &[],
            dir.path(),
            &[dir.path().join("bash-tasks/session-0")],
        );
        eprintln!(
            "large saved store call {call}: {} elapsed={:?}",
            reply.data,
            started.elapsed()
        );
        replies.push(reply);
    }
    for reply in replies {
        assert_eq!(reply.data["complete"], true, "{reply:?}");
        assert_eq!(reply.data["running"], json!([]));
    }
}

#[test]
fn scope_background_tasks_walk_limit_stops_before_advancing_iterator() {
    let mut advanced = 0;
    let mut iter = std::iter::from_fn(|| {
        advanced += 1;
        Some(Ok::<_, std::io::Error>(advanced))
    });
    let mut remaining = 3;
    let deadline = Instant::now() + Duration::from_secs(1);
    for expected in 1..=3 {
        assert_eq!(
            next_entry(&mut iter, &mut remaining, deadline).unwrap(),
            Some(expected)
        );
    }
    assert_eq!(
        next_entry(&mut iter, &mut remaining, deadline),
        Err("walk_limit_reached".into())
    );
    drop(iter);
    assert_eq!(advanced, 3);
}

#[cfg(unix)]
#[test]
fn scope_background_tasks_ignores_history_in_loaded_registries() {
    use crate::bash_background::{persistence, BgTaskRegistry, BgTaskStatus};
    use aft_engine::test_bridge::bash_remote::BgTaskRegistryTestExt as _;
    use subc_protocol::scope::{ScopeKind, ScopeStamp};

    let dir = tempfile::tempdir().unwrap();
    let storage = dir.path();
    let selected = selector();
    let selected_stamp = ScopeStamp::new(
        selected.owner.clone(),
        selected.scope_ref.clone(),
        selected.epoch,
        ScopeKind::Worker,
    );
    let registries: Vec<_> = (0..16).map(|_| BgTaskRegistry::default()).collect();
    let insert = |registry: &BgTaskRegistry,
                  serial: usize,
                  scope: ScopeStamp,
                  lifecycle_scope: Option<ScopeStamp>,
                  finished: bool| {
        let id = format!("bash-{serial:016x}");
        let paths = persistence::task_paths(storage, "shared-session", &id).unwrap();
        let mut metadata = persistence::PersistedTask::starting(
            id.clone(),
            "shared-session".into(),
            format!("task {serial}"),
            storage.into(),
            None,
            None,
            true,
            false,
        );
        metadata.scope = Some(scope);
        *metadata.lifecycle_scope_mut() = lifecycle_scope;
        if finished {
            metadata.status = BgTaskStatus::Completed;
            metadata.finished_at = Some(1);
            metadata.completion_delivered = true;
        }
        registry
            .insert_rehydrated_task(metadata, paths, true)
            .unwrap();
        id
    };

    // A shared daemon keeps terminal records across many open projects.
    for (root, registry) in registries.iter().enumerate() {
        let mut other = selected_stamp.clone();
        other.scope_ref = format!("other-worker-{root}");
        for index in 0..300 {
            insert(
                registry,
                1000 + root * 300 + index,
                other.clone(),
                None,
                true,
            );
        }
    }
    let mut previous = selected_stamp.clone();
    previous.scope_epoch -= 1;
    insert(&registries[1], 0, previous.clone(), None, false);
    let first = insert(&registries[0], 1, selected_stamp.clone(), None, false);
    let last = insert(
        &registries[15],
        2,
        previous,
        Some(selected_stamp.clone()),
        false,
    );
    insert(&registries[15], 3, selected_stamp, None, true);

    let reply = answer(
        json!({"scope":selected}),
        Some(&selected.owner),
        &registries,
        storage,
        &[],
    );
    assert_eq!(reply.data["complete"], true, "{reply:?}");
    assert_eq!(reply.data["reason"], Value::Null);
    let running = reply.data["running"].as_array().unwrap();
    assert_eq!(running.len(), 2);
    assert_eq!(running[0]["task_id"], first);
    assert_eq!(running[1]["task_id"], last);
}

#[test]
fn scope_background_tasks_store_only_running_task_is_not_complete() {
    let dir = tempfile::tempdir().unwrap();
    let conn = crate::db::open(&dir.path().join("aft.db")).unwrap();
    let selected = selector();
    let mut metadata = crate::bash_background::persistence::PersistedTask::starting(
        "bash-0000000000000001".into(),
        "session".into(),
        "sleep 30".into(),
        dir.path().into(),
        None,
        None,
        true,
        false,
    );
    metadata.scope = Some(subc_protocol::scope::ScopeStamp::new(
        selected.owner.clone(),
        selected.scope_ref.clone(),
        selected.epoch,
        subc_protocol::scope::ScopeKind::Worker,
    ));
    let paths =
        crate::bash_background::persistence::task_paths(dir.path(), "session", &metadata.task_id)
            .unwrap();
    crate::db::bash_tasks::upsert_bash_task(
        &conn,
        &metadata.to_bash_task_row("opencode", &paths).unwrap(),
    )
    .unwrap();
    let reply = answer(
        json!({"scope": selected}),
        Some(&selected.owner),
        &[],
        dir.path(),
        &[],
    );
    assert_eq!(reply.data["reason"], "registry_not_loaded", "{reply:?}");
    assert_eq!(reply.data["complete"], false);
    for other in [
        Selector {
            epoch: 4,
            ..selector()
        },
        Selector {
            scope_ref: "other".into(),
            ..selector()
        },
        Selector {
            owner: Principal::Direct {},
            ..selector()
        },
    ] {
        let reply = answer(
            json!({"scope": other}),
            Some(&other.owner),
            &[],
            dir.path(),
            &[],
        );
        assert_eq!(reply.data["complete"], true, "{reply:?}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn scope_background_tasks_excludes_locally_ended_remote_kill_from_saved_rows() {
    use crate::bash_background::BgTaskStatus;
    use aft_engine::test_bridge::bash_remote::{remote_support as fixture, remote_wire};

    let dir = tempfile::tempdir().unwrap();
    let clock = fixture::PausedReattachClock::new(dir.path());
    let daemon =
        remote_wire::daemon(remote_wire::Script::AcceptedCancelStalls, "exec-remote/v1").await;
    let database = dir.path().join("aft.db");
    let registry = fixture::registry();
    registry.set_harness(crate::harness::Harness::Opencode);
    registry.set_db_pool(Arc::new(std::sync::Mutex::new(
        crate::db::open(&database).unwrap(),
    )));
    let selected = selector();
    let scope = subc_protocol::scope::ScopeStamp::new(
        selected.owner.clone(),
        selected.scope_ref.clone(),
        selected.epoch,
        subc_protocol::scope::ScopeKind::Worker,
    );
    let task = fixture::start_scoped_runon_retry(
        &registry,
        dir.path(),
        daemon.connection().clone(),
        &scope,
    );
    fixture::wait_for("the runner must accept the scoped task", || {
        let snapshot = registry.status(&task, "session", None, None, 0)?;
        snapshot.remote_job_id
    })
    .await;
    // Without a live registry or session directories, only a matching
    // unfinished database row can produce `registry_not_loaded`.
    let observe = || {
        answer(
            json!({"scope": selected}),
            Some(&selected.owner),
            &[],
            dir.path(),
            &[],
        )
    };
    fixture::wait_for("the SQL fallback must see the saved running task", || {
        (observe().data["reason"] == "registry_not_loaded").then_some(())
    })
    .await;

    let killing = registry.clone();
    let killed_id = task.clone();
    let kill = tokio::task::spawn_blocking(move || killing.kill(&killed_id, "session"));
    daemon.wait_for_requests("exec.attach", 1).await;
    clock.advance(Duration::from_secs(120));
    let done = tokio::time::timeout(Duration::from_secs(30), fixture::terminal(&registry, &task))
        .await
        .unwrap();
    assert_eq!(done.info.status, BgTaskStatus::FateUnknown);
    let reply = fixture::wait_for("the terminal write must reach the SQL fallback", || {
        let reply = observe();
        (reply.data["complete"] == true).then_some(reply)
    })
    .await;
    assert_eq!(reply.data["running"], json!([]));
    let conn = crate::db::open(&database).unwrap();
    let row: (String, Option<i64>) = conn
        .query_row(
            "SELECT status, completed_at FROM bash_tasks WHERE task_id = ?1",
            [&task],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(row.0, "fate_unknown");
    assert!(row.1.is_some());
    assert_eq!(
        kill.await.unwrap().unwrap().info.status,
        BgTaskStatus::FateUnknown
    );
    daemon.completion_gate().notify_one();
    fixture::remote_worker_exited(&task).await;
}

#[test]
fn scope_background_tasks_failed_mirror_is_scoped_and_recovers() {
    use aft_engine::test_bridge::bash_remote::PersistedTaskTestExt;
    use std::sync::Mutex;

    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(Mutex::new(
        crate::db::open(&dir.path().join("aft.db")).unwrap(),
    ));
    let registry = crate::bash_background::BgTaskRegistry::new(Arc::new(Mutex::new(None)));
    registry.set_db_pool(db.clone());
    let selected = selector();
    let mut metadata = crate::bash_background::persistence::PersistedTask::starting(
        "bash-0000000000000001".into(),
        "session".into(),
        "true".into(),
        dir.path().into(),
        None,
        None,
        true,
        false,
    );
    metadata.harness = Some("opencode".into());
    *metadata.lifecycle_scope_mut() = Some(subc_protocol::scope::ScopeStamp::new(
        selected.owner.clone(),
        selected.scope_ref.clone(),
        selected.epoch,
        subc_protocol::scope::ScopeKind::Worker,
    ));
    metadata.mark_terminal(
        crate::bash_background::BgTaskStatus::Completed,
        Some(0),
        None,
    );
    let paths =
        crate::bash_background::persistence::task_paths(dir.path(), "session", &metadata.task_id)
            .unwrap();
    db.lock().unwrap().execute_batch(
            "CREATE TRIGGER reject_task BEFORE INSERT ON bash_tasks BEGIN SELECT RAISE(FAIL, 'test failure'); END;",
        ).unwrap();
    registry.mirror_task_for_test(&paths, &metadata);

    let observe = |scope: &Selector| {
        answer(
            json!({"scope": scope}),
            Some(&scope.owner),
            &[],
            dir.path(),
            &[],
        )
    };
    let reply = observe(&selected);
    assert_eq!(reply.data["complete"], false, "{reply:?}");
    assert_eq!(reply.data["reason"], "store_read_failed", "{reply:?}");
    for other in [
        Selector {
            epoch: selected.epoch + 1,
            ..selector()
        },
        Selector {
            scope_ref: "unrelated-worker".into(),
            ..selector()
        },
        Selector {
            owner: Principal::Direct {},
            ..selector()
        },
    ] {
        let reply = observe(&other);
        assert_eq!(reply.data["complete"], true, "{reply:?}");
        assert!(reply.data.get("reason").is_none(), "{reply:?}");
    }

    db.lock()
        .unwrap()
        .execute_batch("DROP TRIGGER reject_task")
        .unwrap();
    registry.mirror_task_for_test(&paths, &metadata);
    assert_eq!(observe(&selected).data["complete"], true);
}

#[test]
fn scope_background_tasks_outstanding_or_failed_write_is_a_named_gap() {
    let dir = tempfile::tempdir().unwrap();
    crate::db::open(&dir.path().join("aft.db")).unwrap();
    let selected = selector();
    let ticket = aft_engine::test_bridge::bash_remote::store_write_ticket(dir.path());
    let observe = |scope: &Selector| {
        answer(
            json!({"scope": scope}),
            Some(&scope.owner),
            &[],
            dir.path(),
            &[],
        )
    };
    let reply = observe(&selected);
    assert_eq!(reply.data["complete"], false);
    assert_eq!(reply.data["reason"], "store_read_failed");
    ticket.resolved();
    assert_eq!(observe(&selected).data["complete"], true);
    drop(aft_engine::test_bridge::bash_remote::store_write_ticket(
        dir.path(),
    ));
    let other = Selector {
        scope_ref: "unrelated-worker".into(),
        ..selector()
    };
    for scope in [selected, other] {
        let reply = observe(&scope);
        assert_eq!(reply.data["complete"], false);
        assert_eq!(reply.data["reason"], "store_read_failed");
    }
}

#[test]
fn scope_background_tasks_unloaded_scope_registry_is_not_empty_complete() {
    let dir = tempfile::tempdir().unwrap();
    let selected = selector();
    let stamp = subc_protocol::scope::ScopeStamp::new(
        selected.owner.clone(),
        selected.scope_ref.clone(),
        selected.epoch,
        subc_protocol::scope::ScopeKind::Worker,
    );
    let task = crate::bash_background::persistence::create_task_layout(
        dir.path(),
        "session",
        "bash-0000000000000001",
    )
    .unwrap();
    let mut metadata = crate::bash_background::persistence::PersistedTask::starting(
        "bash-0000000000000001".into(),
        "session".into(),
        "sleep 30".into(),
        dir.path().into(),
        None,
        None,
        true,
        false,
    );
    metadata.scope = Some(stamp);
    crate::bash_background::persistence::write_task_at(&task, &metadata).unwrap();
    let reply = answer(
        json!({"scope": selected}),
        Some(&selected.owner),
        &[],
        dir.path(),
        &[],
    );
    assert_eq!(reply.data["complete"], false);
    assert_eq!(reply.data["reason"], "registry_not_loaded");
    // Once a DB exists, a matching live route still checks this exact
    // session for a disk-only record, without enumerating other sessions.
    crate::db::open(&dir.path().join("aft.db")).unwrap();
    let routes = answer(
        json!({"scope": selected}),
        Some(&selected.owner),
        &[],
        dir.path(),
        &[task.paths.session_dir],
    );
    assert_eq!(routes.data["complete"], false);
    assert_eq!(routes.data["reason"], "registry_not_loaded");
    let wrong_epoch = Selector {
        epoch: 4,
        ..selector()
    };
    let reply = answer(
        json!({"scope": wrong_epoch}),
        Some(&wrong_epoch.owner),
        &[],
        dir.path(),
        &[],
    );
    assert_eq!(reply.data["complete"], true);
    assert_eq!(reply.data["running"], json!([]));
}

#[test]
fn scope_background_tasks_bound_root_without_registry_is_incomplete_even_without_saved_tasks() {
    let (_dir, root) = super::super::test_support::test_root("scope-root-not-ready");
    let selected = selector();
    let mut route = super::super::test_support::route_identity_with_harness(
        &root,
        "session",
        BindTrust::FirstParty,
        "runner",
    );
    Arc::get_mut(&mut route.0).unwrap().scope = Some(subc_protocol::scope::ScopeStamp::new(
        selected.owner.clone(),
        selected.scope_ref.clone(),
        selected.epoch,
        subc_protocol::scope::ScopeKind::Worker,
    ));
    let expected = expected_roots(
        &json!({"scope":selected}),
        &HashMap::from([(route_key(1, 1), route)]),
        Path::new("/store"),
    );
    assert_eq!(expected.as_ref().unwrap().roots, vec![root]);
    assert!(
        matches!(registry_snapshot(expected, &HashMap::new()), Err(reason) if reason == "registry_not_loaded")
    );
}

#[test]
fn scope_background_tasks_remote_rows_include_job_identity() {
    let mut metadata = crate::bash_background::persistence::PersistedTask::starting(
        "bash-remote".into(),
        "session".into(),
        "cargo test".into(),
        PathBuf::from("."),
        None,
        None,
        true,
        false,
    );
    metadata.remote = Some(serde_json::from_value(json!({"harness":"runner", "session":"session", "stdout_len":0, "stderr_len":0, "cancel_requested":false, "job_id":"00000000-0000-4000-8000-000000000007"})).unwrap());
    assert_eq!(
        serde_json::to_value(running(&metadata)).unwrap()["remote"]["job_id"],
        "00000000-0000-4000-8000-000000000007"
    );
}

#[cfg(unix)]
#[test]
fn scope_background_tasks_lists_live_tasks_without_waiting_for_busy_state() {
    let dir = tempfile::tempdir().unwrap();
    let registry = crate::bash_background::BgTaskRegistry::default();
    let selected = selector();
    let stamp = subc_protocol::scope::ScopeStamp::new(
        selected.owner.clone(),
        selected.scope_ref.clone(),
        selected.epoch,
        subc_protocol::scope::ScopeKind::Worker,
    );
    let id = crate::bash_background::registry::with_scope_spawn(Some(stamp), || {
        registry.spawn_with_shell_in_slot(
            crate::sandbox_spawn::SpawnPlan::Unsandboxed,
            "sleep 30",
            crate::bash_background::BashShell::Bash,
            aft_engine::test_bridge::bash_remote::resolve_posix_shell(),
            "session".into(),
            dir.path().into(),
            HashMap::new(),
            crate::bash_background::HardKill::After(Duration::from_secs(30)),
            None,
            dir.path().into(),
            crate::bash_background::TaskSlot::Background { max: 10 },
            true,
            false,
            Some(dir.path().into()),
        )
    })
    .unwrap();
    let reply = answer(
        json!({"scope":selected}),
        Some(&selected.owner),
        &[registry.clone()],
        dir.path(),
        &[],
    );
    assert_eq!(reply.data["complete"], true, "{reply:?}");
    assert_eq!(reply.data["running"][0]["task_id"], id);
    assert_eq!(reply.data["running"][0]["command"], "sleep 30");
    let metrics = Metrics::default();
    let params = json!({"scope": selected});
    let lines = observe_for_test(&metrics, &reply, Some(&selected.owner), &params, true);
    assert_eq!(lines.len(), 1);
    assert!(lines[0].contains("running=1 complete=true outcome=answered"));
    assert!(!lines[0].contains("sleep 30"));
    assert_eq!(metrics.snapshot()["answered"], 1);
    assert_eq!(metrics.snapshot()["with_running"], 1);
    let task = registry.test_task(&id).unwrap();
    let locked = task.test_state().lock().unwrap();
    let start = Instant::now();
    let reply = answer(
        json!({"scope":selected}),
        Some(&selected.owner),
        &[registry.clone()],
        dir.path(),
        &[],
    );
    assert!(start.elapsed() < Duration::from_secs(1));
    assert_eq!(reply.data["complete"], false);
    assert_eq!(reply.data["reason"], "task_busy");
    drop(locked);
    registry.kill(&id, "session").unwrap();
    registry.shutdown();
}

#[cfg(unix)]
#[test]
fn prefrontal_scope_background_tasks_reads_persisted_lifecycle_not_spawn_owner() {
    use crate::bash_background::{
        persistence, registry::with_scope_spawn, BashShell, BgTaskRegistry, HardKill, TaskSlot,
    };
    let dir = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let mut old = selector();
    old.owner = Principal::Reserved {
        module_id: "prefrontal-core".into(),
    };
    let stamp = subc_protocol::scope::ScopeStamp::new(
        old.owner.clone(),
        old.scope_ref.clone(),
        old.epoch,
        subc_protocol::scope::ScopeKind::Worker,
    );
    let mut live = stamp.clone();
    live.owner = Principal::Reserved {
        module_id: "prefrontal".into(),
    };
    let new = Selector {
        owner: live.owner.clone(),
        scope_ref: live.scope_ref.clone(),
        epoch: live.scope_epoch,
    };
    let id = with_scope_spawn(Some(stamp.clone()), || {
        registry.spawn_with_shell_in_slot(
            crate::sandbox_spawn::SpawnPlan::Unsandboxed,
            "sleep 30",
            BashShell::Bash,
            aft_engine::test_bridge::bash_remote::resolve_posix_shell(),
            "session".into(),
            dir.path().into(),
            HashMap::new(),
            HardKill::After(Duration::from_secs(30)),
            None,
            dir.path().into(),
            TaskSlot::Background { max: 10 },
            true,
            false,
            Some(dir.path().into()),
        )
    })
    .unwrap();
    let observe = |selected: &Selector| {
        answer(
            json!({"scope":selected}),
            Some(&selected.owner),
            &[registry.clone()],
            dir.path(),
            &[],
        )
    };
    assert_eq!(observe(&old).data["running"][0]["task_id"], id);
    let paths = persistence::task_paths(dir.path(), "session", &id).unwrap();
    let layout = persistence::resolve_task_layout(&paths.session_dir, &id).unwrap();
    let paths = &layout.paths;
    let mut metadata = persistence::read_task_at(&layout).unwrap();
    *metadata.lifecycle_scope_mut() = Some(live);
    persistence::write_task_at(&layout, &metadata).unwrap();
    assert_eq!(metadata.scope.as_ref(), Some(&stamp));
    let sessions = [paths.session_dir.clone()];
    for selected in [&old, &new] {
        let mut remaining = WALK_LIMIT;
        let disk = scan_sessions(
            &sessions,
            selected,
            &HashSet::new(),
            &mut remaining,
            Instant::now() + Duration::from_secs(1),
        );
        assert_eq!(
            disk,
            if selected.owner == new.owner {
                Err("registry_not_loaded".into())
            } else {
                Ok(())
            }
        );
    }
    let db = crate::db::open(&dir.path().join("aft.db")).unwrap();
    crate::db::bash_tasks::upsert_bash_task(
        &db,
        &metadata.to_bash_task_row("test", paths).unwrap(),
    )
    .unwrap();
    for selected in [&old, &new] {
        let mut remaining = WALK_LIMIT;
        let saved = scan_saved(
            dir.path(),
            selected,
            &HashSet::new(),
            &mut remaining,
            Instant::now() + Duration::from_secs(1),
            &[],
        );
        assert_eq!(
            saved,
            if selected.owner == new.owner {
                Err("registry_not_loaded".into())
            } else {
                Ok(())
            }
        );
    }
    registry.kill(&id, "session").unwrap();
    registry.shutdown();
}
