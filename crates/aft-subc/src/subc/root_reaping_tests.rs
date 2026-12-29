//! Tests for idle root retention, reclamation, quiescing, and LSP cleanup.

use super::test_support::*;
use super::*;
use crate::protocol::BgTaskStatus;
use aft_engine::test_bridge::search_misc::BuildInputsTestExt as _;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use aft_engine::test_bridge::search_misc::WatcherCountersSnapshotTestExt as _;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use aft_engine::test_bridge::search_misc::WatcherExclusionPlanningSnapshotTestExt as _;

thread_local! {
    static EXIT_INDEX_FLUSH_WORKERS: std::cell::RefCell<Vec<std::thread::JoinHandle<()>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

#[test]
fn idle_reap_with_bound_route_keeps_watcher_running() {
    let (_root_dir, root) = test_root("bound-root-reap-gate");
    let ctx = test_ctx();
    let executor = Arc::new(Executor::new());
    assert!(executor.register_actor(root.clone(), Arc::clone(&ctx)));

    let (dispatch_tx, dispatch_rx) = crate::watcher_filter::watcher_dispatch_channel();
    let _dispatch_tx = dispatch_tx;
    let shutdown = Arc::new(AtomicBool::new(false));
    let thread_shutdown = Arc::clone(&shutdown);
    let join = std::thread::spawn(move || {
        while !thread_shutdown.load(Ordering::SeqCst) {
            std::thread::yield_now();
        }
    });
    ctx.install_watcher_runtime(
        dispatch_rx,
        crate::watcher_filter::WatcherThreadHandle::new(shutdown, join),
    );

    let mut meta = RootMeta::new(Instant::now());
    meta.last_touched = Instant::now() - IDLE_ROOT_TTL - Duration::from_secs(1);
    let mut live_roots = HashMap::from([(root.clone(), meta)]);
    let bound = HashMap::from([(root, HashSet::from([route_key(7, 1)]))]);
    assert_eq!(
        reap_idle_roots(
            Instant::now(),
            &mut live_roots,
            &HashMap::new(),
            &bound,
            &executor,
            &DispatchPathMetrics::new(),
        )
        .evicted,
        0
    );
    wait_for_watcher_count(&ctx, 1);
    ctx.stop_watcher_runtime_in_background();
    wait_for_watcher_count(&ctx, 0);
}

#[test]
fn deleted_root_with_bound_route_is_reclaimed_after_confirmation_and_routes_are_purged() {
    let (root_dir, root) = test_root("deleted-bound-root-reap");
    let executor = Arc::new(Executor::new());
    let ctx = test_ctx();
    assert!(executor.register_actor(root.clone(), Arc::clone(&ctx)));

    let route = route_key(19, 3);
    let mut live_roots = HashMap::from([(root.clone(), RootMeta::new(Instant::now()))]);
    let cancel_signal = PersistentCancelSignal::new();
    let mut routes = HashMap::new();
    let mut root_channels = RootChannels::default();
    installed_routes::insert_route_channel_with_actor(
        &mut routes,
        &mut root_channels.channels,
        route,
        route_identity(&root, "deleted-route"),
        Some(&ctx),
    );
    assert!(ctx.has_meaning_opener());
    root_dir.close().expect("delete project root");
    let mut installed_route_epochs = HashMap::from([(route.channel, route.epoch)]);
    let mut route_bash_cancels = HashMap::from([(
        route,
        bash::RouteBashCancel {
            token: cancel_signal.clone(),
            active_waits: 0,
        },
    )]);
    let metrics = DispatchPathMetrics::new();

    let first = reap_idle_roots(
        Instant::now(),
        &mut live_roots,
        &HashMap::new(),
        &root_channels,
        &executor,
        &metrics,
    );
    assert!(first.forgotten_deleted_roots.is_empty());
    assert!(executor.actor_registered(&root));

    let mut forgotten = Vec::new();
    for _ in 0..100 {
        let outcome = reap_idle_roots(
            Instant::now(),
            &mut live_roots,
            &HashMap::new(),
            &root_channels,
            &executor,
            &metrics,
        );
        if !outcome.forgotten_deleted_roots.is_empty() {
            forgotten = outcome.forgotten_deleted_roots;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(forgotten, vec![root.clone()]);
    assert!(!executor.actor_registered(&root));

    let mut retry_buffer = HashMap::new();
    let mut reclaimed_routes = ReclaimedRoutes::default();
    let mut session_identity = SessionIdentities::default();
    let mut push_buffer = PushBuffer::default();
    let mut bg_subs = HashMap::from([(
        route,
        BgSub {
            corr: 77,
            ver: PROTOCOL_VERSION,
            flags: control_flags(),
            root: root.clone(),
            session: "deleted-route".to_string(),
        },
    )]);
    let mut bg_sub_by_session = HashMap::from([(
        (
            root.clone(),
            route_identity(&root, "deleted-route").task_identity(),
        ),
        HashSet::from([route]),
    )]);
    let mut bg_wake_pending =
        BgWakePending::from([(route, push::BgWakeState::armed(Instant::now()))]);
    let mut bg_wake_epoch = HashMap::new();
    let mut pending_bash_asks = HashMap::new();
    let active_tool_calls: ActiveToolCalls = Arc::new(StdMutex::new(HashMap::new()));
    // One call nothing has answered yet, and one whose response task has
    // already claimed it: only the first is owed a terminal by the purge.
    for (corr, answering) in [(78, false), (79, true)] {
        active_tool_calls.lock().expect("active calls").insert(
            (route, corr),
            ActiveToolCall {
                root_id: root.clone(),
                stop_key: None,
                cancellation: JobCancellation::new(),
                detach_policy: RouteDetachPolicy::RetainForReplay,
                tool: "grep".to_string(),
                started_at: Instant::now(),
                request: super::test_support::test_request_meta(),
                answering,
            },
        );
    }
    health::take_bg_observability_logs_for_test();
    let terminals = purge_deleted_root_residents(
        &root,
        &mut routes,
        &mut root_channels,
        &mut installed_route_epochs,
        &mut route_bash_cancels,
        &active_tool_calls,
        executor.as_ref(),
        &mut retry_buffer,
        &mut reclaimed_routes,
        &mut session_identity,
        &mut push_buffer,
        &mut bg_subs,
        &mut bg_sub_by_session,
        &mut bg_wake_pending,
        &mut bg_wake_epoch,
        &mut pending_bash_asks,
        &metrics,
        &RouteDeliverySessions::default(),
    );

    assert!(routes.is_empty());
    assert!(!ctx.has_meaning_opener());
    assert!(root_channels.is_empty());
    assert!(installed_route_epochs.is_empty());
    assert!(route_bash_cancels.is_empty());
    assert!(reclaimed_routes.contains(route));
    assert!(cancel_signal.is_cancelled());
    // Answer held requests before telling the daemon to close the route.
    assert_eq!(terminals.last().unwrap().header.ty, FrameType::Goodbye);
    let mut ended = terminals
        .iter()
        .filter(|frame| frame.header.ty != FrameType::Goodbye)
        .map(|frame| {
            assert_eq!(
                (frame.header.channel, frame.header.epoch),
                (route.channel, route.epoch)
            );
            (frame.header.ty, frame.header.corr)
        })
        .collect::<Vec<_>>();
    ended.sort_by_key(|(_, corr)| *corr);
    assert_eq!(
        ended,
        vec![(FrameType::StreamEnd, 77), (FrameType::Error, 78)]
    );
    let error_frame = terminals
        .iter()
        .find(|frame| frame.header.ty == FrameType::Error)
        .expect("error terminal");
    let error: Value = serde_json::from_slice(&error_frame.body).expect("error body");
    assert_eq!(error["code"], "outcome_unknown_root_reclaimed");
    assert!(active_tool_calls.lock().expect("active calls").is_empty());
    assert_eq!(
        health::take_bg_observability_logs_for_test(),
        vec![format!(
            "subc bg subscription: ended root={} session=deleted-route channel=19@3 cause=root-reclaim suppressed=0",
            root.as_path().display()
        )]
    );
}

/// Invoke the purge with a held call or a permission ask, independently of
/// the reaper's idle gates, so each terminal's retry contract is observable.
fn reclaim_test_request(pending_permission: bool) -> Vec<Frame> {
    let (_dir, root) = test_root("reclaim-request-code");
    let route = route_key(19, 3);
    let executor = Executor::new();
    let identity = route_identity(&root, "reclaim-session");
    let active: ActiveToolCalls = Arc::default();
    let mut asks = HashMap::new();
    if pending_permission {
        asks.insert(
            ReverseCorrKey { route, corr: 100 },
            PendingBashAsk {
                personal: None,
                custody_identity: None,
                handles_progress: false,
                route,
                tool_corr: 78,
                tool_flags: control_flags(),
                tool_ver: PROTOCOL_VERSION,
                root: root.clone(),
                project_root: root.as_path().to_path_buf(),
                session_id: identity.session.clone(),
                spawn_principal: identity.spawn_principal.clone(),
                edit_slot_survives: None,
                call_key: None,
                request_id: "pending-permission".to_string(),
                arguments: json!({"command": "printf must-not-run"}),
                format_context: crate::subc_format::FormatContext::default(),
                cancel: bash::BashWaitCancel {
                    keepalive: None,
                    speech_seed: None,
                    run_scope: None,
                    scope: None,
                    late_results: false,
                    ledger_carrier: None,
                    connection: PersistentCancelSignal::new(),
                    route: PersistentCancelSignal::new(),
                    drain: drain::ModuleDrainWindow::default(),
                },
                grants: Vec::new(),
                repeat: None,
                worker_session: false,
                worker_preset: false,
                reply_budget: Instant::now().into(),
                asked_at: Instant::now(),
                expires_at: Instant::now() + Duration::from_secs(60),
            },
        );
    } else {
        active.lock().unwrap().insert(
            (route, 78),
            ActiveToolCall {
                root_id: root.clone(),
                stop_key: None,
                cancellation: JobCancellation::new(),
                detach_policy: RouteDetachPolicy::RetainForReplay,
                tool: "edit".to_string(),
                started_at: Instant::now(),
                request: RequestFrameMeta {
                    ver: PROTOCOL_VERSION,
                    flags: control_flags(),
                    deadline: None,
                },
                answering: false,
            },
        );
    }
    let frames = purge_deleted_root_residents(
        &root,
        &mut HashMap::from([(route, identity)]),
        &mut RootChannels::from(HashMap::from([(root.clone(), HashSet::from([route]))])),
        &mut HashMap::from([(route.channel, route.epoch)]),
        &mut HashMap::new(),
        &active,
        &executor,
        &mut HashMap::new(),
        &mut ReclaimedRoutes::default(),
        &mut SessionIdentities::default(),
        &mut PushBuffer::default(),
        &mut HashMap::new(),
        &mut HashMap::new(),
        &mut HashMap::new(),
        &mut HashMap::new(),
        &mut asks,
        &DispatchPathMetrics::new(),
        &RouteDeliverySessions::default(),
    );
    assert!(asks.is_empty());
    assert!(active.lock().unwrap().is_empty());
    frames
}

#[test]
fn deleted_root_reclaim_in_flight_call_is_outcome_unknown() {
    let frames = reclaim_test_request(false);
    let terminal = frames
        .iter()
        .find(|frame| frame.header.ty == FrameType::Error)
        .unwrap();
    assert_eq!(
        (
            terminal.header.channel,
            terminal.header.epoch,
            terminal.header.corr
        ),
        (19, 3, 78)
    );
    let error: ErrorBody = serde_json::from_slice(&terminal.body).unwrap();
    assert_eq!(error.code, "outcome_unknown_root_reclaimed");
    assert!(error.message.contains("may have run partly"));
    assert!(error.message.contains("must not be re-sent automatically"));
}

#[test]
fn deleted_root_reclaim_pending_permission_is_route_reclaimed() {
    let frames = reclaim_test_request(true);
    let terminal = frames
        .iter()
        .find(|frame| frame.header.ty == FrameType::Error)
        .unwrap();
    assert_eq!(
        (
            terminal.header.channel,
            terminal.header.epoch,
            terminal.header.corr
        ),
        (19, 3, 78)
    );
    let error: ErrorBody = serde_json::from_slice(&terminal.body).unwrap();
    assert_eq!(error.code, "route_reclaimed");
    assert!(error.message.contains("project root was removed"));
    assert!(error.message.contains("reopened"));
    assert_eq!(
        frames.last().unwrap().header.ty,
        FrameType::Goodbye,
        "permission terminal must precede Goodbye"
    );
}

/// The control for the deleted-root reclamation above: a root whose
/// directory still EXISTS must stay retained while it holds a bound route,
/// even with every other reap precondition satisfied. Without this, the
/// suite cannot tell "reclaim roots that are provably gone" apart from
/// "reap any root that looks idle" — the second would tear down live
/// sessions, and both satisfy the deleted-root tests.
#[test]
fn live_root_with_bound_route_is_never_reclaimed() {
    let (_root_dir, root) = test_root("live-bound-root-retained");
    let ctx = test_ctx();
    ctx.mark_subc_unbound();
    let executor = Arc::new(Executor::new());
    assert!(executor.register_actor(root.clone(), Arc::clone(&ctx)));

    let route = RouteChannel {
        channel: 7,
        epoch: 1,
    };
    let mut meta = RootMeta::new(Instant::now() - IDLE_ROOT_TTL - Duration::from_secs(1));
    meta.unbound_quiesced = true;
    let mut live_roots = HashMap::from([(root.clone(), meta)]);
    let root_channels = HashMap::from([(root.clone(), HashSet::from([route]))]);

    // Sweep three times because reclamation requires the root path to be
    // observed missing on two CONSECUTIVE sweeps. A single sweep would pass
    // here even if reclamation were wrongly unconditional, since the first
    // absence never reclaims on its own.
    for _ in 0..3 {
        let outcome = reap_idle_roots(
            Instant::now(),
            &mut live_roots,
            &HashMap::new(),
            &root_channels,
            &executor,
            &DispatchPathMetrics::new(),
        );
        assert!(
            outcome.forgotten_deleted_roots.is_empty(),
            "a root whose directory exists must never be forgotten"
        );
    }

    assert!(live_roots.contains_key(&root), "live root must be retained");
    assert!(
        executor.actor_registered(&root),
        "live root's actor must survive"
    );
    assert!(
        root.as_path().exists(),
        "test vehicle must keep the directory alive; otherwise this control proves nothing"
    );
}

#[test]
fn deleted_root_is_not_reclaimed_on_first_absence_observation() {
    let (root_dir, root) = test_root("deleted-root-first-observation");
    let ctx = test_ctx();
    ctx.mark_subc_unbound();
    let executor = Arc::new(Executor::new());
    assert!(executor.register_actor(root.clone(), ctx));
    root_dir.close().expect("delete project root");

    let mut meta = RootMeta::new(Instant::now());
    meta.unbound_quiesced = true;
    let mut live_roots = HashMap::from([(root.clone(), meta)]);
    let outcome = reap_idle_roots(
        Instant::now(),
        &mut live_roots,
        &HashMap::new(),
        &HashMap::new(),
        &executor,
        &DispatchPathMetrics::new(),
    );

    assert!(outcome.forgotten_deleted_roots.is_empty());
    assert!(live_roots.contains_key(&root));
    assert!(executor.actor_registered(&root));
}

fn spawn_background_for_root(
    ctx: &AppContext,
    root: &ProjectRootId,
    storage: &tempfile::TempDir,
    session_id: &str,
) -> (String, u32) {
    // Windows refuses to delete a directory that is a running process's
    // cwd (ERROR_SHARING_VIOLATION), so the task must not live inside the
    // project root these tests delete. The kill path matches on the task's
    // registered project_root, not its cwd, so pointing the cwd at task
    // storage keeps the association under test intact.
    let task_id = ctx
        .bash_background()
        .spawn(
            crate::sandbox_spawn::SpawnPlan::Unsandboxed,
            "sleep 30",
            session_id.to_string(),
            storage.path().to_path_buf(),
            HashMap::new(),
            crate::bash_background::HardKill::After(Duration::from_secs(60)),
            None,
            storage.path().to_path_buf(),
            8,
            true,
            false,
            Some(root.as_path().to_path_buf()),
        )
        .expect("spawn background task");
    let snapshot = ctx
        .bash_background()
        .status(
            &task_id,
            session_id,
            Some(root.as_path()),
            Some(storage.path()),
            0,
        )
        .expect("background task status");
    (task_id, snapshot.child_pid.expect("background child pid"))
}

fn wait_for_background_exit(pid: u32) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while crate::process_identity::is_process_alive(pid) {
        assert!(
            Instant::now() < deadline,
            "background task process survived kill"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn deleted_root_reclaims_background_task_after_two_absence_sweeps() {
    let (root_dir, root) = test_root("deleted-root-background-task");
    let storage = tempfile::tempdir().expect("task storage");
    let ctx = test_ctx();
    let (task_id, pid) = spawn_background_for_root(&ctx, &root, &storage, "reclaim-session");
    assert!(crate::process_identity::is_process_alive(pid));

    let executor = Arc::new(Executor::new());
    assert!(executor.register_actor(root.clone(), Arc::clone(&ctx)));
    assert!(executor.actor_is_idle(&root));
    root_dir.close().expect("delete project root");
    assert_eq!(
        root.as_path().metadata().unwrap_err().kind(),
        std::io::ErrorKind::NotFound,
        "the routing path must report a confirmed absence"
    );
    let mut live_roots = HashMap::from([(root.clone(), RootMeta::new(Instant::now()))]);
    let pending_binds = HashMap::new();
    let root_channels = HashMap::new();
    let metrics = DispatchPathMetrics::new();

    let first = reap_idle_roots(
        Instant::now(),
        &mut live_roots,
        &pending_binds,
        &root_channels,
        &executor,
        &metrics,
    );
    assert!(first.forgotten_deleted_roots.is_empty());
    assert_eq!(live_roots[&root].consecutive_missing_sweeps, 1);
    assert!(crate::process_identity::is_process_alive(pid));

    let outcome = reap_until_forgotten(
        &root,
        &mut live_roots,
        &pending_binds,
        &root_channels,
        &executor,
        &metrics,
    );
    assert_eq!(outcome.forgotten_deleted_roots, vec![root.clone()]);
    wait_for_background_exit(pid);

    let snapshot = ctx
        .bash_background()
        .status(
            &task_id,
            "reclaim-session",
            Some(root.as_path()),
            Some(storage.path()),
            0,
        )
        .expect("reclaimed task status");
    assert_eq!(snapshot.info.status, BgTaskStatus::Killed);
    assert_eq!(
        snapshot.info.status_reason.as_deref(),
        Some(crate::bash_background::registry::ROOT_RECLAIMED_REASON)
    );
    assert_eq!(
        serde_json::to_value(&snapshot).expect("serialize bash status")["status_reason"],
        crate::bash_background::registry::ROOT_RECLAIMED_REASON
    );
    let completion = ctx
        .bash_background()
        .drain_completions_for_session(Some("reclaim-session"))
        .pop()
        .expect("reclaimed task completion");
    assert_eq!(
        completion.status_reason.as_deref(),
        Some(crate::bash_background::registry::ROOT_RECLAIMED_REASON)
    );
}

#[test]
fn existing_unbound_root_keeps_background_task_alive_across_sweeps() {
    let (root_dir, root) = test_root("existing-root-background-task");
    let storage = tempfile::tempdir().expect("task storage");
    let ctx = test_ctx();
    ctx.mark_subc_unbound();
    let (task_id, pid) = spawn_background_for_root(&ctx, &root, &storage, "existing-session");

    let executor = Arc::new(Executor::new());
    assert!(executor.register_actor(root.clone(), Arc::clone(&ctx)));
    let mut meta = RootMeta::new(
        Instant::now()
            .checked_sub(IDLE_ROOT_TTL + Duration::from_secs(1))
            .expect("old root timestamp"),
    );
    meta.unbound_quiesced = true;
    let mut live_roots = HashMap::from([(root.clone(), meta)]);
    let pending_binds = HashMap::new();
    let root_channels = HashMap::new();
    let metrics = DispatchPathMetrics::new();

    for _ in 0..8 {
        reap_idle_roots(
            Instant::now(),
            &mut live_roots,
            &pending_binds,
            &root_channels,
            &executor,
            &metrics,
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(root_dir.path().exists());
    assert!(crate::process_identity::is_process_alive(pid));
    let snapshot = ctx
        .bash_background()
        .status(
            &task_id,
            "existing-session",
            Some(root.as_path()),
            Some(storage.path()),
            0,
        )
        .expect("existing task status");
    assert_eq!(snapshot.info.status, BgTaskStatus::Running);
    let _ = ctx.bash_background().kill(&task_id, "existing-session");
    wait_for_background_exit(pid);
}

#[test]
fn restored_root_between_absence_sweeps_keeps_background_task_alive() {
    let (root_dir, root) = test_root("restored-root-background-task");
    let storage = tempfile::tempdir().expect("task storage");
    let ctx = test_ctx();
    let (task_id, pid) = spawn_background_for_root(&ctx, &root, &storage, "restored-session");

    let executor = Arc::new(Executor::new());
    assert!(executor.register_actor(root.clone(), Arc::clone(&ctx)));
    root_dir.close().expect("delete project root");
    let mut live_roots = HashMap::from([(root.clone(), RootMeta::new(Instant::now()))]);
    let pending_binds = HashMap::new();
    let root_channels = HashMap::new();
    let metrics = DispatchPathMetrics::new();

    let first = reap_idle_roots(
        Instant::now(),
        &mut live_roots,
        &pending_binds,
        &root_channels,
        &executor,
        &metrics,
    );
    assert!(first.forgotten_deleted_roots.is_empty());
    std::fs::create_dir_all(root.as_path()).expect("restore project root");
    let second = reap_idle_roots(
        Instant::now(),
        &mut live_roots,
        &pending_binds,
        &root_channels,
        &executor,
        &metrics,
    );
    assert!(second.forgotten_deleted_roots.is_empty());
    assert!(crate::process_identity::is_process_alive(pid));
    let _ = ctx.bash_background().kill(&task_id, "restored-session");
    wait_for_background_exit(pid);
    // The test recreated the root after its TempDir was closed, so nothing
    // else removes it.
    let _ = std::fs::remove_dir_all(root.as_path());
}

#[test]
fn observing_root_again_resets_deleted_sweep_confirmation() {
    let (root_dir, root) = test_root("deleted-root-observation-reset");
    let ctx = test_ctx();
    ctx.mark_subc_unbound();
    let executor = Arc::new(Executor::new());
    assert!(executor.register_actor(root.clone(), ctx));
    root_dir.close().expect("delete project root");

    let mut meta = RootMeta::new(Instant::now());
    meta.unbound_quiesced = true;
    let mut live_roots = HashMap::from([(root.clone(), meta)]);
    let pending_binds = HashMap::new();
    let root_channels = HashMap::new();
    let metrics = DispatchPathMetrics::new();

    let first = reap_idle_roots(
        Instant::now(),
        &mut live_roots,
        &pending_binds,
        &root_channels,
        &executor,
        &metrics,
    );
    assert!(first.forgotten_deleted_roots.is_empty());

    std::fs::create_dir_all(root.as_path()).expect("restore project root");
    reap_idle_roots(
        Instant::now(),
        &mut live_roots,
        &pending_binds,
        &root_channels,
        &executor,
        &metrics,
    );
    std::fs::remove_dir_all(root.as_path()).expect("delete project root again");

    let after_reset = reap_idle_roots(
        Instant::now(),
        &mut live_roots,
        &pending_binds,
        &root_channels,
        &executor,
        &metrics,
    );
    assert!(after_reset.forgotten_deleted_roots.is_empty());
    assert!(live_roots.contains_key(&root));
    assert!(executor.actor_registered(&root));
}

#[test]
fn deleted_idle_root_is_fully_forgotten_and_status_counts_drop() {
    let (root_dir, root) = test_root("deleted-root-reap");
    let app = crate::test_app();
    let ctx = Arc::new(AppContext::from_app(
        Arc::clone(&app),
        Config {
            project_root: Some(root.as_path().to_path_buf()),
            ..Config::default()
        },
    ));
    ctx.set_canonical_cache_root(root.as_path().to_path_buf());
    ctx.mark_subc_unbound();
    let executor = Arc::new(Executor::new());
    assert!(executor.register_actor(root.clone(), Arc::clone(&ctx)));
    assert_eq!(app.actor_root_count(), 1);
    drop(ctx);
    root_dir.close().expect("delete project root");

    let mut meta = RootMeta::new(Instant::now());
    meta.unbound_quiesced = true;
    let mut live_roots = HashMap::from([(root.clone(), meta)]);
    let outcome = reap_until_forgotten(
        &root,
        &mut live_roots,
        &HashMap::new(),
        &HashMap::new(),
        &executor,
        &DispatchPathMetrics::new(),
    );
    assert_eq!(outcome.forgotten_deleted_roots, vec![root.clone()]);
    assert!(!executor.actor_registered(&root));
    assert!(!live_roots.contains_key(&root));
    wait_for_actor_root_count(&app, 0);

    let status_ctx = AppContext::from_app(app, Config::default());
    let status = status_ctx.build_status_snapshot();
    assert_eq!(status["runtime"]["live_actor_roots"], 0);
    assert_eq!(status["runtime"]["open_routes"], 0);
}

#[test]
fn deleted_root_reap_drops_synapse_runtime_on_async_frame_loop() {
    use aft_engine::search_state::rerank::{slot, SelectedBackend};
    use aft_engine::test_bridge::search_misc::rerank::synapse;

    let (root_dir, root) = test_root("deleted-root-synapse-runtime");
    let connection = tempfile::NamedTempFile::new().expect("connection file");
    let app = crate::test_app();
    let ctx = Arc::new(AppContext::from_app(
        Arc::clone(&app),
        Config {
            project_root: Some(root.as_path().to_path_buf()),
            ..Config::default()
        },
    ));
    ctx.set_canonical_cache_root(root.as_path().to_path_buf());
    ctx.mark_subc_bound();
    let mut inputs = slot::BuildInputs::from_config(&Config::default(), true);
    inputs.search_mut().rerank = Some(crate::config::RerankConfig {
        backend: Some(crate::config::RerankBackendKind::Synapse),
        ..Default::default()
    });
    inputs.semantic_mut().subc_connection_file = Some(connection.path().to_path_buf());
    inputs.semantic_mut().route_project_root = Some(root.as_path().to_path_buf());
    // An explicit pin needs no discovery server, but constructs the real
    // Synapse transport and its nested Tokio runtime on the build thread.
    ctx.rerank_slot().set_constructor_for_test(
        Arc::new(|inputs| {
            let backend = synapse::SynapseReranker::connect(
                inputs.semantic(),
                "test-reranker".into(),
                Some("test-pin".into()),
                100,
                true,
                Instant::now() + Duration::from_secs(5),
            )
            .map_err(|error| format!("{error:?}"))?;
            Ok(Some(SelectedBackend {
                backend: Arc::new(backend),
                fail_closed: false,
            }))
        }),
        Duration::ZERO,
    );
    ctx.rerank_slot().reconcile(inputs.clone());
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if matches!(
            ctx.rerank_slot().read(inputs.clone()),
            slot::Installed::Ready(_)
        ) {
            break;
        }
        assert!(Instant::now() < deadline, "Synapse backend never installed");
        std::thread::sleep(Duration::from_millis(1));
    }
    let executor = Arc::new(Executor::new());
    assert!(executor.register_actor(root.clone(), Arc::clone(&ctx)));
    let mut live_roots = HashMap::from([(root.clone(), RootMeta::new(Instant::now()))]);
    let root_channels = HashMap::from([(
        root.clone(),
        HashSet::from([RouteChannel {
            channel: 17,
            epoch: 1,
        }]),
    )]);
    root_dir.close().expect("delete bound project root");

    // Match run_subc_mode_inner: a current-thread runtime driving the
    // frame loop. A frame-loop context reference can outlive the detached
    // actor teardown, so its final drop must not rely on that thread.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("frame-loop runtime");
    runtime.block_on(async move {
        let metrics = DispatchPathMetrics::new();
        loop {
            let outcome = reap_idle_roots(
                Instant::now(),
                &mut live_roots,
                &HashMap::new(),
                &root_channels,
                &executor,
                &metrics,
            );
            if outcome.forgotten_deleted_roots.contains(&root) {
                break;
            }
            assert!(Instant::now() < deadline, "deleted root was never reaped");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert!(!executor.actor_registered(&root));
        assert!(!live_roots.contains_key(&root));
        // Wait for LSP shutdown and the actor's detached drop. This pins
        // the last reference to the async caller instead of racing it.
        while Arc::strong_count(&ctx) != 1 {
            assert!(Instant::now() < deadline, "actor teardown never finished");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert_eq!(app.actor_root_count(), 0);
        drop(ctx);
    });
}

#[test]
fn deleted_root_reap_blocker_census_is_exposed_in_health_metrics() {
    let (root_dir, root) = test_root("deleted-root-reap-census");
    let executor = Arc::new(Executor::new());
    assert!(executor.register_actor(root.clone(), test_ctx()));
    root_dir.close().expect("delete project root");

    let mut live_roots = HashMap::from([(root, RootMeta::new(Instant::now()))]);
    let metrics = DispatchPathMetrics::new();
    let outcome = reap_idle_roots(
        Instant::now(),
        &mut live_roots,
        &HashMap::new(),
        &HashMap::new(),
        &executor,
        &metrics,
    );
    assert_eq!(outcome.evicted, 0);

    let app = crate::test_app();
    let health_rollup_cache = HealthRollupCache::new();
    health_rollup_cache.refresh(&executor, &app);
    let report = build_health_report(
        &health_rollup_cache,
        &executor,
        &HashMap::new(),
        &metrics,
        &app,
    );
    let reap = report
        .metrics
        .as_ref()
        .and_then(|metrics| metrics.get("reap"))
        .expect("reap health metrics");
    assert_eq!(reap["deleted_retained"].as_u64(), Some(1));
    assert_eq!(reap["blockers"]["absence_unconfirmed"].as_u64(), Some(1));
    assert_eq!(reap["blockers"]["unbound_quiesced"].as_u64(), Some(0));
    assert_eq!(reap["blockers"]["actor_busy"].as_u64(), Some(0));
}

#[test]
fn connection_exit_quiesces_queued_maintenance_and_deleted_root_is_purged() {
    let (root_dir, root) = test_root("connection-exit-deleted-root");
    let executor = Arc::new(Executor::new());
    assert!(executor.register_actor(root.clone(), test_ctx()));

    let route = route_key(11, 1);
    let mut meta = RootMeta::new(Instant::now());
    meta.maintenance_pending = true;
    meta.maintenance_queued_kinds
        .push_back(MaintenanceDrainKind::CompletionDrains);
    let mut live_roots = HashMap::from([(root.clone(), meta)]);
    let mut pending_binds = HashMap::new();
    let mut routes = HashMap::from([(route, route_identity(&root, "abandoned"))]);
    let mut root_channels =
        RootChannels::from(HashMap::from([(root.clone(), HashSet::from([route]))]));
    let mut installed_route_epochs = HashMap::from([(route.channel, route.epoch)]);
    let mut route_bash_cancels = HashMap::new();
    let active_tool_calls: ActiveToolCalls = Arc::new(StdMutex::new(HashMap::new()));

    quiesce_connection_roots(
        &mut live_roots,
        &mut pending_binds,
        &mut routes,
        &mut root_channels,
        &mut installed_route_epochs,
        &mut route_bash_cancels,
        &active_tool_calls,
        &executor,
        &RouteDeliverySessions::default(),
        QuiescedLsp::ReapInBackground,
    );
    assert!(live_roots[&root].unbound_quiesced);
    assert!(!live_roots[&root].maintenance_pending);
    assert!(live_roots[&root].maintenance_queued_kinds.is_empty());
    assert!(routes.is_empty());
    assert!(root_channels.is_empty());

    root_dir.close().expect("delete project root");
    let metrics = DispatchPathMetrics::new();
    let outcome = reap_until_forgotten(
        &root,
        &mut live_roots,
        &pending_binds,
        &root_channels,
        &executor,
        &metrics,
    );
    let mut session_identity = SessionIdentities::default();
    let mut push_buffer = PushBuffer::default();
    let mut bg_subs = HashMap::new();
    let mut bg_sub_by_session = HashMap::new();
    let mut bg_wake_pending = BgWakePending::new();
    let mut bg_wake_epoch = HashMap::new();
    let mut pending_bash_asks = HashMap::new();
    let mut retry_buffer = HashMap::new();
    let mut reclaimed_routes = ReclaimedRoutes::default();
    for forgotten in &outcome.forgotten_deleted_roots {
        // Nothing was open on the abandoned route, so nothing is owed.
        let terminals = purge_deleted_root_residents(
            forgotten,
            &mut routes,
            &mut root_channels,
            &mut installed_route_epochs,
            &mut route_bash_cancels,
            &active_tool_calls,
            executor.as_ref(),
            &mut retry_buffer,
            &mut reclaimed_routes,
            &mut session_identity,
            &mut push_buffer,
            &mut bg_subs,
            &mut bg_sub_by_session,
            &mut bg_wake_pending,
            &mut bg_wake_epoch,
            &mut pending_bash_asks,
            &metrics,
            &RouteDeliverySessions::default(),
        );
        assert!(terminals.is_empty());
    }

    assert_eq!(outcome.forgotten_deleted_roots, vec![root.clone()]);
    assert!(!executor.actor_registered(&root));
    assert!(!live_roots.contains_key(&root));
}

#[test]
fn idle_lsp_sweep_reaps_one_package_while_bound_root_is_busy() {
    use aft_engine::test_bridge::search_misc::{
        lsp::manager::regression_tests::IdleLspFixture, IdleLspFixtureTestExt as _,
    };
    let fixture =
        IdleLspFixture::with_server_binary(crate::fake_lsp_test_helper::fake_server_binary);
    let root = ProjectRootId::from_path(fixture.config().project_root.as_ref().unwrap()).unwrap();
    fixture.ctx().mark_subc_bound();
    let executor = Executor::new();
    assert!(executor.register_actor(root.clone(), Arc::clone(fixture.ctx())));
    let mut roots = HashMap::from([(root.clone(), RootMeta::new(Instant::now()))]);
    for _ in 0..3 {
        fixture.hover(fixture.busy());
        let now = Instant::now();
        roots.get_mut(&root).unwrap().last_touched = now;
        reap_idle_lsp_servers(now, &roots, &executor);
    }
    fixture.assert_only_busy();
}

#[test]
fn quiesced_root_refuses_preserved_inspect_spawn_and_rebind_is_safe() {
    use crate::lsp::manager::ServerAttemptResult;
    use crate::lsp::registry::ServerKind;

    // The inspect below must not run while a deferred-inspect test has
    // armed its process-wide stat short-circuit: this request could take
    // that short-circuit and answer with an empty fresh result.
    let _serial = crate::tools_test_support::deferred_inspect_test_lock();
    let (_root_dir, root) = test_root("quiesced-root-lsp");
    std::fs::write(
        root.as_path().join("Cargo.toml"),
        "[package]\nname='quiesce'\nversion='0.1.0'\n",
    )
    .unwrap();
    let file = root.as_path().join("lib.rs");
    std::fs::write(&file, "pub fn f() {}\n").unwrap();
    let ctx = test_ctx();
    ctx.mark_subc_bound();
    ctx.update_config(|config| config.project_root = Some(root.as_path().to_path_buf()));
    ctx.set_harness(crate::harness::Harness::Opencode);
    let config = ctx.config().as_ref().clone();
    ctx.lsp().override_binary(
        ServerKind::Rust,
        crate::fake_lsp_test_helper::fake_server_binary(),
    );
    ctx.lsp()
        .set_extra_env("AFT_FAKE_LSP_IGNORE_SHUTDOWN".into(), "1".into());
    assert_eq!(
        aft_engine::test_bridge::search_misc::lsp::manager::settled_lsp(
            &mut ctx.lsp(),
            |startup_manager| startup_manager.ensure_server_for_file(&file, &config)
        )
        .len(),
        1
    );
    assert_eq!(ctx.lsp().active_client_count(), 1);
    let executor = Arc::new(Executor::new());
    assert!(executor.register_actor(root.clone(), Arc::clone(&ctx)));
    let mut roots = HashMap::from([(root.clone(), RootMeta::new(Instant::now()))]);
    quiesce_unbound_root(&root, &mut roots, &executor);
    assert_eq!(ctx.lsp().active_client_count(), 0);

    // An inspect job can retain this context across route teardown. Its
    // late start must be a coverage gap, not a new orphaned server.
    let snapshot = ctx
        .lsp()
        .resolve_applicable_servers_for_root(root.as_path(), &config)
        .unwrap();
    let denied = ctx.lsp_start_applicable_server_until(
        &snapshot,
        &snapshot.server_keys[0],
        &config,
        Instant::now() + Duration::from_secs(5),
    );
    assert!(denied.successful.is_empty());
    assert!(denied
        .failures
        .iter()
        .any(|failure| matches!(failure.result, ServerAttemptResult::ProjectClosed)));
    assert_eq!(ctx.lsp().active_client_count(), 0);

    let file_denied = aft_engine::test_bridge::search_misc::lsp::manager::settled_lsp(
        &mut ctx.lsp(),
        |startup_manager| startup_manager.ensure_server_for_file_detailed(&file, &config),
    );
    assert!(file_denied
        .attempts
        .iter()
        .any(|attempt| matches!(attempt.result, ServerAttemptResult::ProjectClosed)));
    assert_eq!(ctx.lsp().active_client_count(), 0);

    let inspect = serde_json::from_value::<crate::protocol::RawRequest>(serde_json::json!({
        "id": "inspect-closed-root", "command": "inspect", "scope": file,
        "sections": "diagnostics"
    }))
    .unwrap();
    let partial = serde_json::to_value(crate::commands::inspect::handle_inspect_tool_call(
        &inspect, &ctx,
    ))
    .unwrap();
    assert_eq!(
        partial["complete"], false,
        "closed project must not be reported clean: {partial:#}"
    );
    assert!(
        partial.to_string().contains("project closed"),
        "closed project must name its coverage gap: {partial:#}"
    );

    // The old server ignores shutdown, so the detached reaper overlaps
    // rebind. It must never kill the replacement from the new route.
    ctx.mark_subc_bound();
    ctx.lsp()
        .set_extra_env("AFT_FAKE_LSP_IGNORE_SHUTDOWN".into(), "0".into());
    assert_eq!(
        aft_engine::test_bridge::search_misc::lsp::manager::settled_lsp(
            &mut ctx.lsp(),
            |startup_manager| startup_manager.ensure_server_for_file(&file, &config)
        )
        .len(),
        1
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    while ctx.lsp_child_registry().health_snapshot().children_total > 1 {
        assert!(Instant::now() < deadline, "old client must be reaped");
        std::thread::sleep(Duration::from_millis(20));
    }
    ctx.lsp().drain_events();
    assert_eq!(ctx.lsp().active_client_count(), 1);
    assert_eq!(ctx.lsp_child_registry().health_snapshot().children_total, 1);
    ctx.lsp().shutdown_all();
}

/// A root with one running fake rust-analyzer that ignores Shutdown, bound
/// through `live_roots` as the module loop would hold it.
fn root_with_running_fake_server(
    name: &str,
    worker: bool,
) -> (
    tempfile::TempDir,
    ProjectRootId,
    Arc<AppContext>,
    Arc<Executor>,
    HashMap<ProjectRootId, RootMeta>,
    u32,
) {
    use crate::lsp::registry::ServerKind;

    let (root_dir, root) = test_root(name);
    std::fs::write(
        root.as_path().join("Cargo.toml"),
        "[package]\nname='quiesce'\nversion='0.1.0'\n",
    )
    .unwrap();
    let file = root.as_path().join("lib.rs");
    std::fs::write(&file, "pub fn f() {}\n").unwrap();
    let ctx = test_ctx();
    ctx.mark_subc_bound();
    if worker {
        ctx.disable_rust_cargo_for_worker();
    }
    ctx.update_config(|config| config.project_root = Some(root.as_path().to_path_buf()));
    let config = ctx.config().as_ref().clone();
    ctx.lsp().override_binary(
        ServerKind::Rust,
        crate::fake_lsp_test_helper::fake_server_binary(),
    );
    ctx.lsp()
        .set_extra_env("AFT_FAKE_LSP_IGNORE_SHUTDOWN".into(), "1".into());
    // Windows cannot delete the project while it is a child's cwd. The fake
    // moves outside it before initialization, without changing its LSP root.
    ctx.lsp().set_extra_env(
        "AFT_FAKE_LSP_CWD",
        &root.as_path().parent().unwrap().to_string_lossy(),
    );
    assert_eq!(
        aft_engine::test_bridge::search_misc::lsp::manager::settled_lsp(
            &mut ctx.lsp(),
            |startup_manager| startup_manager.ensure_server_for_file(&file, &config)
        )
        .len(),
        1
    );
    assert_eq!(ctx.lsp().active_client_count(), 1);
    let pids = ctx.lsp_child_registry().pids();
    assert_eq!(pids.len(), 1, "one tracked server child: {pids:?}");
    let executor = Arc::new(Executor::new());
    assert!(executor.register_actor(root.clone(), Arc::clone(&ctx)));
    let live_roots = HashMap::from([(root.clone(), RootMeta::new(Instant::now()))]);
    (root_dir, root, ctx, executor, live_roots, pids[0])
}

#[test]
fn daemon_head_read_and_cancel_do_not_wait_for_worker_analyzer_exit() {
    const WATCHDOG: Duration = Duration::from_secs(30);
    let (_dir, root, ctx, executor, mut roots, pid) =
        root_with_running_fake_server("head-promotion-liveness", true);
    let route = route_key(41, 1);
    let cancellation = JobCancellation::new();
    let active = Arc::new(StdMutex::new(HashMap::from([(
        (route, 1),
        ActiveToolCall {
            root_id: root.clone(),
            stop_key: None,
            cancellation: cancellation.clone(),
            detach_policy: RouteDetachPolicy::CancelOnDetach,
            tool: "inspect".into(),
            started_at: Instant::now(),
            request: RequestFrameMeta {
                ver: 1,
                flags: control_flags(),
                deadline: None,
            },
            answering: false,
        },
    )])));
    let held = ctx.lsp();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let dispatch = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let routes = HashMap::from([(route, route_identity(&root, "head"))]);
                let (writer, mut replies) = mpsc::channel(8);
                let (bash, _) = mpsc::channel(8);
                let (touch, _) = mpsc::channel(8);
                let (entries, _) = mpsc::unbounded_channel();
                let frame = Frame::build(
                    FrameType::Request,
                    control_flags(),
                    41,
                    1,
                    2,
                    br#"{"name":"read","arguments":{"path":"lib.rs"}}"#.to_vec(),
                )
                .unwrap();
                heap_module_future(|| async {
                    handle_tool_call(
                        &writer,
                        &frame,
                        None,
                        None,
                        PhaseTrace::new(Instant::now()),
                        &routes,
                        &HashMap::new(),
                        &ReclaimedRoutes::default(),
                        &mut roots,
                        &executor,
                        &active,
                        &Arc::default(),
                        &Arc::new(Notify::new()),
                        &PersistentCancelSignal::new(),
                        &bash,
                        &touch,
                        &Arc::new(DispatchPathMetrics::new()),
                        &mut HashMap::new(),
                        &mut HashMap::new(),
                        &mut 1,
                        &mut HashMap::new(),
                        &mut HashMap::new(),
                        &mut HashMap::new(),
                        &mut HashMap::new(),
                        |request, ctx| crate::commands::read::handle_read(&request, ctx),
                        &DeferredResponseSender {
                            entries,
                            wake: Default::default(),
                        },
                        false,
                        2 * 1024 * 1024,
                        &drain::ModuleDrainWindow::default(),
                        None,
                    )
                    .await
                })
                .await
                .unwrap();
                assert!(
                    cancel_active_tool_call(&active, &executor, route, 1, "Cancel frame").is_some()
                );
                let reply = tokio::time::timeout(WATCHDOG, replies.recv())
                    .await
                    .unwrap()
                    .unwrap();
                let _ = done_tx.send(reply);
            });
    });
    // Hold the manager with a live worker child so retirement cannot finish
    // until after both the read and the cancellation handler have run.
    let reply = done_rx.recv_timeout(WATCHDOG);
    let head_claimed = !held.rust_cargo_disabled_for_worker();
    let still_running = crate::process_identity::is_process_alive(pid);
    drop(held);
    dispatch.join().unwrap();
    let reply = reply.expect("head read and cancellation waited for the LSP manager");
    let body: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(reply.header.corr, 2);
    assert_eq!(reply.header.ty, FrameType::Response, "{body:#}");
    assert_ne!(body["isError"], true, "{body:#}");
    assert!(body.to_string().contains("pub fn f()"), "{body:#}");
    assert!(head_claimed, "the head claim must not wait for retirement");
    assert!(still_running && cancellation.cancel_requested_before_commit());
    let deadline = Instant::now() + WATCHDOG;
    while crate::process_identity::is_process_alive(pid) {
        assert!(Instant::now() < deadline, "worker analyzer was not retired");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn deleted_root_reclaim_shuts_down_running_lsp_without_registry_sweep() {
    let (root_dir, root, ctx, executor, mut live_roots, pid) =
        root_with_running_fake_server("deleted-root-lsp-reclaim", false);
    let bound = HashMap::from([(root.clone(), HashSet::from([route_key(31, 1)]))]);
    root_dir.close().expect("delete project root");
    let metrics = DispatchPathMetrics::new();
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let outcome = reap_idle_roots(
            Instant::now(),
            &mut live_roots,
            &HashMap::new(),
            &bound,
            &executor,
            &metrics,
        );
        if !outcome.forgotten_deleted_roots.is_empty() {
            assert_eq!(outcome.forgotten_deleted_roots, vec![root.clone()]);
            break;
        }
        assert!(Instant::now() < deadline, "deleted root was not retired");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!executor.actor_registered(&root));
    assert!(live_roots.is_empty());

    // Retiring the actor must stop its server without either the watcher
    // drain or the process-wide orphan sweep assisting the teardown.
    let deadline = Instant::now() + Duration::from_secs(15);
    while crate::process_identity::is_process_alive(pid) {
        assert!(
            Instant::now() < deadline,
            "retired root left LSP child {pid} running"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(ctx.lsp().server_count(), 0);
}

fn quiesce_whole_connection(
    live_roots: &mut HashMap<ProjectRootId, RootMeta>,
    executor: &Arc<Executor>,
    lsp: QuiescedLsp,
) {
    quiesce_connection_roots(
        live_roots,
        &mut HashMap::new(),
        &mut HashMap::new(),
        &mut RootChannels::default(),
        &mut HashMap::new(),
        &mut HashMap::new(),
        &Arc::new(StdMutex::new(HashMap::new())),
        executor,
        &RouteDeliverySessions::default(),
        lsp,
    );
}

/// When the module's connection ends, the exit phase that follows must be
/// the one owner of every running server, so it can stop them all under
/// its single shared budget and report each one. Connection teardown used
/// to detach them to per-root background reap threads, which could stop
/// every server first and leave the exit phase reporting `servers=0`.
#[test]
fn connection_end_quiesce_leaves_running_servers_for_the_exit_sweep() {
    use crate::lsp::manager::ServerAttemptResult;

    let (_root_dir, root, ctx, executor, mut live_roots, pid) =
        root_with_running_fake_server("connection-end-exit-sweep", false);
    quiesce_whole_connection(&mut live_roots, &executor, QuiescedLsp::LeaveForExitSweep);
    assert!(live_roots[&root].unbound_quiesced);
    assert_eq!(
        ctx.lsp().active_client_count(),
        1,
        "the exit sweep, not a background reap, must own the running server"
    );
    assert!(crate::process_identity::is_process_alive(pid));

    // The exit phase of `run_subc_mode_inner`: take every client and stop
    // them under one budget, killing the server that ignores Shutdown.
    let clients = ctx.lsp().take_all_clients();
    assert_eq!(clients.len(), 1);
    let outcome = crate::lsp::manager::LspManager::shutdown_at_process_exit(
        clients,
        ctx.lsp_child_registry(),
    );
    assert_eq!(outcome.graceful + outcome.forced, 1, "{outcome:?}");
    // The shared budget bounds the caller, not its detached reapers. A slow
    // Windows force-kill can leave the completion report pending at that
    // deadline. Require eventual process exit and registry cleanup instead;
    // neither a live leaked server nor a stale registry entry may remain.
    let deadline = Instant::now() + Duration::from_secs(30);
    while crate::process_identity::is_process_alive(pid)
        || ctx.lsp_child_registry().pids().contains(&pid)
    {
        assert!(
            Instant::now() < deadline,
            "exit sweep did not reap server {pid}: {outcome:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    // Admission stays closed: a late request (an inspect job that outlived
    // its route) cannot start a replacement server after the sweep.
    let config = ctx.config().as_ref().clone();
    let refused = ctx
        .lsp()
        .ensure_server_for_file_detailed(&root.as_path().join("lib.rs"), &config);
    assert!(refused
        .attempts
        .iter()
        .any(|attempt| matches!(attempt.result, ServerAttemptResult::ProjectClosed)));
    assert_eq!(ctx.lsp().active_client_count(), 0);
    assert!(ctx.lsp_child_registry().pids().is_empty());
}

/// A teardown that the process outlives has no exit sweep behind it, so
/// its servers must still be stopped by the background reap.
#[test]
fn connection_end_quiesce_without_exit_sweep_reaps_servers_in_background() {
    let (_root_dir, _root, ctx, executor, mut live_roots, pid) =
        root_with_running_fake_server("connection-end-background-reap", false);
    quiesce_whole_connection(&mut live_roots, &executor, QuiescedLsp::ReapInBackground);
    assert_eq!(ctx.lsp().active_client_count(), 0);
    // Hang guard only: the reap waits 25 ms for Shutdown, then terminates.
    let deadline = Instant::now() + Duration::from_secs(30);
    while crate::process_identity::is_process_alive(pid)
        || ctx.lsp_child_registry().pids().contains(&pid)
    {
        assert!(
            Instant::now() < deadline,
            "background reap left server {pid} running"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
#[ignore = "process thread census requires an isolated test process and real watchers"]
fn bound_roots_share_http_runtime_threads() {
    root_thread_census_regression();
}

fn root_thread_census_regression() {
    let _env_lock = crate::test_env::process_env_lock();
    struct ScopedEnv(&'static str, Option<std::ffi::OsString>);
    impl ScopedEnv {
        fn set(key: &'static str, value: &str) -> Self {
            let old = std::env::var_os(key);
            std::env::set_var(key, value);
            Self(key, old)
        }
    }
    impl Drop for ScopedEnv {
        fn drop(&mut self) {
            if let Some(old) = &self.1 {
                std::env::set_var(self.0, old);
            } else {
                std::env::remove_var(self.0);
            }
        }
    }
    let _env = ScopedEnv::set("AFT_TEST_DISABLE_FILE_WATCHER", "0");
    let _sync = ScopedEnv::set("AFT_TEST_SYNC_FILE_WATCHER_START", "1");
    let before = aft_engine::test_bridge::search_misc::thread_census();
    if !before.classified {
        return;
    }
    let executor = Arc::new(Executor::new());
    let mut roots = Vec::new();
    let mut models = Vec::new();
    for index in 0..4 {
        let (dir, root) = test_root(&format!("thread-census-{index}"));
        let ctx = inspect_context(root.as_path());
        ctx.set_canonical_cache_root(root.as_path().to_path_buf());
        ctx.mark_subc_bound();
        executor.register_actor(root.clone(), Arc::clone(&ctx));
        crate::commands::configure::ensure_project_watcher(&ctx);
        wait_for_watcher_count(&ctx, 1);
        models.push(
            crate::semantic_index::SemanticEmbeddingModel::from_config(
                &crate::config::SemanticBackendConfig {
                    backend: crate::config::SemanticBackend::OpenAiCompatible,
                    base_url: Some("http://127.0.0.1:1".to_owned()),
                    ..Default::default()
                },
            )
            .unwrap(),
        );
        roots.push((dir, root, ctx));
    }
    let bound = aft_engine::test_bridge::search_misc::thread_census();
    eprintln!("threads before={before:?} bound={bound:?}");
    assert!(bound.classified);
    assert!(
        bound.by_class["reqwest-internal-sync-runtime"]
            <= before.by_class["reqwest-internal-sync-runtime"] + 1,
        "embedding roots must share one blocking HTTP runtime"
    );
    for (_, _, ctx) in &roots {
        ctx.stop_watcher_runtime_in_background();
    }
    drop(models);
}

#[test]
fn same_root_higher_epoch_replacement_does_not_quiesce_between_generations() {
    let (_dir, root) = test_root("same-root-replacement");
    let route = route_key(7, 1);
    let installed_channels = HashMap::from([(root.clone(), HashSet::from([route]))]);
    let root_channels = HashMap::new();

    assert!(!route_removal_will_quiesce_root(
        &root,
        route,
        &installed_channels,
        false,
        Some(&root),
    ));
    assert!(route_removal_will_quiesce_root(
        &root,
        route,
        &installed_channels,
        false,
        None,
    ));
    assert!(!should_quiesce_removed_root(
        &root,
        &root_channels,
        false,
        Some(&root),
    ));
    assert!(should_quiesce_removed_root(
        &root,
        &root_channels,
        false,
        None,
    ));
    assert!(!should_quiesce_removed_root(
        &root,
        &root_channels,
        true,
        None,
    ));
}

#[test]
fn root_quiesces_only_after_its_last_route_is_removed_and_reactivates_on_bind() {
    let (_root_dir, root) = test_root("unbound-root-route-count");
    let executor = Arc::new(Executor::new());
    assert!(executor.register_actor(root.clone(), test_ctx()));
    let mut live_roots = HashMap::from([(root.clone(), RootMeta::new(Instant::now()))]);
    let mut root_channels = HashMap::from([(
        root.clone(),
        HashSet::from([route_key(7, 1), route_key(8, 1)]),
    )]);

    remove_root_channel(&mut root_channels, &root, route_key(7, 1));
    if !root_channels.contains_key(&root) {
        quiesce_unbound_root(&root, &mut live_roots, &executor);
    }
    assert!(!live_roots[&root].unbound_quiesced);

    remove_root_channel(&mut root_channels, &root, route_key(8, 1));
    if !root_channels.contains_key(&root) {
        quiesce_unbound_root(&root, &mut live_roots, &executor);
    }
    assert!(live_roots[&root].unbound_quiesced);

    live_roots
        .get_mut(&root)
        .expect("root metadata")
        .note_activity();
    assert!(
        live_roots[&root].unbound_quiesced,
        "late asynchronous activity must not reactivate an unbound root"
    );

    live_roots
        .get_mut(&root)
        .expect("root metadata")
        .reactivate_bound();
    assert!(!live_roots[&root].unbound_quiesced);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn parent_folder_last_route_close_stops_watcher_and_exclusion_retries() {
    let _env = crate::test_env::hermetic_git_env_guard();
    let (dir, root) = test_root("parent-last-route");
    let storage = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("child/.git")).unwrap();
    let ctx = test_ctx();
    ctx.mark_subc_bound();
    let request = crate::protocol::RawRequest {
        id: "parent-bind".into(),
        command: "configure".into(),
        session_id: None,
        lsp_hints: None,
        params: json!({
            "project_root": dir.path(), "storage_dir": storage.path(), "harness": "runner",
            "config": [{"tier": "user", "source": "/user/aft.jsonc", "doc": json!({

                "indexes": {"trigram": false, "semantic": false, "callgraph": false}
            }).to_string()}],
        }),
    };
    let _failure =
        aft_engine::test_bridge::search_misc::watcher_filter::force_exclusion_failure_for_test(
            root.as_path(),
        );
    assert!(crate::commands::configure::handle_configure(&request, &ctx).success);
    crate::commands::configure::drain_deferred_configure_maintenance(&ctx);
    let parent = crate::parent_search::session_for(&ctx).expect("parent session");
    assert!(parent.wait_rounds(1, Duration::from_secs(5)));
    wait_for_watcher_count(&ctx, 1);
    let counters = crate::context::watcher_counters_for_root(root.as_path());
    let deadline = Instant::now() + Duration::from_secs(15);
    while counters
        .snapshot()
        .exclusion_planning()
        .as_ref()
        .is_none_or(|plan| plan.attempts() < 2)
    {
        assert!(
            Instant::now() < deadline,
            "backend must exercise exclusion retries"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let executor = Arc::new(Executor::new());
    assert!(executor.register_actor(root.clone(), Arc::clone(&ctx)));
    let mut roots = HashMap::from([(root.clone(), RootMeta::new(Instant::now()))]);
    let mut channels = HashMap::from([(
        root.clone(),
        HashSet::from([route_key(7, 1), route_key(8, 1)]),
    )]);
    remove_root_channel(&mut channels, &root, route_key(7, 1));
    if !channels.contains_key(&root) {
        quiesce_unbound_root(&root, &mut roots, &executor);
    }
    assert!(ctx.watcher_runtime_active());
    assert!(!parent.stopped());
    remove_root_channel(&mut channels, &root, route_key(8, 1));
    if !channels.contains_key(&root) {
        quiesce_unbound_root(&root, &mut roots, &executor);
    }
    assert!(roots[&root].unbound_quiesced);
    assert!(
        !ctx.watcher_runtime_active(),
        "last parent route must stop its watcher"
    );
    wait_for_watcher_count(&ctx, 0);
    assert!(
        parent.stopped(),
        "last parent route must release its child readers"
    );
    assert!(crate::parent_search::session_for_root(root.as_path()).is_none());
    assert!(ctx.watcher_rx().lock().is_none());
    crate::commands::configure::ensure_project_watcher(&ctx);
    assert!(
        !ctx.watcher_runtime_active(),
        "unbound roots cannot reattach a watcher"
    );
    ctx.mark_subc_bound();
    roots.get_mut(&root).unwrap().reactivate_bound();
    assert!(crate::commands::configure::handle_configure(&request, &ctx).success);
    crate::commands::configure::drain_deferred_configure_maintenance(&ctx);
    let rebound = crate::parent_search::session_for(&ctx).expect("rebound parent session");
    assert!(!Arc::ptr_eq(&parent, &rebound));
    assert!(rebound.wait_rounds(1, Duration::from_secs(5)));
    wait_for_watcher_count(&ctx, 1);
    quiesce_unbound_root(&root, &mut roots, &executor);
    wait_for_watcher_count(&ctx, 0);
}

#[test]
fn allocator_pressure_relief_requires_every_root_to_be_idle() {
    let (_idle_dir, idle_root) = test_root("allocator-relief-idle");
    let (_active_dir, active_root) = test_root("allocator-relief-active");
    let now = Instant::now();
    let mut live_roots = HashMap::new();
    let mut idle = RootMeta::new(now);
    idle.last_touched = now - IDLE_ROOT_TTL - Duration::from_secs(1);
    live_roots.insert(idle_root, idle);
    let executor = Executor::new();
    assert!(process_has_been_idle(now, &live_roots, &executor));

    live_roots.insert(active_root.clone(), RootMeta::new(now));
    assert!(!process_has_been_idle(now, &live_roots, &executor));

    let active = live_roots
        .get_mut(&active_root)
        .expect("active root metadata");
    active.last_touched = now - IDLE_ROOT_TTL - Duration::from_secs(1);
    active.active_bash_waits = 1;
    assert!(!process_has_been_idle(now, &live_roots, &executor));
}

#[test]
fn pressure_relief_log_reports_before_and_after_measurements() {
    let allocator = crate::memory::AllocatorMemorySnapshot {
        status: "measured",
        #[cfg(target_os = "macos")]
        blocks_in_use: None,
        bytes_in_use: Some(8 * 1024 * 1024),
        size_allocated: Some(12 * 1024 * 1024),
        retained_slack_bytes: Some(4 * 1024 * 1024),
        retained_slack_label: crate::memory::ALLOCATOR_SLACK_LABEL,
        not_estimated: None,
        #[cfg(target_os = "linux")]
        jemalloc: None,
    };
    let relief = crate::memory::AllocatorPressureRelief {
        allocator_accounting_bytes: 3 * 1024 * 1024,
        allocator_accounting_source: crate::memory::RELIEF_ACCOUNTING_SOURCE_JEMALLOC,
        rss_drop_bytes: Some(3 * 1024 * 1024),
        phys_footprint_drop_bytes: None,
        rss_before_bytes: Some(20 * 1024 * 1024),
        rss_after_bytes: Some(17 * 1024 * 1024),
        phys_footprint_before_bytes: None,
        phys_footprint_after_bytes: None,
        allocator_before: allocator.clone(),
        allocator_after: crate::memory::AllocatorMemorySnapshot {
            size_allocated: Some(9 * 1024 * 1024),
            retained_slack_bytes: Some(1024 * 1024),
            ..allocator
        },
    };
    let message = pressure_relief_label(&relief);
    assert!(message.contains("RSS 20.0 MB -> 17.0 MB (dropped 3.0 MB)"));
    assert!(message.contains("phys footprint dropped not estimated"));
    assert!(message.contains("allocated 12.0 MB -> 9.0 MB"));
    assert!(message.contains("address-space slack 4.0 MB -> 1.0 MB"));
    assert!(message.contains("allocator accounting 3.0 MB (jemalloc_stats_resident_drop)"));
    assert!(!message.contains("released"));
}
