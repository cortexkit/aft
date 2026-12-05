use super::*;
use crate::db::call_ledger::Key;
use crate::subc::{control_flags, route_key, Frame, FrameType, PersistentCancelSignal};

fn unregistered_withdraw_fixture(
    pid: Option<u32>,
    pgid: Option<i32>,
) -> (
    tempfile::TempDir,
    std::sync::Arc<crate::context::AppContext>,
    WithdrawKill,
) {
    use crate::db::call_ledger::{self as ledger, State};
    let dir = tempfile::tempdir().unwrap();
    let ctx = crate::subc::test_support::test_ctx();
    let db = std::sync::Arc::new(std::sync::Mutex::new(
        crate::db::open(&dir.path().join("aft.db")).unwrap(),
    ));
    ctx.set_db(db.clone());
    let key = Key {
        carrier: "carrier".into(),
        call_key: "running".into(),
    };
    let task = "bash-0123456789abcdef";
    let conn = db.lock().unwrap();
    ledger::admit(&conn, &key, "digest", None, State::DispatchStarted).unwrap();
    ledger::link_task(&conn, &key, task).unwrap();
    conn.execute(
        "INSERT INTO bash_tasks(harness,session_id,task_id,project_key,command,cwd,status,started_at,pid,pgid,metadata) VALUES('h','s',?1,'elsewhere','sleep','cwd','running',?2,?3,?4,'{}')",
        rusqlite::params![task, ledger::now_ms(), pid, pgid],
    )
    .unwrap();
    let ledger::Withdrawal::Answer {
        body,
        kill_task: Some(task),
        ..
    } = ledger::withdraw(&conn, &key, None, 100, usize::MAX).unwrap()
    else {
        panic!("a running linked call must name its task to kill");
    };
    assert!(!ctx.bash_background().holds_task(&task));
    (dir, ctx, WithdrawKill { key, task, body })
}

#[cfg(unix)]
fn exited_withdraw_process_pid() -> u32 {
    let mut child = std::process::Command::new("sh")
        .args(["-c", "exit 0"])
        .spawn()
        .unwrap();
    let pid = child.id();
    child.wait().unwrap();
    pid
}

#[cfg(unix)]
#[test]
fn withdraw_unregistered_gone_process_freezes_identical_answer() {
    use crate::db::call_ledger as ledger;
    let pid = exited_withdraw_process_pid();
    let (_dir, ctx, kill) = unregistered_withdraw_fixture(Some(pid), None);
    let db = ctx.db().unwrap();
    assert_eq!(kill_withdrawn_call(&ctx, &kill).unwrap(), kill.body);
    let conn = db.lock().unwrap();
    let row = ledger::get(&conn, &kill.key).unwrap().unwrap();
    assert_eq!(row.withdraw_answer.as_deref(), Some(kill.body.as_slice()));
    // Even a later conflicting process snapshot cannot change the frozen reply.
    conn.execute(
        "UPDATE bash_tasks SET pid=?1 WHERE task_id=?2",
        rusqlite::params![std::process::id(), kill.task],
    )
    .unwrap();
    let ledger::Withdrawal::Answer {
        body, kill_task, ..
    } = ledger::withdraw(&conn, &kill.key, None, 200, usize::MAX).unwrap()
    else {
        panic!("a retry must return the frozen answer");
    };
    assert_eq!(body, kill.body);
    assert!(kill_task.is_none());
}

#[cfg(target_os = "linux")]
fn unregistered_scoped_withdraw_fixture(
    events: Option<&str>,
) -> (
    tempfile::TempDir,
    std::sync::Arc<crate::context::AppContext>,
    WithdrawKill,
    std::path::PathBuf,
) {
    let (dir, ctx, kill) = unregistered_withdraw_fixture(Some(exited_withdraw_process_pid()), None);
    let cgroup = dir
        .path()
        .join(format!("user@{}.service", unsafe { libc::geteuid() }))
        .join("aft.slice")
        .join(format!("aft-task-{}.scope", kill.task));
    if let Some(events) = events {
        std::fs::create_dir_all(&cgroup).unwrap();
        std::fs::write(cgroup.join("cgroup.events"), events).unwrap();
    }
    let db = ctx.db().unwrap();
    let conn = db.lock().unwrap();
    let row = crate::db::bash_tasks::bash_task_by_id(&conn, &kill.task)
        .unwrap()
        .unwrap();
    let mut metadata = crate::bash_background::persistence::PersistedTask::from(row);
    *metadata.memory_policy_mut() = serde_json::from_value(json!({
        "mib": 64,
        "kind": "Linux task scope memory.max",
        "cgroup": cgroup,
    }))
    .unwrap();
    conn.execute(
        "UPDATE bash_tasks SET metadata=?1 WHERE task_id=?2",
        rusqlite::params![serde_json::to_string(&metadata).unwrap(), kill.task],
    )
    .unwrap();
    (dir, ctx, kill, cgroup)
}

/// An unconfirmed withdrawal is refused with exactly the published
/// `withdraw-pending.json` sample that carries no delay hint, which the
/// role classes as retryable.
fn assert_withdraw_pending(refused: &ErrorBody) {
    let (_, samples) = cortexkit_role_tool_provider::vectors::FILES
        .iter()
        .find(|(file, _)| *file == "withdraw-pending.json")
        .expect("the role ships its withdraw-pending samples");
    let samples: Value = serde_json::from_str(samples).unwrap();
    let unhinted = samples["samples"]
        .as_array()
        .unwrap()
        .iter()
        .find(|sample| sample["error"].get("detail").is_none())
        .expect("a sample without a delay hint");
    assert_eq!(
        serde_json::to_vec(refused).unwrap(),
        serde_json::to_vec(&unhinted["error"]).unwrap()
    );
    assert!(errors::is_transient(&refused.code));
}

#[cfg(target_os = "linux")]
fn assert_scoped_withdraw_pending(ctx: &crate::context::AppContext, kill: &WithdrawKill) {
    use crate::db::call_ledger as ledger;
    let refused = kill_withdrawn_call(ctx, kill).unwrap_err();
    assert_withdraw_pending(&refused);
    let db = ctx.db().unwrap();
    assert!(ledger::get(&db.lock().unwrap(), &kill.key)
        .unwrap()
        .unwrap()
        .withdraw_answer
        .is_none());
}

#[cfg(target_os = "linux")]
#[test]
fn withdraw_unregistered_recorded_scope_empty_or_absent_freezes_answer() {
    use crate::db::call_ledger as ledger;
    for events in [None, Some("populated 0\n")] {
        let (_dir, ctx, kill, _cgroup) = unregistered_scoped_withdraw_fixture(events);
        assert_eq!(kill_withdrawn_call(&ctx, &kill).unwrap(), kill.body);
        let db = ctx.db().unwrap();
        let conn = db.lock().unwrap();
        let ledger::Withdrawal::Answer {
            body, kill_task, ..
        } = ledger::withdraw(&conn, &kill.key, None, 200, usize::MAX).unwrap()
        else {
            panic!("a retry must return the frozen answer");
        };
        assert_eq!(body, kill.body);
        assert!(kill_task.is_none());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn withdraw_unregistered_recorded_scope_populated_keeps_answer_unfrozen() {
    let (_dir, ctx, kill, _cgroup) = unregistered_scoped_withdraw_fixture(Some("populated 1\n"));
    assert_scoped_withdraw_pending(&ctx, &kill);
}

#[cfg(target_os = "linux")]
#[test]
fn withdraw_unregistered_recorded_runtime_scope_keeps_descendants_unfrozen() {
    let (dir, ctx, kill, _cgroup) = unregistered_scoped_withdraw_fixture(Some("populated 1\n"));
    let db = ctx.db().unwrap();
    {
        let conn = db.lock().unwrap();
        let row = crate::db::bash_tasks::bash_task_by_id(&conn, &kill.task)
            .unwrap()
            .unwrap();
        let mut metadata = crate::bash_background::persistence::PersistedTask::from(row);
        *metadata.memory_policy_mut() = None;
        *metadata.task_scope_runtime_ms_mut() = Some(60_000);
        conn.execute(
            "UPDATE bash_tasks SET metadata=?1 WHERE task_id=?2",
            rusqlite::params![serde_json::to_string(&metadata).unwrap(), kill.task],
        )
        .unwrap();
    }
    let current = dir.path().join(format!(
        "user@{}.service/app.slice/module.service",
        unsafe { libc::geteuid() }
    ));
    aft_engine::test_bridge::bash_remote::task_scope::with_local_recovery_mount_for_test(
        current,
        dir.path().to_path_buf(),
        || {
            assert_scoped_withdraw_pending(&ctx, &kill);
        },
    );
}

#[cfg(target_os = "linux")]
#[test]
fn withdraw_unregistered_recorded_scope_lookup_error_keeps_answer_unfrozen() {
    let (_dir, ctx, kill, cgroup) = unregistered_scoped_withdraw_fixture(Some("populated 0\n"));
    std::fs::remove_dir_all(&cgroup).unwrap();
    // A self-referencing link makes try_exists fail, rather than report absence.
    std::os::unix::fs::symlink(cgroup.file_name().unwrap(), &cgroup).unwrap();
    assert!(cgroup.try_exists().is_err());
    assert_scoped_withdraw_pending(&ctx, &kill);
}

#[cfg(target_os = "linux")]
#[test]
fn withdraw_unregistered_recorded_scope_unconfirmed_population_keeps_answer_unfrozen() {
    let (_dir, ctx, kill, _cgroup) = unregistered_scoped_withdraw_fixture(Some(""));
    assert_scoped_withdraw_pending(&ctx, &kill);
}

#[test]
fn withdraw_unregistered_live_process_keeps_answer_unfrozen() {
    use crate::db::call_ledger as ledger;
    let (_dir, ctx, kill) = unregistered_withdraw_fixture(Some(std::process::id()), None);
    let refused = kill_withdrawn_call(&ctx, &kill).unwrap_err();
    assert_withdraw_pending(&refused);
    assert!(crate::bash_background::process::is_process_alive(
        std::process::id()
    ));
    let db = ctx.db().unwrap();
    assert!(ledger::get(&db.lock().unwrap(), &kill.key)
        .unwrap()
        .unwrap()
        .withdraw_answer
        .is_none());
}

#[test]
fn withdraw_unregistered_unknown_identity_keeps_answer_unfrozen() {
    use crate::db::call_ledger as ledger;
    let (_dir, ctx, kill) = unregistered_withdraw_fixture(Some(0), None);
    let refused = kill_withdrawn_call(&ctx, &kill).unwrap_err();
    assert_withdraw_pending(&refused);
    let db = ctx.db().unwrap();
    assert!(ledger::get(&db.lock().unwrap(), &kill.key)
        .unwrap()
        .unwrap()
        .withdraw_answer
        .is_none());
}

/// A withdraw whose running call could not be stopped stores no answer
/// and is refused as retryable, so a retry tries again. Once the task's
/// record shows it stopped, the answer is stored and returned.
#[test]
fn withdraw_without_a_landed_kill_stores_no_answer_and_is_retryable() {
    use crate::db::call_ledger::{self as ledger, State};
    let dir = tempfile::tempdir().unwrap();
    let ctx = crate::subc::test_support::test_ctx();
    let db = std::sync::Arc::new(std::sync::Mutex::new(
        crate::db::open(&dir.path().join("aft.db")).unwrap(),
    ));
    ctx.set_db(db.clone());
    let key = Key {
        carrier: "carrier".into(),
        call_key: "running".into(),
    };
    let task = "bash-0123456789abcdef";
    {
        let conn = db.lock().unwrap();
        ledger::admit(&conn, &key, "digest", None, State::DispatchStarted).unwrap();
        ledger::link_task(&conn, &key, task).unwrap();
        conn.execute(
            "INSERT INTO bash_tasks(harness,session_id,task_id,project_key,command,cwd,status,started_at,metadata) VALUES('h','s',?1,'elsewhere','sleep','cwd','running',1,'{}')",
            [task],
        )
        .unwrap();
    }
    let Ok(ledger::Withdrawal::Answer {
        body,
        kill_task: Some(kill_task),
        ..
    }) = ledger::withdraw(&db.lock().unwrap(), &key, None, 100, usize::MAX)
    else {
        panic!("a running linked call must name its task to kill");
    };
    let kill = WithdrawKill {
        key: key.clone(),
        task: kill_task,
        body,
    };
    assert!(!ctx.bash_background().holds_task(task));
    let refused = kill_withdrawn_call(&ctx, &kill).expect_err("no registry holds the task");
    assert_withdraw_pending(&refused);
    let row = ledger::get(&db.lock().unwrap(), &key).unwrap().unwrap();
    assert!(
        row.withdraw_answer.is_none(),
        "an unstopped call has no stored answer"
    );

    db.lock()
        .unwrap()
        .execute(
            "UPDATE bash_tasks SET status='killed' WHERE task_id=?1",
            [task],
        )
        .unwrap();
    assert_eq!(kill_withdrawn_call(&ctx, &kill).unwrap(), kill.body);
    let row = ledger::get(&db.lock().unwrap(), &key).unwrap().unwrap();
    assert_eq!(row.withdraw_answer.as_deref(), Some(kill.body.as_slice()));
}

#[tokio::test]
async fn daemon_edge_permission_hold_keeps_plan_arguments_owned() {
    use crate::db::call_ledger::{self as ledger, State};
    use crate::subc::*;
    let (_dir, root) = test_support::test_root("held-copy-work");
    let ctx = test_support::test_ctx();
    ctx.set_db(std::sync::Arc::new(std::sync::Mutex::new(
        crate::db::open(&_dir.path().join("aft.db")).unwrap(),
    )));
    let executor = std::sync::Arc::new(crate::context::Executor::new());
    executor.register_actor(root.clone(), ctx.clone());
    let mut identity = test_support::route_identity(&root, "session");
    let inner = std::sync::Arc::get_mut(&mut identity.0).unwrap();
    inner.role = RouteRole::ToolProviderV1;
    inner.trust = BindTrust::Untrusted;
    inner.consumer_elicitation_capable = true;
    let key = LedgerEdge::key(&identity, "held-copy-key");
    let routes = std::collections::HashMap::from([(route_key(42, 1), identity)]);
    let arguments = json!({"command":"printf hello","description":"Print the requested greeting"});
    let body = json!({"name":"bash", "arguments":arguments, "call_key":"held-copy-key"});
    let decoded = DecodedFrame {
        parsed_body: Default::default(),
        confinement: None,
        launch_restore: None,
        codemode_policies: None,
        frame: Frame::build(
            FrameType::Request,
            control_flags(),
            42,
            1,
            7,
            serde_json::to_vec(&body).unwrap(),
        )
        .unwrap(),
        phase_trace: PhaseTrace::new(std::time::Instant::now()),
    };
    let (edge, mut ready) = LedgerEdge::new();
    let (writer, _receiver) = tokio::sync::mpsc::channel(10);
    KEYED_COPY_BYTES.with(|work| work.set([0; 3]));
    assert!(edge
        .defer(
            decoded,
            &routes,
            &executor,
            &writer,
            &std::sync::Arc::new(DispatchPathMetrics::new())
        )
        .is_ok());
    let admitted = tokio::time::timeout(std::time::Duration::from_secs(5), ready.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(admitted.body().unwrap()["arguments"], arguments);
    let copies = KEYED_COPY_BYTES.with(std::cell::Cell::get);
    assert_eq!(copies[1], serde_json::to_vec(&arguments).unwrap().len());
    assert_eq!(copies[2], 0);
    let db = ctx.db().unwrap();
    assert_eq!(
        ledger::get(&db.lock().unwrap(), &key)
            .unwrap()
            .unwrap()
            .state,
        State::Prepared
    );
}

#[tokio::test]
async fn daemon_edge_keyed_calls_bound_argument_and_terminal_copies() {
    use crate::db::call_ledger::{self as ledger, State};
    use crate::subc::*;
    let (_dir, root) = test_support::test_root("keyed-copy-work");
    let ctx = test_support::test_ctx();
    let path = _dir.path().join("aft.db");
    ctx.set_db(std::sync::Arc::new(std::sync::Mutex::new(
        crate::db::open(&path).unwrap(),
    )));
    let executor = std::sync::Arc::new(crate::context::Executor::new());
    executor.register_actor(root.clone(), ctx.clone());
    let mut identity = test_support::route_identity(&root, "session");
    std::sync::Arc::get_mut(&mut identity.0).unwrap().role = RouteRole::ToolProviderV1;
    let key = LedgerEdge::key(&identity, "copy-key");
    let routes = std::collections::HashMap::from([(route_key(42, 1), identity)]);
    let (edge, mut ready) = LedgerEdge::new();
    let metrics = std::sync::Arc::new(DispatchPathMetrics::new());
    let (actual, mut receiver) = tokio::sync::mpsc::channel(10);
    let (writer, proxy) = edge.proxy(actual, executor.clone(), metrics.clone());
    let body =
        json!({"name":"read", "arguments":{"filePath":"r".repeat(32768)}, "call_key":"copy-key"});
    let decode = |body: &Value, corr| DecodedFrame {
        parsed_body: Default::default(),
        confinement: None,
        launch_restore: None,
        codemode_policies: None,
        frame: Frame::build(
            FrameType::Request,
            control_flags(),
            42,
            1,
            corr,
            serde_json::to_vec(body).unwrap(),
        )
        .unwrap(),
        phase_trace: PhaseTrace::new(std::time::Instant::now()),
    };
    KEYED_COPY_BYTES.with(|work| work.set([0; 3]));
    assert!(edge
        .defer(decode(&body, 7), &routes, &executor, &writer, &metrics)
        .is_ok());
    let admitted = tokio::time::timeout(std::time::Duration::from_secs(5), ready.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(admitted.frame.header.corr, 7);
    let payload = serde_json::to_vec(&json!({"text":"result".repeat(32768)})).unwrap();
    let frame = Frame::build(
        FrameType::Response,
        control_flags(),
        42,
        1,
        7,
        payload.clone(),
    )
    .unwrap();
    send_reliable_writer_frame(&writer, &metrics, frame, "copy work test")
        .await
        .unwrap();
    let reply = tokio::time::timeout(std::time::Duration::from_secs(5), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reply.body(), payload);
    // After the proxy forwards the response, a separate SQLite connection
    // must see its committed ledger result. Merely scheduling that write
    // could lose an already visible result if the process crashes first.
    let conn = crate::db::open(&path).unwrap();
    let row = ledger::get(&conn, &key).unwrap().unwrap();
    assert_eq!(row.state, State::Settled);
    use sha2::Digest;
    let canonical = format!(
        r#"{{"arguments":{{"filePath":"{}"}},"name":"read","schema_pin":null}}"#,
        "r".repeat(32768)
    );
    let digest = format!("{:x}", sha2::Sha256::digest(canonical.as_bytes()));
    assert_eq!(row.digest, digest);
    assert_eq!(row.frame.unwrap().body, payload);
    let first = KEYED_COPY_BYTES.with(std::cell::Cell::get);
    eprintln!(
        "keyed first copy_bytes={first:?} response_bytes={}",
        payload.len()
    );
    let mut repeat_copies = Vec::new();
    for (label, corr, request_body) in [
        ("replay", 8, body.clone()),
        (
            "conflict",
            9,
            json!({"name":"read", "arguments":{"filePath":"different"}, "call_key":"copy-key"}),
        ),
    ] {
        KEYED_COPY_BYTES.with(|work| work.set([0; 3]));
        assert!(edge
            .defer(
                decode(&request_body, corr),
                &routes,
                &executor,
                &writer,
                &metrics
            )
            .is_ok());
        let replay = tokio::time::timeout(std::time::Duration::from_secs(5), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(replay.header.corr, corr);
        assert!(ready.try_recv().is_err());
        let copies = KEYED_COPY_BYTES.with(std::cell::Cell::get);
        eprintln!("keyed {label} copy_bytes={copies:?}");
        repeat_copies.push((
            label,
            copies,
            serde_json::to_vec(&request_body).unwrap().len(),
        ));
    }
    KEYED_COPY_BYTES.with(|work| work.set([0; 3]));
    let keyless_body = json!({"name":"read", "arguments":{"filePath":"r".repeat(32768)}});
    assert!(edge
        .defer(
            decode(&keyless_body, 10),
            &routes,
            &executor,
            &writer,
            &metrics
        )
        .is_err());
    let keyless = KEYED_COPY_BYTES.with(std::cell::Cell::get);
    eprintln!("keyless copy_bytes={keyless:?}");
    KEYED_COPY_BYTES.with(|work| work.set([0; 3]));
    let write = json!({"name":"write", "arguments":{"filePath":"file.rs", "content":"x".repeat(32768)}, "call_key":"write-copy-key"});
    assert!(edge
        .defer(decode(&write, 11), &routes, &executor, &writer, &metrics)
        .is_ok());
    tokio::time::timeout(std::time::Duration::from_secs(5), ready.recv())
        .await
        .unwrap()
        .unwrap();
    send_reliable_writer_frame(
        &writer,
        &metrics,
        Frame::build(
            FrameType::Response,
            control_flags(),
            42,
            1,
            11,
            payload.clone(),
        )
        .unwrap(),
        "write copy test",
    )
    .await
    .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    let write_copies = KEYED_COPY_BYTES.with(std::cell::Cell::get);
    eprintln!("keyed write copy_bytes={write_copies:?}");
    assert_eq!(
        first,
        [serde_json::to_vec(&body).unwrap().len(), 0, payload.len()]
    );
    assert_eq!(
        write_copies,
        [serde_json::to_vec(&write).unwrap().len(), 0, payload.len()]
    );
    assert_eq!(
        keyless,
        [serde_json::to_vec(&keyless_body).unwrap().len(), 0, 0],
        "keyless"
    );
    for (label, copies, envelope_bytes) in repeat_copies {
        assert_eq!(copies, [envelope_bytes, 0, 0], "{label}");
    }
    proxy.abort();
}

fn request() -> Frame {
    Frame::build(FrameType::Request, control_flags(), 42, 1, 7, Vec::new()).unwrap()
}

fn key() -> Key {
    Key {
        carrier: "first-party".into(),
        call_key: "repeat".into(),
    }
}

fn yield_admission_request(corr: u64, body: Value) -> crate::subc::DecodedFrame {
    crate::subc::DecodedFrame {
        parsed_body: Default::default(),
        confinement: None,
        launch_restore: None,
        codemode_policies: None,
        frame: Frame::build(
            FrameType::Request,
            control_flags(),
            42,
            1,
            corr,
            serde_json::to_vec(&body).unwrap(),
        )
        .unwrap(),
        phase_trace: crate::run_tool_call::PhaseTrace::new(Instant::now()),
    }
}

#[tokio::test]
async fn runner_restart_yield_waits_for_call_ledger_admission() {
    crate::subc::lower_hooks::register();
    use crate::subc::*;
    let (dir, root) = test_support::test_root("yield-during-admission");
    let ctx = test_support::test_ctx();
    ctx.set_db(std::sync::Arc::new(std::sync::Mutex::new(
        crate::db::open(&dir.path().join("aft.db")).unwrap(),
    )));
    let executor = std::sync::Arc::new(crate::context::Executor::new());
    executor.register_actor(root.clone(), ctx.clone());
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let blocked = executor.submit_async(
        root.clone(),
        crate::executor::Lane::CallLedger,
        "block-yield-admission".into(),
        Box::new(move |_| {
            started_tx.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            crate::protocol::Response::success("block-yield-admission", json!({}))
        }),
    );
    started_rx.await.unwrap();
    let mut identity = test_support::route_identity_with_harness(
        &root,
        "session",
        BindTrust::FirstParty,
        "runner",
    );
    let data = std::sync::Arc::get_mut(&mut identity.0).unwrap();
    data.role = RouteRole::ToolProviderV1;
    data.call_yield = true;
    data.held_reply = true;
    data.tool_result_body = true;
    let route = route_key(42, 1);
    let key = LedgerEdge::key(&identity, "admission-watch");
    let routes = std::collections::HashMap::from([(route, identity)]);
    // This test holds admission on purpose. On a loaded CI runner more than
    // the production one-second wait can pass between the yield and the
    // checks below, and the yield would then be answered by design.
    let (edge, mut ready) = LedgerEdge::new_with_yield_admission_wait(Duration::from_secs(30));
    let (writer, mut receiver) = tokio::sync::mpsc::channel(10);
    let metrics = std::sync::Arc::new(DispatchPathMetrics::new());
    let signal = metrics.watch_yields.register(route, 7, None);
    crate::tools_test_support::install_watch_wait_fixture(
        &signal,
        crate::commands::bash_watch::restart::WatchWait::new(
            ctx.clone(),
            crate::protocol::RawRequest {
                id: "7".into(),
                command: "bash_watch".into(),
                session_id: Some("session".into()),
                params: json!({"task_id":"pending-watch", "timeout_ms":10000}),
                lsp_hints: None,
            },
            crate::blocking_wait::ReplyBudget::new(Instant::now(), None),
            10000,
        ),
    );
    let watch = yield_admission_request(
        7,
        json!({"name":"bash_watch", "preset":"worker", "call_key":key.call_key, "arguments":{"taskId":"pending-watch", "timeoutMs":10000}}),
    );
    edge.note_received(&watch, &routes);
    assert!(edge.calls.lock().unwrap().is_empty());
    assert!(ready.try_recv().is_err());
    let sent = Instant::now();
    assert!(edge.defer(
        yield_admission_request(8, json!({"name":"tool.yield", "arguments":{"call_key":key.call_key, "reason":"runner_restart"}})),
        &routes, &executor, &writer, &metrics,
    ).is_ok());
    assert!(
        tokio::time::timeout(Duration::from_millis(20), receiver.recv())
            .await
            .is_err(),
        "a received call must not answer unknown_call while its admission is blocked"
    );
    assert!(edge
        .defer(watch, &routes, &executor, &writer, &metrics)
        .is_ok());
    assert!(
        tokio::time::timeout(Duration::from_millis(20), receiver.recv())
            .await
            .is_err(),
        "the same yield must stay pending across policy and ledger admission waits"
    );
    release_tx.send(()).unwrap();
    blocked.await.unwrap();
    let admitted = tokio::time::timeout(Duration::from_secs(5), ready.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(admitted.frame.header.corr, 7);
    let mut held = false;
    let mut accepted = false;
    for _ in 0..2 {
        let frame = tokio::time::timeout(Duration::from_secs(5), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        let body: Value = serde_json::from_slice(&frame.body).unwrap();
        match frame.header.corr {
            7 => {
                assert_eq!(body["held"], json!({"reason":"running", "yielded":true}));
                held = true;
            }
            8 => {
                assert_eq!(body, json!({"answer":"accepted"}));
                accepted = true;
            }
            other => panic!("unexpected response corr={other}: {body}"),
        }
    }
    assert!(held && accepted);
    assert!(sent.elapsed() < Duration::from_secs(5));
    assert_eq!(
        crate::db::call_ledger::get(&ctx.db().unwrap().lock().unwrap(), &key)
            .unwrap()
            .unwrap()
            .state,
        crate::db::call_ledger::State::DispatchStarted
    );
    assert!(crate::commands::bash_watch::restart::watch_finished(
        &signal,
        &crate::protocol::Response::success(
            "7",
            json!({"task_id":"pending-watch", "output":"watch completed", "status":"completed"})
        )
    ));
    assert_eq!(
        crate::db::call_ledger::get(&ctx.db().unwrap().lock().unwrap(), &key)
            .unwrap()
            .unwrap()
            .state,
        crate::db::call_ledger::State::Settled
    );
}

#[tokio::test]
async fn runner_restart_yield_bounds_admission_wait_and_handles_completion_before_reply() {
    use crate::subc::*;
    let (_dir, root) = test_support::test_root("yield-admission-bounds");
    for completed in [false, true] {
        let mut identity = test_support::route_identity(&root, "session");
        let data = std::sync::Arc::get_mut(&mut identity.0).unwrap();
        data.role = RouteRole::ToolProviderV1;
        data.call_yield = true;
        let key = LedgerEdge::key(&identity, "pending-watch");
        let (edge, _) = LedgerEdge::new();
        let request = yield_admission_request(
            7,
            json!({"name":"bash_watch", "call_key":key.call_key, "arguments":{"taskId":"pending-watch"}}),
        );
        edge.note_received(
            &request,
            &std::collections::HashMap::from([(route_key(42, 1), identity.clone())]),
        );
        assert!(edge.held_since().is_empty());
        assert!(edge.drain_for_module_drain().unwrap().is_empty());
        let metrics = std::sync::Arc::new(DispatchPathMetrics::new());
        let (writer, mut receiver) = tokio::sync::mpsc::channel(10);
        let body = json!({"name":"tool.yield", "arguments":{"call_key":key.call_key, "reason":"runner_restart"}});
        let executor = std::sync::Arc::new(crate::context::Executor::new());
        let sent = Instant::now();
        edge.call_yield(
            yield_admission_request(8, body.clone()),
            &body,
            &identity,
            &executor,
            &writer,
            &metrics,
        );
        if completed {
            // Admission and completion can both happen before the waiter
            // first polls. Its subscription must retain that notification.
            let pending = edge
                .received
                .lock()
                .unwrap()
                .remove(&(route_key(42, 1), 7))
                .unwrap();
            pending.live.send_replace(true);
        }
        let frame = tokio::time::timeout(Duration::from_secs(30), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&frame.body).unwrap(),
            json!({"answer":"not_yieldable", "reason":"not_waiting"}),
            "completed={completed}"
        );
        assert!(sent.elapsed() < Duration::from_secs(3));
        if !completed {
            let pending = edge.admission_for_yield(route_key(42, 1), &key).unwrap();
            assert!(edge.unrouted_shells(&Default::default()).is_empty());
            assert!(edge.received.lock().unwrap().is_empty());
            assert!(
                pending.has_changed().is_err(),
                "retired routes must drop their observation senders"
            );
        }
        let unknown = json!({"name":"tool.yield", "arguments":{"call_key":"never-received", "reason":"runner_restart"}});
        edge.call_yield(
            yield_admission_request(9, unknown.clone()),
            &unknown,
            &identity,
            &executor,
            &writer,
            &metrics,
        );
        let frame = tokio::time::timeout(Duration::from_secs(30), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&frame.body).unwrap(),
            json!({"answer":"unknown_call"})
        );
    }
}

#[tokio::test]
async fn drained_ledger_admission_never_dispatches_and_settles_not_started() {
    use crate::subc::*;
    let (_dir, root) = test_support::test_root("drained-ledger-admission");
    let ctx = test_support::test_ctx();
    ctx.set_db(std::sync::Arc::new(std::sync::Mutex::new(
        crate::db::open(&_dir.path().join("aft.db")).unwrap(),
    )));
    assert!(ctx.db().is_some());
    let executor = std::sync::Arc::new(crate::context::Executor::new());
    executor.register_actor(root.clone(), ctx.clone());
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let held = executor.submit_async(
        root.clone(),
        crate::executor::Lane::CallLedger,
        "held-admission-lane".into(),
        Box::new(move |_| {
            started_tx.send(()).unwrap();
            release_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            crate::protocol::Response::success("held-admission-lane", json!({}))
        }),
    );
    started_rx.await.unwrap();
    let mut identity = test_support::route_identity(&root, "session");
    std::sync::Arc::get_mut(&mut identity.0).unwrap().role = RouteRole::ToolProviderV1;
    let routes = std::collections::HashMap::from([(route_key(42, 1), identity)]);
    let (edge, mut ready) = LedgerEdge::new();
    let decoded = DecodedFrame {
        parsed_body: Default::default(),
        confinement: None, launch_restore: None, codemode_policies: None,
        frame: Frame::build(FrameType::Request, control_flags(), 42, 1, 7, serde_json::to_vec(&json!({"name":"read", "arguments":{"filePath":"README.md"}, "call_key":"drain-key"})).unwrap()).unwrap(),
        phase_trace: PhaseTrace::new(std::time::Instant::now()),
    };
    let (writer, mut receiver) = tokio::sync::mpsc::channel(10);
    assert!(edge
        .defer(
            decoded,
            &routes,
            &executor,
            &writer,
            &std::sync::Arc::new(DispatchPathMetrics::new())
        )
        .is_ok());
    assert_eq!(edge.drain_for_module_drain().unwrap().len(), 1);
    release_tx.send(()).unwrap();
    held.await.unwrap();
    let key = LedgerEdge::key(routes.get(&route_key(42, 1)).unwrap(), "drain-key");
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let row = {
                let db = ctx.db().unwrap();
                let conn = db.lock().unwrap();
                crate::db::call_ledger::get(&conn, &key).unwrap()
            };
            if row.is_some_and(|row| {
                row.state == crate::db::call_ledger::State::Settled
                    && row.outcome.as_deref() == Some("not_started")
            }) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(ready.try_recv().is_err());
    assert!(receiver.try_recv().is_err());
    assert!(edge.calls.lock().unwrap().is_empty());
}

#[test]
fn keyed_admission_sweeps_are_coalesced_per_root_and_keep_targeted_expiry() {
    let (_dir, root) = crate::subc::test_support::test_root("sweep-rate");
    let (edge, _) = LedgerEdge::new();
    let now = std::time::Instant::now();
    assert!(edge.sweep_due(&root, now));
    assert!(!edge.sweep_due(&root, now));
    assert!(edge.sweep_due(&root, now + crate::subc::DRAIN_TICK_PERIOD));
    let admission = include_str!("../../../../src/subc/tool_provider/ledger_admission.rs");
    let targeted_expiry = admission.find("ledger::reduce_expired").unwrap();
    let decide = admission.find("ledger::admit_or_probe").unwrap();
    assert!(targeted_expiry < decide);
}

#[test]
fn module_drain_counts_and_claims_ledger_admission_terminal_once() {
    let (edge, _) = LedgerEdge::new();
    let cancel = PersistentCancelSignal::new();
    let terminal_claim = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    edge.waiting.lock().unwrap().insert(
        (route_key(42, 1), 7),
        LedgerWait {
            admission: crate::subc::AdmissionWait::from_decoded(
                &crate::subc::DecodedFrame {
                    parsed_body: Default::default(),
                    confinement: None,
                    launch_restore: None,
                    codemode_policies: None,
                    frame: request(),
                    phase_trace: crate::run_tool_call::PhaseTrace::new(std::time::Instant::now()),
                },
                "read",
            ),
            cancel: cancel.clone(),
            terminal_claim: terminal_claim.clone(),
            undispatched: None,
            attached_repeat: false,
            stop_report: None,
        },
    );
    let census = crate::subc::drain::held_request_census(
        &std::sync::Arc::default(),
        &crate::subc::PendingSubcResponses::default(),
        &crate::subc::DispatchPathMetrics::new(),
        &Default::default(),
        &Default::default(),
        &Default::default(),
        0,
        &crate::subc::persistence::DatabaseWaits::default(),
        &edge,
    );
    assert_eq!(census.total(), 1);
    let frames = edge.drain_for_module_drain().unwrap();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].header.corr, 7);
    assert!(cancel.is_cancelled());
    assert!(terminal_claim.load(std::sync::atomic::Ordering::SeqCst));
    assert!(!edge.has_waiting(&request()));
    assert!(edge.drain_for_module_drain().unwrap().is_empty());
}

#[test]
fn missing_recorded_terminal_retires_attachment_with_unknown_retention() {
    let (edge, _) = LedgerEdge::new();
    edge.waiting.lock().unwrap().insert(
        (route_key(42, 1), 7),
        LedgerWait {
            admission: crate::subc::AdmissionWait::from_decoded(
                &crate::subc::DecodedFrame {
                    parsed_body: Default::default(),
                    confinement: None,
                    launch_restore: None,
                    codemode_policies: None,
                    frame: request(),
                    phase_trace: crate::run_tool_call::PhaseTrace::new(std::time::Instant::now()),
                },
                "read",
            ),
            cancel: PersistentCancelSignal::new(),
            terminal_claim: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            undispatched: None,
            attached_repeat: false,
            stop_report: None,
        },
    );
    let frame = edge
        .finish_recorded_result(&request(), &key(), None)
        .unwrap();
    assert!(edge.waiting.lock().unwrap().is_empty());
    assert_eq!(frame.header.corr, 7);
    assert_eq!(frame.header.ty, FrameType::Error);
    let body: Value = serde_json::from_slice(&frame.body).unwrap();
    assert_eq!(body["code"], "result_not_retained");
    assert_eq!(body["detail"]["outcome"], "unknown");
}

#[test]
fn ledger_admission_refusal_uses_the_called_tools_formatter() {
    let call = serde_json::from_value(serde_json::json!({"name":"search","arguments":{}})).unwrap();
    let result = ledger_refusal_result(
        &call,
        crate::protocol::Response::error("call", "database_unavailable", "ledger offline"),
        std::path::Path::new("."),
    );
    assert_eq!(
        result.text,
        "semantic_search: database_unavailable — ledger offline"
    );
}

#[cfg(test)]
#[cfg(not(windows))]
use aft_engine::test_bridge::bash_remote::PersistedTaskTestExt as _;
