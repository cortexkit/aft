//! Deferred response scheduling, terminal delivery, and cancellation tests.

use super::test_support::*;
use super::*;

#[test]
fn test_context_checkpoint_locks_are_independent() {
    let first = test_ctx();
    let second = test_ctx();
    assert_ne!(first.storage_dir(), second.storage_dir());
    let lock_path = first.checkpoint().lock().lock_path_for_test().to_path_buf();
    std::fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
    let held = crate::fs_lock::try_acquire(&lock_path, Duration::from_secs(1))
        .expect("hold the first context's checkpoint lock");
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        tx.send(second.checkpoint().lock().list("isolation"))
            .unwrap();
    });
    let result = rx.recv_timeout(Duration::from_secs(30));
    // Release before joining so a shared-lock regression fails instead of
    // waiting for the checkpoint store's full lock timeout.
    drop(held);
    worker.join().unwrap();
    assert!(result
        .expect("another context's checkpoint list must not wait for the held lock")
        .expect("list the second context's checkpoints")
        .is_empty());
}

fn inspect_request(id: &str) -> RawRequest {
    serde_json::from_value(json!({ "id": id, "command": "inspect" })).expect("inspect request")
}

// How long these tests wait for something that must happen: a job to
// start, reach a gate or leave the executor lane. It only bounds a hang;
// hosted runners can take seconds, so it never measures speed.
const DEFERRED_TEST_WATCHDOG: Duration = Duration::from_secs(30);

fn submit_deferred_inspect_setup(
    executor: &Arc<Executor>,
    root: &ProjectRootId,
    ctx: &Arc<AppContext>,
    request_id: &str,
) -> (PendingResponse, JobCancellation) {
    submit_deferred_inspect_setup_with_clock(executor, root, ctx, request_id, Instant::now)
}

fn submit_deferred_inspect_setup_with_clock(
    executor: &Arc<Executor>,
    root: &ProjectRootId,
    ctx: &Arc<AppContext>,
    request_id: &str,
    now: impl Fn() -> Instant + Send + 'static,
) -> (PendingResponse, JobCancellation) {
    let (pending_tx, pending_rx) = std::sync::mpsc::sync_channel(1);
    let request = inspect_request(request_id);
    let inspect_ctx = Arc::clone(ctx);
    let (_rx, cancellation) = executor.submit_cancellable_async(
        root.clone(),
        Lane::SerialLspStatus,
        request_id.to_string(),
        Box::new(move |_| {
            let DispatchOutcome::Deferred(pending) = crate::tools_test_support::inspect_with_clock(
                &request,
                inspect_ctx,
                true,
                None,
                now,
            ) else {
                panic!("inspect setup must defer")
            };
            pending_tx.send(pending).expect("send pending inspect");
            Response::success("inspect-setup", json!({}))
        }),
    );
    let pending = pending_rx
        .recv_timeout(DEFERRED_TEST_WATCHDOG)
        .expect("inspect setup leaves the executor lane");
    let deadline = Instant::now() + DEFERRED_TEST_WATCHDOG;
    while !executor.actor_is_idle(root) {
        assert!(
            Instant::now() < deadline,
            "inspect setup kept lane counters live"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    (pending, cancellation)
}

fn wait_for_inspect_terminal(pending: &mut PendingResponse, ctx: &AppContext) -> Response {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(response) = (pending.poll)(ctx) {
            return response;
        }
        assert!(Instant::now() < deadline, "inspect terminal timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn wait_for_deferred_inspect_cleanup(ctx: &AppContext, request_id: &str) {
    // A pending callback can acknowledge cancellation before the worker
    // observes it. The worker drops its root permit before its restriction
    // guard, so guard removal is the teardown barrier, not the terminal reply.
    let deadline = Instant::now() + Duration::from_secs(30);
    while ctx.request_force_restrict(request_id) {
        assert!(
            Instant::now() < deadline,
            "detached force-restrict guard leaked"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        crate::tools_test_support::deferred_inspect_root_count_for_test(ctx),
        0
    );
}

fn cold_navigation_context(root: &Path) -> (Arc<AppContext>, PathBuf) {
    let source_dir = root.join("src");
    std::fs::create_dir_all(&source_dir).expect("create source dir");
    std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"fixture\"\n")
        .expect("write Cargo manifest");
    let source = source_dir.join("main.rs");
    std::fs::write(&source, "fn main() {}\n").expect("write source");
    let binary = root.join("cold-navigation-server");
    std::fs::write(&binary, b"fixture").expect("write server placeholder");

    let ctx = inspect_context(root);
    ctx.lsp()
        .override_binary(crate::lsp::registry::ServerKind::Rust, binary);
    (ctx, source)
}

fn navigation_request(id: &str, source: &Path) -> RawRequest {
    serde_json::from_value(json!({
        "id": id,
        "command": "lsp_hover",
        "file": source.display().to_string(),
        "line": 1,
        "character": 1,
    }))
    .expect("navigation request")
}

// Bounds a stuck setup without measuring executor or detached worker scheduling speed.
const DEFERRED_NAVIGATION_SETUP_WATCHDOG: Duration = Duration::from_secs(30);

fn submit_deferred_navigation_setup(
    executor: &Arc<Executor>,
    root: &ProjectRootId,
    ctx: &Arc<AppContext>,
    source: &Path,
    request_id: &str,
) -> (PendingResponse, JobCancellation) {
    use crate::commands::lsp_navigation::handle_lsp_navigation_deferred_with_reply_deadline;

    let (pending_tx, pending_rx) = std::sync::mpsc::sync_channel(1);
    let request = navigation_request(request_id, source);
    let navigation_ctx = Arc::clone(ctx);
    let (_rx, cancellation) = executor.submit_cancellable_async(
        root.clone(),
        Lane::SerialLspStatus,
        request_id.to_string(),
        Box::new(move |_| {
            let pending = match handle_lsp_navigation_deferred_with_reply_deadline(
                &request,
                navigation_ctx,
                true,
                None,
            ) {
                DispatchOutcome::Deferred(pending) => pending,
                DispatchOutcome::Immediate(response) => {
                    panic!("cold navigation setup must defer, got Immediate({response:?})")
                }
            };
            pending_tx.send(pending).expect("send pending navigation");
            Response::success("navigation-setup", json!({}))
        }),
    );
    let pending = pending_rx
        .recv_timeout(DEFERRED_NAVIGATION_SETUP_WATCHDOG)
        .expect("navigation setup leaves the executor lane");
    let deadline = Instant::now() + DEFERRED_NAVIGATION_SETUP_WATCHDOG;
    while !executor.actor_is_idle(root) {
        assert!(
            Instant::now() < deadline,
            "navigation setup kept lane counters live"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    (pending, cancellation)
}

fn wait_for_navigation_terminal(pending: &mut PendingResponse, ctx: &AppContext) -> Response {
    // A hang watchdog like the setup wait above: the fake server's first
    // answer can take seconds on a slow hosted runner.
    let deadline = Instant::now() + DEFERRED_NAVIGATION_SETUP_WATCHDOG;
    loop {
        if let Some(response) = (pending.poll)(ctx) {
            return response;
        }
        assert!(Instant::now() < deadline, "navigation terminal timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn deferred_inspect_releases_lane_for_bind_and_mutation() {
    let _serial = crate::tools_test_support::deferred_inspect_test_lock();
    let executor = Arc::new(Executor::new());
    let (dir, root) = test_root("deferred-inspect-storm");
    std::fs::write(dir.path().join("README.md"), "# Fixture\n").expect("fixture");
    let ctx = inspect_context(dir.path());
    executor.register_actor(root.clone(), Arc::clone(&ctx));
    let (started_rx, release_tx) =
        crate::tools_test_support::install_deferred_inspect_stat_gate_for_test();
    let (mut pending, _cancellation) =
        submit_deferred_inspect_setup(&executor, &root, &ctx, "subc-inspect-storm");
    started_rx
        .recv_timeout(DEFERRED_TEST_WATCHDOG)
        .expect("deferred inspect body starts");

    for request_id in ["subc-bind-other-session", "subc-edit-other-session"] {
        let response = executor.submit(
            root.clone(),
            Lane::Mutating,
            request_id.to_string(),
            Box::new(move |_| Response::success(request_id, json!({ "admitted": true }))),
        );
        assert!(
            response
                .recv_timeout(DEFERRED_TEST_WATCHDOG)
                .expect("writer admits while inspect remains deferred")
                .success
        );
    }
    assert_eq!(
        crate::tools_test_support::deferred_inspect_root_count_for_test(&ctx),
        1,
        "writer admissions must not finish the detached inspect"
    );

    release_tx.send(()).expect("release inspect body");
    let terminal = wait_for_inspect_terminal(&mut pending, &ctx);
    assert!(
        terminal.data.get("inspect_terminal").is_some(),
        "inspect must still produce its terminal: {:?}",
        terminal.data
    );
}

#[test]
fn bounded_scoped_inspect_abandoned_discovery_releases_reader_for_rebind() {
    let executor = Arc::new(Executor::new());
    let (dir, root) = test_root("inspect-abandoned-discovery");
    std::fs::write(dir.path().join("README.md"), "# Fixture\n").unwrap();
    let ctx = inspect_context(dir.path());
    executor.register_actor(root.clone(), ctx.clone());
    let held_manager = ctx.lsp();
    let inspect_ctx = ctx.clone();
    let (pending_tx, pending_rx) = std::sync::mpsc::sync_channel(1);
    let (_reply, cancellation) = executor.submit_tool_call_cancellable_async(
        root.clone(),
        Lane::SerialLspStatus,
        "inspect-abandoned-discovery".into(),
        "inspect",
        Box::new(move |_| {
            let request = serde_json::from_value(json!({
                "id": "inspect-abandoned-discovery", "command": "inspect",
                "scope": "README.md", "sections": "diagnostics"
            }))
            .unwrap();
            let DispatchOutcome::Deferred(pending) =
                crate::commands::inspect::handle_inspect_deferred(&request, inspect_ctx)
            else {
                panic!("inspect must defer")
            };
            pending_tx.send(pending).unwrap();
            Response::success("inspect-abandoned-discovery", json!({}))
        }),
    );
    let pending = pending_rx.recv_timeout(Duration::from_secs(30));
    if pending.is_err() {
        drop(held_manager);
        panic!("inspect discovery kept the executor reader while waiting for the LSP manager");
    }
    let mut pending = pending.unwrap();
    // Both route abandonment and CANCEL reach this same cancellation token.
    executor.cancel_job(&root, &cancellation);
    let deadline = Instant::now() + Duration::from_secs(30);
    let terminal = loop {
        if let Some(response) = (pending.poll)(&ctx) {
            break response;
        }
        assert!(
            Instant::now() < deadline,
            "cancelled discovery did not stop"
        );
        std::thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(terminal.data["inspect_terminal"], "interrupted");
    let bind = executor.submit(
        root,
        Lane::Mutating,
        "subc-bind-after-abandoned-discovery".into(),
        Box::new(|_| Response::success("subc-bind-after-abandoned-discovery", json!({}))),
    );
    assert!(
        bind.recv_timeout(Duration::from_secs(30))
            .expect("the released request no longer holds an executor reader")
            .success
    );
    drop(held_manager);
}

#[test]
fn deferred_inspect_honors_the_shared_request_deadline() {
    let _serial = crate::tools_test_support::deferred_inspect_test_lock();
    let executor = Arc::new(Executor::new());
    let (dir, root) = test_root("deferred-inspect-deadline");
    std::fs::write(dir.path().join("README.md"), "# Fixture\n").expect("fixture");
    let ctx = inspect_context_with_timeout(dir.path(), Some(10_000));
    executor.register_actor(root.clone(), Arc::clone(&ctx));
    let (started_rx, _release_tx) =
        crate::tools_test_support::install_deferred_inspect_body_gate_for_request_for_test(
            "subc-inspect-deadline",
        );
    let started = Instant::now();
    let clock = Arc::new(StdMutex::new(started));
    let now = Arc::clone(&clock);
    let (mut pending, cancellation) = submit_deferred_inspect_setup_with_clock(
        &executor,
        &root,
        &ctx,
        "subc-inspect-deadline",
        move || *now.lock().expect("inspect test clock"),
    );
    started_rx
        .recv_timeout(DEFERRED_TEST_WATCHDOG)
        .expect("deferred inspect body starts");

    assert_eq!(pending.poll_interval(), Some(Duration::from_millis(50)));
    assert!((pending.poll)(&ctx).is_none());
    assert!(ctx.request_force_restrict("subc-inspect-deadline"));
    // The 10s request budget reserves 5s for replying. Exhausting work
    // returns incomplete analysis, not a failed phase or clean zero counts.
    *clock.lock().expect("inspect test clock") = started + Duration::from_secs(5);
    let terminal = (pending.poll)(&ctx).expect("held inspect must answer at its work deadline");
    assert!(terminal.success, "{terminal:?}");
    assert_eq!(terminal.data["inspect_terminal"], "partial");
    assert_eq!(terminal.data["complete"], false);
    assert_eq!(terminal.data["summary"]["dead_code"]["complete"], false);
    assert!(terminal.data["summary"]["dead_code"].get("count").is_none());
    let text = terminal.data["text"].as_str().unwrap();
    assert!(
        text.lines()
            .any(|line| line == "- Dead code: didn't finish this time. Retry."),
        "{text}"
    );
    assert!(
        terminal.data["summary"]["dead_code"]["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|gap| { gap["reason"] == "analysis did not finish within its wait budget" }),
        "{terminal:?}"
    );
    assert!(cancellation.cancel_requested_before_commit());
    assert!((pending.poll)(&ctx).is_none(), "only one terminal reply");
    wait_for_deferred_inspect_cleanup(&ctx, "subc-inspect-deadline");
}

#[test]
fn deferred_navigation_worker_keeps_the_admitted_config() {
    let _serial = crate::tools_test_support::deferred_navigation_test_lock();
    let executor = Arc::new(Executor::new());
    let (dir, root) = test_root("deferred-navigation-admitted-config");
    let (ctx, source) = cold_navigation_context(dir.path());
    assert_eq!(
        ctx.config().file_access.outside_project,
        aft_base::config::OutsideProject::AskToChange
    );
    executor.register_actor(root.clone(), Arc::clone(&ctx));
    let (started_rx, release_tx) =
        crate::tools_test_support::install_deferred_navigation_gate_for_test();
    let _ = crate::tools_test_support::take_deferred_navigation_seen_restrict_for_test();
    let (mut pending, cancellation) = submit_deferred_navigation_setup(
        &executor,
        &root,
        &ctx,
        &source,
        "subc-navigation-admitted-config",
    );
    started_rx
        .recv_timeout(DEFERRED_TEST_WATCHDOG)
        .expect("detached navigation reaches its gate");

    // A live config reload publishes after admission, before the worker
    // reads its config.
    ctx.update_config(|config| {
        config.file_access.outside_project = aft_base::config::OutsideProject::Refuse
    });
    release_tx.send(()).expect("release navigation");
    let deadline = Instant::now() + Duration::from_secs(15);
    let seen = loop {
        if let Some(seen) =
            crate::tools_test_support::take_deferred_navigation_seen_restrict_for_test()
        {
            break seen;
        }
        assert!(Instant::now() < deadline, "worker never read its config");
        std::thread::sleep(Duration::from_millis(5));
    };
    cancellation.request_cancel();
    let _ = wait_for_navigation_terminal(&mut pending, &ctx);

    assert!(
        !seen,
        "the worker must finish on the config its request was admitted with"
    );
}

#[test]
fn deferred_cold_navigation_releases_lsp_lane_for_reads_and_mutation() {
    let _serial = crate::tools_test_support::deferred_navigation_test_lock();
    let executor = Arc::new(Executor::new());
    let (dir, root) = test_root("deferred-cold-navigation");
    let (ctx, source) = cold_navigation_context(dir.path());
    executor.register_actor(root.clone(), Arc::clone(&ctx));
    let (started_rx, _release_tx) =
        crate::tools_test_support::install_deferred_navigation_gate_for_test();
    let (mut pending, cancellation) =
        submit_deferred_navigation_setup(&executor, &root, &ctx, &source, "subc-cold-navigation");
    started_rx
        .recv_timeout(DEFERRED_TEST_WATCHDOG)
        .expect("detached navigation reaches its cold-start gate");

    for (lane, request_id) in [
        (Lane::PureRead, "subc-navigation-read"),
        (Lane::Mutating, "subc-navigation-write"),
    ] {
        let response = executor.submit(
            root.clone(),
            lane,
            request_id.to_string(),
            Box::new(move |_| Response::success(request_id, json!({ "admitted": true }))),
        );
        assert!(
            response
                .recv_timeout(DEFERRED_TEST_WATCHDOG)
                .expect("unrelated work admits while navigation remains deferred")
                .success
        );
    }
    assert_eq!(
        crate::tools_test_support::deferred_navigation_worker_count_for_test(),
        1,
        "lane admissions must not finish the detached navigation"
    );

    cancellation.request_cancel();
    let terminal = wait_for_navigation_terminal(&mut pending, &ctx);
    assert!(!terminal.success);
    let deadline = Instant::now() + Duration::from_secs(30);
    while crate::tools_test_support::deferred_navigation_worker_count_for_test() != 0 {
        assert!(
            Instant::now() < deadline,
            "cancelled navigation worker did not settle"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(executor.actor_is_idle(&root));
}

#[test]
fn cancelling_pending_navigation_removes_entry_without_reply() {
    let _serial = crate::tools_test_support::deferred_navigation_test_lock();
    let executor = Arc::new(Executor::new());
    let (dir, root) = test_root("cancelled-pending-navigation");
    let (ctx, source) = cold_navigation_context(dir.path());
    executor.register_actor(root.clone(), Arc::clone(&ctx));
    let (started_rx, _release_tx) =
        crate::tools_test_support::install_deferred_navigation_gate_for_test();
    let (pending, _cancellation) =
        submit_deferred_navigation_setup(&executor, &root, &ctx, &source, "subc-cancel-navigation");
    started_rx
        .recv_timeout(DEFERRED_TEST_WATCHDOG)
        .expect("detached navigation reaches its cancellation gate");

    let route = RouteChannel {
        channel: 17,
        epoch: 1,
    };
    let mut registry = PendingSubcResponses::default();
    registry.register(PendingSubcResponse {
        custody_identity: None,
        io_budget: None,
        route,
        corr: 71,
        flags: Flags::new(false, Priority::Passive, false),
        ver: PROTOCOL_VERSION,
        root: root.clone(),
        session_id: "navigation-cancel-session".to_string(),
        bare_name: "lsp_hover".to_string(),
        watch: None,
        ledger_key: None,
        format_context: crate::subc_format::FormatContext::from_tool_call(
            "lsp_hover",
            &json!({}),
            dir.path(),
        ),
        bind_trust: BindTrust::FirstParty,
        pending,
        surface_downgraded: false,
        phase_trace: PhaseTrace::new(Instant::now()),
        held_since: Instant::now(),
    });

    assert!(registry.cancel_request(route, 71));
    assert!(registry.is_empty());
    let deadline = Instant::now() + Duration::from_secs(30);
    while crate::tools_test_support::deferred_navigation_worker_count_for_test() != 0 {
        assert!(
            Instant::now() < deadline,
            "pending cancellation did not settle the detached worker"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        registry.poll_ready(executor.as_ref()).is_empty(),
        "a cancelled navigation must not leak a reply"
    );
}

#[tokio::test]
async fn deferred_navigation_producer_notifies_completion() {
    let _serial = crate::tools_test_support::deferred_navigation_test_lock();
    let (dir, _) = test_root("navigation-producer-wake");
    let (ctx, source) = cold_navigation_context(dir.path());
    let (started_rx, release_tx) =
        crate::tools_test_support::install_deferred_navigation_gate_for_test();
    let wake = crate::pending_response::DeferredResponseWake::default();
    let _scope = wake.install();
    let DispatchOutcome::Deferred(mut pending) =
        crate::commands::lsp_navigation::handle_lsp_navigation_deferred_with_reply_deadline(
            &navigation_request("nav-wake", &source),
            Arc::clone(&ctx),
            true,
            None,
        )
    else {
        panic!("cold navigation must defer")
    };
    started_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("producer starts");
    pending.cancellation.as_ref().unwrap().request_cancel();
    // Cancellation may unblock the navigation worker before this test sends
    // on release_tx; the worker may already have dropped the release receiver.
    let _ = release_tx.send(());
    tokio::time::timeout(Duration::from_secs(30), wake.notified())
        .await
        .expect("navigation completion wake");
    assert_eq!(wake.generation(), 1);
    assert!(
        !(pending.poll)(&ctx)
            .expect("terminal ready before wake")
            .success
    );
}

#[tokio::test]
async fn deferred_inspect_producer_notifies_completion() {
    let _serial = crate::tools_test_support::deferred_inspect_test_lock();
    let (dir, _) = test_root("inspect-producer-wake");
    std::fs::write(dir.path().join("README.md"), "# Fixture\n").unwrap();
    let ctx = inspect_context(dir.path());
    let (started_rx, release_tx) =
        crate::tools_test_support::install_deferred_inspect_stat_gate_for_test();
    let wake = crate::pending_response::DeferredResponseWake::default();
    let _scope = wake.install();
    let DispatchOutcome::Deferred(mut pending) =
        crate::commands::inspect::handle_inspect_deferred_with_reply_deadline(
            &inspect_request("inspect-wake"),
            Arc::clone(&ctx),
            true,
            None,
            None,
        )
    else {
        panic!("inspect must defer")
    };
    started_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("producer starts");
    release_tx.send(()).expect("release producer");
    tokio::time::timeout(Duration::from_secs(30), wake.notified())
        .await
        .expect("inspect completion wake");
    assert_eq!(wake.generation(), 1);
    assert!((pending.poll)(&ctx)
        .expect("terminal ready before wake")
        .data
        .get("inspect_terminal")
        .is_some());
}

#[tokio::test]
async fn deferred_bash_watch_producer_notifies_completion() {
    use crate::bash_background::persistence::{create_task_layout, write_task_at, PersistedTask};
    use crate::protocol::BgTaskStatus;

    let (dir, _) = test_root("bash-watch-producer-wake");
    let session = "watch-session";
    let task_id = "bash-0123456789abcdef";
    let config = Config {
        project_root: Some(dir.path().to_path_buf()),
        storage_dir: Some(dir.path().to_path_buf()),
        ..Config::default()
    };
    let ctx = Arc::new(AppContext::from_app(crate::test_app(), config));
    let storage = crate::bash_background::task_storage_dir(&ctx);
    let task = create_task_layout(&storage, session, task_id).expect("task layout");
    let mut metadata = PersistedTask::starting(
        task_id.into(),
        session.into(),
        "echo watched-done".into(),
        dir.path().to_path_buf(),
        Some(dir.path().to_path_buf()),
        None,
        false,
        false,
    );
    metadata.mark_terminal(BgTaskStatus::Completed, Some(0), None);
    write_task_at(&task, &metadata).expect("terminal task");
    std::fs::write(&task.paths.stdout, "watched-done\n").expect("task stdout");
    std::fs::write(&task.paths.stderr, "").expect("task stderr");
    ctx.bash_background()
        .replay_session(&storage, session)
        .expect("restore terminal task");

    let request = serde_json::from_value(json!({
        "id": "watch-wake",
        "command": "bash_watch",
        "session_id": session,
        "task_id": task_id,
        "worker_session": true,
    }))
    .expect("watch request");
    let wake = crate::pending_response::DeferredResponseWake::default();
    let mut pending = {
        let _scope = wake.install();
        let DispatchOutcome::Deferred(pending) =
            crate::commands::bash_watch::handle_deferred(&request, Arc::clone(&ctx))
        else {
            panic!("bash watch must defer")
        };
        pending
    };
    // Await only the producer's wake, not a timer or registry poll: periodic
    // polling would hide a missing completion signal on an idle connection.
    tokio::time::timeout(Duration::from_secs(30), wake.notified())
        .await
        .expect("bash watch completion wake");
    assert_eq!(wake.generation(), 1);
    let response = (pending.poll)(&ctx).expect("terminal queued before wake");
    assert!(response.success, "{:?}", response.data);
    assert_eq!(response.data["status"], "completed");
    assert_eq!(response.data["waited"]["reason"], "exited");
    assert!((pending.poll)(&ctx).is_none(), "terminal is delivered once");
}

#[tokio::test]
async fn scoped_worker_watch_recovers_under_route_harness_before_replay() {
    scoped_worker_watch_case(false, false).await;
}

#[cfg(unix)]
#[tokio::test]
async fn queued_worker_watch_uses_envelope_client_deadline() {
    scoped_worker_watch_case(true, false).await;
}

#[cfg(unix)]
#[tokio::test]
async fn bash_conflict_hint_terminal_watch_only() {
    scoped_worker_watch_case(false, true).await;
}

async fn scoped_worker_watch_case(short_deadline: bool, conflict: bool) {
    use crate::bash_background::persistence::{create_task_layout, write_task_at, PersistedTask};
    let (dir, root) = test_root("scoped-watch-restart");
    let storage = dir.path().join("storage");
    let session = "alfonso:scoped-watch-worker";
    let task_id = "bash-0123456789abcdef";
    let task = create_task_layout(&storage.join("runner"), session, task_id).unwrap();
    let mut metadata = PersistedTask::starting(
        task_id.into(),
        session.into(),
        "exit 1".into(),
        root.as_path().into(),
        Some(root.as_path().into()),
        None,
        false,
        false,
    );
    metadata.harness = Some("runner".into());
    metadata.mark_terminal(crate::protocol::BgTaskStatus::Failed, Some(1), None);
    write_task_at(&task, &metadata).unwrap();
    let stdout = if conflict {
        "Auto-merging story.txt\nCONFLICT (content): Merge conflict in story.txt\n"
    } else {
        "scoped durable output\n"
    };
    let stderr = if conflict {
        "error: could not apply ecdfc5d... main edit\n"
    } else {
        ""
    };
    std::fs::write(&task.paths.stdout, stdout).unwrap();
    std::fs::write(&task.paths.stderr, stderr).unwrap();
    std::fs::write(&task.paths.exit, "1\n").unwrap();
    let ctx = Arc::new(AppContext::from_app(
        crate::test_app(),
        Config {
            project_root: Some(root.as_path().into()),
            storage_dir: Some(storage),
            // A different harness owns the root's latest config snapshot.
            harness: Some(crate::harness::Harness::Opencode),
            ..Config::default()
        },
    ));
    let executor = Arc::new(Executor::new());
    executor.register_actor(root.clone(), Arc::clone(&ctx));
    let identity = RouteIdentity::new(Arc::new(RouteIdentityData {
        output_scope: Default::default(),
        root: root.clone(),
        project_root: root.as_path().into(),
        harness: "runner".into(),
        session: session.into(),
        role: tool_provider::RouteRole::Legacy,
        trust: BindTrust::FirstParty,
        spawn_principal: AuthenticatedPrincipal::RouteBind {
            trust: crate::sandbox_spawn::PrincipalTrust::FirstParty,
            route_channel: 41,
            route_epoch: 1,
            project_root: root.as_path().into(),
            harness: "runner".into(),
            session_id: session.into(),
            principal_id: Some("reserved:broca".into()),
        },
        consumer_elicitation_capable: false,
        held_reply: false,
        held_update: false,
        call_keepalive: false,
        call_yield: false,
        held_release: false,
        tool_result_body: false,
        disabled_tools: Arc::new(vec![]),
        run_scope: OnceLock::new(),
        call_mode: subc_protocol::call_mode::CallMode::Classic,
        scope: Some(
            serde_json::from_value(json!({
                "owner": {"kind": "direct"}, "ref": "worker-scope", "scope_epoch": 1,
                "kind": "worker", "owner_authorized": true,
            }))
            .unwrap(),
        ),
        made_tool_call: AtomicBool::new(false),
        run_owner: None,
    }));
    let live_task = if short_deadline {
        ctx.update_config(|config| config.experimental_bash_background = true);
        let spawn = serde_json::from_value(json!({
            "id":"start-scoped-watch", "command":"bash", "session_id":session,
            "worker_session":true,
            "params":{"command":"sleep 10", "background":true, "timeout":10000},
        }))
        .unwrap();
        let launched = crate::sandbox_spawn::with_authenticated_principal(
            identity.spawn_principal.clone(),
            || crate::commands::bash::handle(&spawn, &ctx),
        );
        assert!(launched.success, "{launched:?}");
        Some(launched.data["task_id"].as_str().unwrap().to_string())
    } else {
        None
    };
    struct StopTask(
        crate::bash_background::BgTaskRegistry,
        Option<String>,
        String,
    );
    impl Drop for StopTask {
        fn drop(&mut self) {
            if let Some(task) = &self.1 {
                let _ = self.0.kill(task, &self.2);
            }
        }
    }
    let _stop = StopTask(
        ctx.bash_background().clone(),
        live_task.clone(),
        session.into(),
    );
    let task_id = live_task.as_deref().unwrap_or(task_id);
    let started = Instant::now();
    let received_at = if short_deadline {
        started - Duration::from_millis(400)
    } else {
        started
    };
    let mut body = json!({
        "name": "bash_watch", "preset": "worker",
        "arguments": {"taskId": task_id, "timeoutMs": 1_800_000},
    });
    if short_deadline {
        body["deadline_ms"] = json!(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64
                + 1_000
        );
    }
    let routes = HashMap::from([(route_key(41, 1), identity)]);
    let frame = Frame::build(
        FrameType::Request,
        control_flags(),
        41,
        1,
        7,
        serde_json::to_vec(&body).unwrap(),
    )
    .unwrap();
    let (writer, mut replies) = mpsc::channel(8);
    let (bash_tx, _bash_rx) = mpsc::channel(8);
    let (touch_tx, _touch_rx) = mpsc::channel(8);
    let (entries, mut deferred_rx) = mpsc::unbounded_channel();
    let deferred_tx = DeferredResponseSender {
        entries,
        wake: crate::pending_response::DeferredResponseWake::default(),
    };
    handle_tool_call(
        &writer,
        &frame,
        None,
        None,
        PhaseTrace::new(received_at),
        &routes,
        &HashMap::new(),
        &ReclaimedRoutes::default(),
        &mut HashMap::new(),
        &executor,
        &Arc::default(),
        &Arc::new(PendingDeferredSetups::default()),
        &Arc::new(Notify::new()),
        &PersistentCancelSignal::new(),
        &bash_tx,
        &touch_tx,
        &Arc::new(DispatchPathMetrics::new()),
        &mut HashMap::new(),
        &mut HashMap::new(),
        &mut 1,
        &mut HashMap::new(),
        &mut HashMap::new(),
        &mut HashMap::new(),
        &mut HashMap::new(),
        |_, _| panic!("watch must use the deferred seam"),
        &deferred_tx,
        false,
        1024 * 1024,
        &drain::ModuleDrainWindow::default(),
        None,
    )
    .await
    .unwrap();
    let (entry, response) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::select! {
            entry = deferred_rx.recv() => {
                let mut entry = entry.expect("deferred watch setup");
                deferred_tx.wake.notified().await;
                let response = (entry.pending.poll)(&ctx).expect("watch terminal queued before wake");
                (entry, response)
            }
            reply = replies.recv() => panic!("watch should recover, not refuse: {}", String::from_utf8_lossy(&reply.unwrap().frame.body)),
        }
    }).await.expect("scoped watch must recover before its 30-minute window");
    assert!(response.success, "{response:?}");
    if short_deadline {
        assert_eq!(response.data["status"], "running", "{response:?}");
        assert_eq!(response.data["waited"]["reason"], "timeout", "{response:?}");
        // Check which deadline the watch applied rather than how fast a
        // loaded runner delivered it. The client's 1 s deadline (received
        // 400 ms late) leaves a wait limit under a second or two, while
        // the default worker window with timeoutMs=1_800_000 is tens of
        // minutes, so 10 s separates the two with room for scheduling lag.
        let limit_ms = response.data["waited"]["limit_ms"]
            .as_u64()
            .unwrap_or_else(|| panic!("watch reply names its wait limit: {response:?}"));
        assert!(
            limit_ms < 10_000,
            "queued watch ignored the client deadline: wait limit {limit_ms} ms"
        );
        return;
    }
    assert_eq!(response.data["status"], "failed");
    assert_eq!(response.data["exit_code"], 1);
    assert_eq!(response.data["waited"]["reason"], "exited");
    if conflict {
        super::deferred_reply::deliver_resolved_subc_response(
            &writer,
            ResolvedSubcResponse { entry, response },
            &routes,
            &mut HashMap::new(),
            &executor,
            &Default::default(),
            &Arc::new(Notify::new()),
            &DispatchPathMetrics::new(),
            1024 * 1024,
        )
        .await
        .unwrap();
        let frame = replies.recv().await.unwrap();
        let body: Value = serde_json::from_slice(&frame.frame.body).unwrap();
        let text = body["content"][0]["text"].as_str().expect("watch text");
        assert!(
            text.ends_with(
                "[Hint] Use conflicts to see all conflict regions across files in a single call."
            ),
            "{text}"
        );
        let status = ctx
            .bash_background()
            .observed_status(task_id, session, 16_384)
            .unwrap();
        assert!(!status.output_preview.contains("[Hint]"));
        assert!(!ctx
            .bash_background()
            .take_git_conflict_hint(task_id, session));
        return;
    }
    assert!(response.data["output"]
        .as_str()
        .unwrap()
        .contains("scoped durable output"));
}

#[test]
fn draining_worker_watch_reports_restart_not_record_loss() {
    let executor = Executor::new();
    let (dir, root) = test_root("watch-drain-wording");
    let ctx = Arc::new(AppContext::from_app(
        crate::test_app(),
        Config {
            project_root: Some(root.as_path().into()),
            storage_dir: Some(dir.path().join("storage")),
            ..Config::default()
        },
    ));
    executor.register_actor(root.clone(), ctx);
    let cancellation = JobCancellation::new();
    let pending = PendingResponse::polling(
        "draining-watch".into(),
        "worker".into(),
        "bash_watch".into(),
        Box::new(|_| None),
    )
    .with_cancellation(cancellation.clone());
    let mut registry = PendingSubcResponses::default();
    registry.register(PendingSubcResponse {
        custody_identity: None,
        io_budget: None,
        route: route_key(41, 1),
        corr: 7,
        flags: control_flags(),
        ver: PROTOCOL_VERSION,
        root,
        session_id: "worker".into(),
        bare_name: "bash_watch".into(),
        watch: None,
        ledger_key: None,
        format_context: crate::subc_format::FormatContext::from_tool_call(
            "bash_watch",
            &json!({}),
            dir.path(),
        ),
        bind_trust: BindTrust::FirstParty,
        pending,
        surface_downgraded: false,
        phase_trace: PhaseTrace::new(Instant::now()),
        held_since: Instant::now(),
    });
    let drained = registry.drain_for_module_drain(&executor);
    assert_eq!(drained.len(), 1);
    assert!(cancellation.cancel_already_requested());
    assert_eq!(drained[0].response.data["code"], "module_reloading");
    assert_eq!(drained[0].response.data["retryable"], true);
    assert_eq!(
        drained[0].response.data["message"],
        "bash_watch was not completed because AFT is restarting; retry the call"
    );
}

#[tokio::test]
async fn deferred_registry_idle_turns_do_not_repoll_and_completion_wakes() {
    let executor = Executor::new();
    let (dir, root) = test_root("deferred-wake-counter");
    let ctx = Arc::new(AppContext::from_app(crate::test_app(), Config::default()));
    executor.register_actor(root.clone(), ctx);
    let wake = crate::pending_response::DeferredResponseWake::default();
    let (tx, rx) = {
        let _scope = wake.install();
        crate::response_finalize::pending_response_channel()
    };
    let polls = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&polls);
    let mut pending = PendingSubcResponses::default();
    pending.register(PendingSubcResponse {
        custody_identity: None,
        io_budget: None,
        route: RouteChannel {
            channel: 17,
            epoch: 1,
        },
        corr: 71,
        flags: control_flags(),
        ver: PROTOCOL_VERSION,
        root,
        session_id: "session".into(),
        bare_name: "inspect".into(),
        watch: None,
        ledger_key: None,
        format_context: crate::subc_format::FormatContext::from_tool_call(
            "inspect",
            &json!({}),
            dir.path(),
        ),
        bind_trust: BindTrust::FirstParty,
        pending: PendingResponse::from_receiver(
            "wake".into(),
            "session".into(),
            "inspect".into(),
            rx,
            move |_, completion| {
                count.fetch_add(1, Ordering::Relaxed);
                completion.ok()
            },
        ),
        surface_downgraded: false,
        phase_trace: PhaseTrace::new(Instant::now()),
        held_since: Instant::now(),
    });
    assert!(pending.poll_if_woken(&executor, &wake).is_empty());
    let initial = polls.load(Ordering::Relaxed);
    for _ in 0..12 {
        assert!(pending.poll_if_woken(&executor, &wake).is_empty());
    }
    assert_eq!(
        polls.load(Ordering::Relaxed) - initial,
        0,
        "idle completion polls"
    );
    assert!(!pending.needs_deadline_poll());
    std::thread::spawn(move || {
        tx.send(Response::success("wake", json!({"done": true})))
            .unwrap();
    });
    tokio::time::timeout(Duration::from_secs(30), wake.notified())
        .await
        .expect("completion wake");
    let ready = pending.poll_if_woken(&executor, &wake);
    assert_eq!(ready.len(), 1);
    assert_eq!(ready[0].response.data, json!({"done": true}));
    assert!(pending.is_empty());
}

#[cfg(unix)]
async fn assert_state_based_bash_terminal_uses_timer(case: &str, expected_status: &str) {
    let executor = Executor::new();
    let (dir, root) = test_root("polled-bash-terminal");
    let mut config = Config {
        project_root: Some(dir.path().to_path_buf()),
        storage_dir: Some(dir.path().to_path_buf()),
        foreground_wait_window_ms: 200,
        ..Config::default()
    };
    // `wait: true` uses this cap even for primary sessions. Only hand-back
    // cases should race it; terminal cases use the outer timeout as a hang
    // guard, not a 200 ms deadline competing with shell startup and exit.
    config.bash.worker_wait_max_ms = if expected_status == "running" {
        200
    } else {
        30_000
    };
    let ctx = Arc::new(AppContext::from_app(crate::test_app(), config));
    executor.register_actor(root.clone(), Arc::clone(&ctx));
    struct ShutdownOnDrop(crate::bash_background::BgTaskRegistry);
    impl Drop for ShutdownOnDrop {
        fn drop(&mut self) {
            self.0.shutdown();
        }
    }
    let _cleanup = ShutdownOnDrop(ctx.bash_background().clone());
    let task_id = ctx
        .bash_background()
        .spawn(
            crate::sandbox_spawn::SpawnPlan::Unsandboxed,
            &if case == "completion" {
                format!(
                    "{}; echo terminal",
                    crate::test_gate::gate("exit-ready", "sleep 0.05")
                )
            } else {
                "sleep 30".to_string()
            },
            "polled-bash-session".into(),
            dir.path().to_path_buf(),
            HashMap::new(),
            crate::bash_background::HardKill::After(Duration::from_secs(
                if case == "hard-timeout" { 2 } else { 60 },
            )),
            None,
            crate::bash_background::task_storage_dir(&ctx),
            1,
            false,
            false,
            Some(dir.path().to_path_buf()),
        )
        .expect("spawn controlled bash task");
    let request = serde_json::from_value(json!({
        "id": "polled-bash",
        "command": "bash",
        "session_id": "polled-bash-session",
        "worker_session": case == "worker-cap",
        "params": { "wait": case != "promotion", "timeout": 60_000 },
    }))
    .unwrap();
    let wake = crate::pending_response::DeferredResponseWake::default();
    let DispatchOutcome::Deferred(pending) = crate::commands::bash_orchestrate::build_bash_outcome(
        &request,
        &ctx,
        Response::success(
            "polled-bash",
            json!({"task_id": task_id, "status": "running"}),
        ),
    ) else {
        panic!("running foreground task must defer")
    };
    let mut registry = PendingSubcResponses::default();
    registry.register(PendingSubcResponse {
        custody_identity: None,
        io_budget: None,
        route: RouteChannel {
            channel: 17,
            epoch: 1,
        },
        corr: 71,
        flags: control_flags(),
        ver: PROTOCOL_VERSION,
        root,
        session_id: "polled-bash-session".into(),
        bare_name: "bash".into(),
        watch: None,
        ledger_key: None,
        format_context: crate::subc_format::FormatContext::from_tool_call(
            "bash",
            &json!({}),
            dir.path(),
        ),
        bind_trust: BindTrust::FirstParty,
        pending,
        surface_downgraded: false,
        phase_trace: PhaseTrace::new(Instant::now()),
        held_since: Instant::now(),
    });
    assert!(registry.poll_if_woken(&executor, &wake).is_empty());
    assert!(
        registry.needs_deadline_poll(),
        "state-based bash must retain an idle timer"
    );
    if case == "completion" {
        std::fs::write(dir.path().join("exit-ready"), "").unwrap();
    } else if case == "kill" {
        ctx.bash_background()
            .kill(&task_id, "polled-bash-session")
            .unwrap();
    }
    let ready = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            tokio::time::sleep_until(tokio::time::Instant::from_std(
                registry.next_deadline_poll.unwrap(),
            ))
            .await;
            let ready = registry.poll_if_woken(&executor, &wake);
            if !ready.is_empty() {
                break ready;
            }
        }
    })
    .await
    .expect("state-based bash terminal without a producer wake");
    assert_eq!(
        wake.generation(),
        0,
        "the timer, not a completion wake, resolved bash"
    );
    assert_eq!(ready.len(), 1);
    assert_eq!(ready[0].response.data["status"], expected_status);
    if expected_status == "running" {
        assert_eq!(
            ctx.bash_background()
                .observed_status(&task_id, "polled-bash-session", 0)
                .unwrap()
                .info
                .status,
            crate::protocol::BgTaskStatus::Running,
            "hand-back must not kill the task"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn deferred_state_based_bash_completion_uses_idle_timer() {
    assert_state_based_bash_terminal_uses_timer("completion", "completed").await;
}
#[cfg(unix)]
#[tokio::test]
async fn deferred_state_based_bash_kill_uses_idle_timer() {
    assert_state_based_bash_terminal_uses_timer("kill", "killed").await;
}
#[cfg(unix)]
#[tokio::test]
async fn deferred_state_based_bash_hard_timeout_uses_idle_timer() {
    assert_state_based_bash_terminal_uses_timer("hard-timeout", "timed_out").await;
}
#[cfg(unix)]
#[tokio::test]
async fn deferred_state_based_bash_promotion_uses_idle_timer() {
    assert_state_based_bash_terminal_uses_timer("promotion", "running").await;
}
#[cfg(unix)]
#[tokio::test]
async fn deferred_state_based_bash_worker_cap_uses_idle_timer() {
    assert_state_based_bash_terminal_uses_timer("worker-cap", "running").await;
}

#[test]
fn same_root_deferred_inspects_are_single_flight() {
    let _serial = crate::tools_test_support::deferred_inspect_test_lock();
    let executor = Arc::new(Executor::new());
    let (dir, root) = test_root("single-flight-deferred-inspect");
    std::fs::write(dir.path().join("README.md"), "# Fixture\n").expect("fixture");
    let ctx = inspect_context(dir.path());
    let _watcher = crate::tools_test_support::install_quiet_watcher(&ctx);
    executor.register_actor(root.clone(), Arc::clone(&ctx));
    let (started_rx, release_tx) =
        crate::tools_test_support::install_deferred_inspect_stat_gate_for_test();
    let (mut first, _first_cancellation) =
        submit_deferred_inspect_setup(&executor, &root, &ctx, "subc-inspect-first");
    // Bounds a hang only: on a loaded Windows runner the first inspect has
    // taken over 1 s to reach the gate.
    started_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("first inspect owns the root flight");
    let (mut second, second_cancellation) =
        submit_deferred_inspect_setup(&executor, &root, &ctx, "subc-inspect-second");

    assert_eq!(
        crate::tools_test_support::deferred_inspect_root_count_for_test(&ctx),
        1,
        "only one detached body may run for a root"
    );
    assert!((second.poll)(&ctx).is_none(), "second inspect must queue");
    second_cancellation.request_cancel();
    let second_terminal = wait_for_inspect_terminal(&mut second, &ctx);
    assert_eq!(second_terminal.data["inspect_terminal"], "interrupted");
    assert_eq!(
        crate::tools_test_support::deferred_inspect_root_count_for_test(&ctx),
        1,
        "cancelling the queued request must not release the active flight"
    );

    release_tx.send(()).expect("release first inspect");
    let first_terminal = wait_for_inspect_terminal(&mut first, &ctx);
    assert_eq!(first_terminal.data["inspect_terminal"], "fresh");
    assert_eq!(
        crate::tools_test_support::deferred_inspect_root_count_for_test(&ctx),
        0
    );
}

#[test]
fn cancelled_external_delete_keeps_its_partial_terminal() {
    external_delete_terminal(false);
}

#[test]
fn tool_provider_custody_keeps_a_deferred_delete_live_after_route_close() {
    external_delete_terminal(true);
}

fn external_delete_terminal(custody: bool) {
    let executor = Executor::new();
    let (project, root) = test_root("cancelled-external-delete");
    let external = tempfile::tempdir().unwrap();
    let tree = std::fs::canonicalize(external.path()).unwrap();
    std::fs::write(tree.join("leaf"), "fixture").unwrap();
    let ctx = inspect_context(project.path());
    ctx.backup().lock().set_policy(crate::backup::BackupPolicy {
        enabled: false,
        ..Default::default()
    });
    executor.register_actor(root.clone(), Arc::clone(&ctx));
    let request: RawRequest = serde_json::from_value(json!({
        "id": "delete-cancel", "command": "delete_file", "file": tree, "recursive": true
    }))
    .unwrap();
    let route = RouteChannel {
        channel: 7,
        epoch: 1,
    };
    let active: ActiveToolCalls = Arc::default();
    let (started, release) = crate::tools_test_support::install_delete_gate_for_test(&tree);
    let (pending_tx, pending_rx) = std::sync::mpsc::sync_channel(1);
    let worker_ctx = Arc::clone(&ctx);
    let setup = submit_active_tool_call(
        &executor,
        &active,
        route,
        41,
        None,
        root.clone(),
        Lane::Mutating,
        "delete-cancel".into(),
        if custody {
            RouteDetachPolicy::ReplyCustody
        } else {
            RouteDetachPolicy::CancelOnDetach
        },
        "delete",
        test_request_meta(),
        Box::new(move |_| {
            let _route = crate::access_policy::ask_route_guard(Some(
                crate::access_policy::AskRoute::Lowered,
            ));
            let DispatchOutcome::Deferred(pending) =
                crate::commands::delete_file::handle_delete_deferred_with_restriction(
                    &request, worker_ctx, false,
                )
            else {
                panic!("external unbacked delete must defer")
            };
            pending_tx.send(pending).unwrap();
            Response::success("delete-cancel", json!({}))
        }),
    );
    let pending = pending_rx.recv_timeout(Duration::from_secs(30)).unwrap();
    setup.blocking_recv().unwrap();
    started.recv_timeout(Duration::from_secs(30)).unwrap();
    let mut responses = PendingSubcResponses::default();
    responses.register(PendingSubcResponse {
        custody_identity: custody
            .then(|| super::test_support::route_identity(&root, "test").with_reply_custody(true)),
        io_budget: None,
        route,
        corr: 41,
        flags: Flags::new(false, Priority::Passive, false),
        ver: PROTOCOL_VERSION,
        root,
        session_id: "test".into(),
        bare_name: "delete".into(),
        watch: None,
        ledger_key: None,
        format_context: crate::subc_format::FormatContext::default(),
        bind_trust: BindTrust::FirstParty,
        pending,
        surface_downgraded: false,
        phase_trace: PhaseTrace::new(Instant::now()),
        held_since: Instant::now(),
    });
    if custody {
        let drained = responses.drain_route(route, &executor);
        let kept = apply_route_work_disposition(
            &active,
            &executor,
            route,
            RouteWorkDisposition::RetainStartedForReplay,
            "Goodbye",
        );
        release.send(()).unwrap();
        assert!(drained.is_empty(), "route close must not end the delete");
        assert_eq!(kept, 1, "the worker still owns its terminal");
    } else {
        let terminal_owner = cancel_active_tool_call(&active, &executor, route, 41, "Cancel frame");
        let dropped = responses.cancel_request(route, 41);
        release.send(()).unwrap();
        assert!(
            terminal_owner.is_none(),
            "delete worker must own its detailed terminal"
        );
        assert!(
            !dropped,
            "Cancel must retain the pending partial-delete response"
        );
    }
    assert!(active_tool_call_is_registered(&active, route, 41));
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let mut ready = responses.poll_ready(&executor);
        if let Some(resolved) = ready.pop() {
            if custody {
                assert!(resolved.response.success, "{:?}", resolved.response);
                assert_eq!(resolved.response.data["files_deleted"], 1);
                assert!(!tree.exists(), "a retained delete must finish its effect");
            } else {
                assert_eq!(resolved.response.data["code"], "request_cancelled");
                assert_eq!(resolved.response.data["files_deleted"], 0);
                assert_eq!(resolved.response.data["remaining_entries"], 2);
                assert!(tree.join("leaf").exists());
            }
            assert!(claim_active_tool_call(&active, route, 41));
            finish_active_tool_call(&active, route, 41);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "cancelled delete must return a terminal"
        );
        std::thread::yield_now();
    }
}

#[test]
fn route_abandonment_cancels_detached_inspect_thread() {
    let _serial = crate::tools_test_support::deferred_inspect_test_lock();
    let executor = Arc::new(Executor::new());
    let (dir, root) = test_root("cancelled-deferred-inspect");
    std::fs::write(dir.path().join("README.md"), "# Fixture\n").expect("fixture");
    let ctx = inspect_context(dir.path());
    executor.register_actor(root.clone(), Arc::clone(&ctx));
    let active: ActiveToolCalls = Arc::new(StdMutex::new(HashMap::new()));
    let route = RouteChannel {
        channel: 7,
        epoch: 1,
    };
    let (started_rx, _release_tx) =
        crate::tools_test_support::install_deferred_inspect_body_gate_for_request_for_test(
            "subc-inspect-abandoned",
        );
    let (mut pending, cancellation) =
        submit_deferred_inspect_setup(&executor, &root, &ctx, "subc-inspect-abandoned");
    active.lock().expect("active tool call map").insert(
        (route, 41),
        ActiveToolCall {
            root_id: root.clone(),
            stop_key: None,
            cancellation,
            detach_policy: RouteDetachPolicy::CancelOnDetach,
            tool: "inspect".to_string(),
            started_at: Instant::now(),
            request: test_request_meta(),
            answering: false,
        },
    );
    started_rx
        .recv_timeout(DEFERRED_TEST_WATCHDOG)
        .expect("detached inspect reaches cancellation gate");
    assert!(ctx.request_force_restrict("subc-inspect-abandoned"));

    assert!(cancel_active_tool_call(
        &active,
        executor.as_ref(),
        route,
        41,
        "test route abandonment"
    )
    .is_some());
    let terminal = wait_for_inspect_terminal(&mut pending, &ctx);
    assert_eq!(terminal.data["inspect_terminal"], "interrupted");
    assert!(executor.actor_is_idle(&root));
    assert!(active.lock().expect("active tool call map").is_empty());
    assert!((pending.poll)(&ctx).is_none(), "only one terminal reply");
    wait_for_deferred_inspect_cleanup(&ctx, "subc-inspect-abandoned");
}

#[test]
fn true_abandonment_cancels_but_route_detach_retains_interactive_search() {
    // This scenario requires the replayable and terminal calls to run at the
    // same time. Pin two read slots instead of deriving the topology from
    // the host, where a small runner can queue the terminal call forever
    // behind the intentionally retained call.
    let executor = Arc::new(Executor::with_config(crate::executor::ExecutorConfig {
        pool_size: 3,
        read_cap: 2,
        actor_cap: 2,
        heavy_permits: 1,
        drr_quantum: 1,
    }));
    let (_dir, root) = test_root("cancelled-interactive-search");
    executor.register_actor(root.clone(), test_ctx());
    let active: ActiveToolCalls = Arc::new(StdMutex::new(HashMap::new()));
    let route = RouteChannel {
        channel: 9,
        epoch: 1,
    };

    let (disabled_probe_tx, disabled_probe_rx) = std::sync::mpsc::sync_channel(1);
    let (disabled_progress_tx, disabled_progress_rx) = std::sync::mpsc::sync_channel(1);
    let (disabled_started_tx, disabled_started_rx) = std::sync::mpsc::sync_channel(1);
    let (disabled_rx, disabled_cancellation) = executor.submit_cancellable_async(
        root.clone(),
        Lane::PureRead,
        "untracked-search".to_string(),
        Box::new(move |_| {
            disabled_started_tx
                .send(())
                .expect("signal untracked search");
            let deadline = Instant::now() + Duration::from_secs(15);
            while !crate::tools_test_support::search_cancellation_requested() {
                if Instant::now() >= deadline {
                    return Response::error(
                        "untracked-search",
                        "test_timeout",
                        "untracked search did not receive cancellation",
                    );
                }
                if disabled_probe_rx
                    .recv_timeout(Duration::from_millis(10))
                    .is_ok()
                    && !crate::tools_test_support::search_cancellation_requested()
                {
                    disabled_progress_tx
                        .send(())
                        .expect("untracked search progress");
                }
            }
            Response::error(
                "untracked-search",
                "request_cancelled",
                "cancelled at search checkpoint",
            )
        }),
    );
    disabled_started_rx
        .recv_timeout(DEFERRED_TEST_WATCHDOG)
        .expect("untracked search starts");
    assert_eq!(
        apply_route_work_disposition(
            &active,
            executor.as_ref(),
            route,
            RouteWorkDisposition::Abandon,
            "disabled cancellation wiring",
        ),
        0
    );
    // Ask for a checkpoint after the disposition change. An acknowledgment
    // proves the worker is still computing without requiring it to be
    // scheduled inside a ten-millisecond observation window.
    disabled_probe_tx.send(()).expect("probe untracked search");
    disabled_progress_rx
        .recv_timeout(DEFERRED_TEST_WATCHDOG)
        .expect("without route registration the search keeps computing");
    disabled_cancellation.request_cancel();
    let disabled_response = disabled_rx
        .blocking_recv()
        .expect("untracked search settles after explicit cleanup");
    assert_eq!(disabled_response.data["code"], "request_cancelled");

    let (tracked_probe_tx, tracked_probe_rx) = std::sync::mpsc::sync_channel(1);
    let (tracked_progress_tx, tracked_progress_rx) = std::sync::mpsc::sync_channel(1);
    let (tracked_started_tx, tracked_started_rx) = std::sync::mpsc::sync_channel(1);
    let tracked_rx = submit_active_tool_call(
        executor.as_ref(),
        &active,
        route,
        42,
        None,
        root.clone(),
        Lane::PureRead,
        "tracked-search".to_string(),
        RouteDetachPolicy::RetainForReplay,
        "search",
        test_request_meta(),
        Box::new(move |_| {
            tracked_started_tx.send(()).expect("signal tracked search");
            let deadline = Instant::now() + Duration::from_secs(15);
            while !crate::tools_test_support::search_cancellation_requested() {
                if Instant::now() >= deadline {
                    return Response::error(
                        "tracked-search",
                        "test_timeout",
                        "tracked search did not receive cancellation",
                    );
                }
                if tracked_probe_rx
                    .recv_timeout(Duration::from_millis(10))
                    .is_ok()
                    && !crate::tools_test_support::search_cancellation_requested()
                {
                    tracked_progress_tx
                        .send(())
                        .expect("tracked search progress");
                }
            }
            Response::error(
                "tracked-search",
                "request_cancelled",
                "cancelled at search checkpoint",
            )
        }),
    );
    tracked_started_rx
        .recv_timeout(DEFERRED_TEST_WATCHDOG)
        .expect("tracked search starts");

    let (terminal_started_tx, terminal_started_rx) = std::sync::mpsc::sync_channel(1);
    let terminal_rx = submit_active_tool_call(
        executor.as_ref(),
        &active,
        route,
        43,
        None,
        root.clone(),
        Lane::PureRead,
        "teardown-terminal".to_string(),
        RouteDetachPolicy::CancelOnDetach,
        "inspect",
        test_request_meta(),
        Box::new(move |_| {
            terminal_started_tx
                .send(())
                .expect("signal teardown-terminal call");
            let deadline = Instant::now() + Duration::from_secs(15);
            while !crate::executor::current_job_cancelled() {
                if Instant::now() >= deadline {
                    return Response::error(
                        "teardown-terminal",
                        "test_timeout",
                        "terminal call did not receive cancellation",
                    );
                }
                std::thread::yield_now();
            }
            Response::error(
                "teardown-terminal",
                "request_cancelled",
                "cancelled for terminal-emitting teardown",
            )
        }),
    );
    terminal_started_rx
        .recv_timeout(DEFERRED_TEST_WATCHDOG)
        .expect("teardown-terminal call starts");
    assert_eq!(
        apply_route_work_disposition(
            &active,
            executor.as_ref(),
            route,
            RouteWorkDisposition::RetainForReplay,
            "test route detach",
        ),
        1,
        "only the replayable search remains active after route detach"
    );
    let terminal_response = terminal_rx
        .blocking_recv()
        .expect("teardown-terminal call stops at cancellation checkpoint");
    assert_eq!(terminal_response.data["code"], "request_cancelled");
    tracked_probe_tx.send(()).expect("probe retained search");
    tracked_progress_rx
        .recv_timeout(DEFERRED_TEST_WATCHDOG)
        .expect("route detach must retain work whose response can replay after rebind");
    assert_eq!(
        apply_route_work_disposition(
            &active,
            executor.as_ref(),
            route,
            RouteWorkDisposition::Abandon,
            "test session purge",
        ),
        1
    );
    let tracked_response = tracked_rx
        .blocking_recv()
        .expect("tracked search stops at cancellation checkpoint");
    assert_eq!(tracked_response.data["code"], "request_cancelled");
    assert!(active.lock().expect("active tool calls").is_empty());

    let deadline = Instant::now() + Duration::from_secs(30);
    while !executor.actor_is_idle(&root) {
        assert!(
            Instant::now() < deadline,
            "cancelled search must release the PureRead lane"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn shutdown_drain_emits_terminal_and_clears_pending_inspect() {
    let _serial = crate::tools_test_support::deferred_inspect_test_lock();
    let executor = Arc::new(Executor::new());
    let (dir, root) = test_root("shutdown-deferred-inspect");
    std::fs::write(dir.path().join("README.md"), "# Fixture\n").expect("fixture");
    let ctx = inspect_context(dir.path());
    executor.register_actor(root.clone(), Arc::clone(&ctx));
    let (started_rx, _release_tx) =
        crate::tools_test_support::install_deferred_inspect_body_gate_for_test();
    let (pending, cancellation) =
        submit_deferred_inspect_setup(&executor, &root, &ctx, "subc-inspect-shutdown");
    let route = RouteChannel {
        channel: 8,
        epoch: 1,
    };
    started_rx
        .recv_timeout(DEFERRED_TEST_WATCHDOG)
        .expect("detached inspect reaches shutdown gate");
    let mut registry = PendingSubcResponses::default();
    registry.register(PendingSubcResponse {
        custody_identity: None,
        io_budget: None,
        route,
        corr: 42,
        flags: Flags::new(false, Priority::Passive, false),
        ver: PROTOCOL_VERSION,
        root: root.clone(),
        session_id: "shutdown-session".to_string(),
        bare_name: "inspect".to_string(),
        watch: None,
        ledger_key: None,
        format_context: crate::subc_format::FormatContext::from_tool_call(
            "inspect",
            &json!({}),
            dir.path(),
        ),
        bind_trust: BindTrust::FirstParty,
        pending,
        surface_downgraded: false,
        phase_trace: PhaseTrace::new(Instant::now()),
        held_since: Instant::now(),
    });
    let active: ActiveToolCalls = Arc::new(StdMutex::new(HashMap::from([(
        (route, 42),
        ActiveToolCall {
            root_id: root.clone(),
            stop_key: None,
            cancellation,
            detach_policy: RouteDetachPolicy::CancelOnDetach,
            tool: "inspect".to_string(),
            started_at: Instant::now(),
            request: test_request_meta(),
            answering: false,
        },
    )])));

    let resolved = registry.drain_on_shutdown(executor.as_ref());
    assert!(registry.is_empty());
    assert_eq!(resolved.len(), 1);
    assert_eq!(
        resolved[0].response.data["failure_reason"],
        "daemon_shutdown"
    );
    finish_active_tool_call(&active, route, 42);
    let deadline = Instant::now() + Duration::from_secs(30);
    while crate::tools_test_support::deferred_inspect_root_count_for_test(&ctx) != 0 {
        assert!(Instant::now() < deadline, "shutdown cancellation was inert");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(active.lock().expect("active calls").is_empty());
    assert!(executor.actor_is_idle(&root));
}

/// On `module.draining` every waiting deferred response gets a terminal at
/// once: inspect its own shutdown terminal, navigation (which has none) the
/// retryable restart error. The census counts each deferred call once even
/// though it is also an active tool call, and reports ordinary calls apart.
#[test]
fn module_drain_answers_deferred_inspect_and_navigation_with_terminals() {
    let _inspect_serial = crate::tools_test_support::deferred_inspect_test_lock();
    let _navigation_serial = crate::tools_test_support::deferred_navigation_test_lock();
    let (inspect_dir, inspect_root) = test_root("drain-deferred-inspect");
    std::fs::write(inspect_dir.path().join("README.md"), "# Fixture\n").expect("fixture");
    let inspect_ctx = inspect_context(inspect_dir.path());
    let (navigation_dir, navigation_root) = test_root("drain-deferred-navigation");
    let (navigation_ctx, source) = cold_navigation_context(navigation_dir.path());
    // On unwind, drop the executor and join its workers before removing the fixture files.
    let executor = Arc::new(Executor::new());
    executor.register_actor(inspect_root.clone(), Arc::clone(&inspect_ctx));
    executor.register_actor(navigation_root.clone(), Arc::clone(&navigation_ctx));

    let (inspect_started_rx, _inspect_release) =
        crate::tools_test_support::install_deferred_inspect_body_gate_for_test();
    let (inspect_pending, inspect_cancellation) =
        submit_deferred_inspect_setup(&executor, &inspect_root, &inspect_ctx, "subc-inspect-drain");
    inspect_started_rx
        .recv_timeout(DEFERRED_TEST_WATCHDOG)
        .expect("detached inspect reaches its gate");
    let (navigation_started_rx, _navigation_release) =
        crate::tools_test_support::install_deferred_navigation_gate_for_test();
    let (navigation_pending, navigation_cancellation) = submit_deferred_navigation_setup(
        &executor,
        &navigation_root,
        &navigation_ctx,
        &source,
        "subc-navigation-drain",
    );
    navigation_started_rx
        .recv_timeout(DEFERRED_NAVIGATION_SETUP_WATCHDOG)
        .expect("detached navigation reaches its gate");

    let route = RouteChannel {
        channel: 9,
        epoch: 1,
    };
    let entry =
        |corr: u64, root: &ProjectRootId, name: &str, dir: &Path, pending: PendingResponse| {
            PendingSubcResponse {
                custody_identity: None,
                io_budget: None,
                ledger_key: None,
                route,
                corr,
                flags: Flags::new(false, Priority::Passive, false),
                ver: PROTOCOL_VERSION,
                root: root.clone(),
                session_id: "drain-session".to_string(),
                bare_name: name.to_string(),
                watch: None,
                format_context: crate::subc_format::FormatContext::from_tool_call(
                    name,
                    &json!({}),
                    dir,
                ),
                bind_trust: BindTrust::FirstParty,
                pending,
                surface_downgraded: false,
                phase_trace: PhaseTrace::new(Instant::now()),
                held_since: Instant::now(),
            }
        };
    let mut registry = PendingSubcResponses::default();
    registry.register(entry(
        51,
        &inspect_root,
        "inspect",
        inspect_dir.path(),
        inspect_pending,
    ));
    registry.register(entry(
        52,
        &navigation_root,
        "lsp_hover",
        navigation_dir.path(),
        navigation_pending,
    ));
    let active_call = |root: &ProjectRootId, cancellation, tool: &str| ActiveToolCall {
        root_id: root.clone(),
        stop_key: None,
        cancellation,
        detach_policy: RouteDetachPolicy::CancelOnDetach,
        tool: tool.to_string(),
        started_at: Instant::now(),
        request: test_request_meta(),
        answering: false,
    };
    let active: ActiveToolCalls = Arc::new(StdMutex::new(HashMap::from([
        (
            (route, 51),
            active_call(&inspect_root, inspect_cancellation, "inspect"),
        ),
        (
            (route, 52),
            active_call(&navigation_root, navigation_cancellation, "lsp_hover"),
        ),
        (
            (route, 53),
            active_call(&inspect_root, JobCancellation::new(), "grep"),
        ),
    ])));

    let census = drain::held_request_census(
        &active,
        &registry,
        &DispatchPathMetrics::new(),
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
        0,
        &persistence::DatabaseWaits::default(),
        &tool_provider::LedgerEdge::new().0,
    );
    assert_eq!(
        census.counts(),
        vec![
            ("deferred:inspect".to_string(), 1),
            ("deferred:lsp_hover".to_string(), 1),
            ("tool:grep".to_string(), 1),
        ]
    );

    let resolved = registry.drain_for_module_drain(executor.as_ref());
    assert!(registry.is_empty());
    let by_corr = resolved
        .iter()
        .map(|resolved| (resolved.entry.corr, &resolved.response))
        .collect::<HashMap<_, _>>();
    assert_eq!(by_corr.len(), 2);
    assert_eq!(by_corr[&51].data["failure_reason"], "daemon_shutdown");
    assert!(!by_corr[&52].success);
    assert_eq!(by_corr[&52].data["code"], drain::MODULE_DRAINING_ERROR_CODE);
    assert_eq!(by_corr[&52].data["retryable"], true);

    let deadline = Instant::now() + Duration::from_secs(30);
    while crate::tools_test_support::deferred_inspect_root_count_for_test(&inspect_ctx) != 0
        || crate::tools_test_support::deferred_navigation_worker_count_for_test() != 0
    {
        assert!(
            Instant::now() < deadline,
            "drain did not cancel the detached deferred work"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}
