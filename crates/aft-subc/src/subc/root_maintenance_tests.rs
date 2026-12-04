//! Tests for scheduling and completing bounded root maintenance work.

use super::test_support::*;
use super::*;

#[test]
fn maintenance_bg_runtime_refresh_deduplicates_shared_db_items() {
    let (_dir_a, root_a) = test_root("health-metric-root-a");
    let (_dir_b, root_b) = test_root("health-metric-root-b");
    let duplicate_key = "match\0session-1\0bash-0000000000000001\0watch-00000001";
    let snapshots = HashMap::from([
        (root_a, HashSet::from([duplicate_key.to_string()])),
        (root_b, HashSet::from([duplicate_key.to_string()])),
    ]);
    let metrics = DispatchPathMetrics::new();

    record_bg_runtime_from_snapshots(&metrics, 2, 1, &snapshots);

    assert_eq!(metrics.bg_runtime_for_test(), (2, 1, 1));
}

pub(super) fn due_maintenance_jobs_without_actor_context(
    live_roots: &mut HashMap<ProjectRootId, RootMeta>,
    budget: usize,
    pending_bind_roots: &HashSet<ProjectRootId>,
) -> (Vec<(ProjectRootId, MaintenanceDrainKind)>, bool) {
    due_maintenance_jobs(
        live_roots,
        None,
        &HashMap::new(),
        &BgWakePending::new(),
        budget,
        pending_bind_roots,
    )
}

#[test]
fn due_maintenance_jobs_skip_poisoned_roots() {
    let (_healthy_dir, healthy_root) = test_root("maintenance-healthy");
    let (_poisoned_dir, poisoned_root) = test_root("maintenance-poisoned");
    let mut live_roots = HashMap::new();
    live_roots.insert(healthy_root.clone(), RootMeta::new(Instant::now()));
    let mut poisoned_meta = RootMeta::new(Instant::now());
    poisoned_meta.maintenance_poisoned = true;
    live_roots.insert(poisoned_root.clone(), poisoned_meta);

    let (due, deferred) = due_maintenance_jobs_without_actor_context(
        &mut live_roots,
        MAINTENANCE_SUBMIT_BUDGET,
        &HashSet::new(),
    );

    assert_eq!(due.len(), INITIAL_MAINTENANCE_JOB_COUNT);
    assert!(due.iter().all(|(root, _)| root == &healthy_root));
    assert!(!deferred);
    assert!(live_roots[&healthy_root].maintenance_pending);
    assert_eq!(
        live_roots[&healthy_root].maintenance_jobs_in_flight,
        INITIAL_MAINTENANCE_JOB_COUNT
    );
    assert!(!live_roots[&poisoned_root].maintenance_pending);
}

#[test]
fn due_maintenance_jobs_do_not_restart_quiesced_root_work() {
    let (_dir, root) = test_root("maintenance-unbound");
    let mut meta = RootMeta::new(Instant::now());
    meta.unbound_quiesced = true;
    let mut live_roots = HashMap::from([(root.clone(), meta)]);

    let (due, deferred) = due_maintenance_jobs_without_actor_context(
        &mut live_roots,
        MAINTENANCE_SUBMIT_BUDGET,
        &HashSet::new(),
    );

    assert!(due.is_empty());
    assert!(!deferred);
    assert!(!live_roots[&root].maintenance_pending);
}

#[test]
fn idle_bg_subscription_queues_no_jobs_until_a_wake_arrives() {
    let (_dir, root) = test_root("maintenance-idle-bg-subscription");
    let ctx = test_ctx();
    assert!(!ctx.completion_drains_have_work());

    let executor = Executor::new();
    assert!(executor.register_actor(root.clone(), ctx));
    let mut live_roots = HashMap::from([(root.clone(), RootMeta::new(Instant::now()))]);
    let session = route_identity(&root, "idle-session").task_identity();
    let channel = route_key(17, 1);
    let metrics = DispatchPathMetrics::new();
    let bg_sub_by_session =
        HashMap::from([((root.clone(), session.clone()), HashSet::from([channel]))]);
    let mut bg_wake_pending = BgWakePending::new();

    let (idle_tick_jobs, deferred) = due_maintenance_jobs(
        &mut live_roots,
        Some(&executor),
        &bg_sub_by_session,
        &bg_wake_pending,
        MAINTENANCE_SUBMIT_BUDGET,
        &HashSet::new(),
    );
    assert!(idle_tick_jobs.is_empty());
    assert!(!deferred);
    assert!(!live_roots[&root].maintenance_pending);

    // A completion can arm its wake after the idle tick's probes. The wake
    // remains loop-owned state, so the following tick must observe it.
    let mut bg_wake_epoch = HashMap::new();
    push::arm_bg_wake(
        root.clone(),
        session,
        channel,
        &mut bg_wake_pending,
        &mut bg_wake_epoch,
        &metrics,
    );
    let (next_tick_jobs, deferred) = due_maintenance_jobs(
        &mut live_roots,
        Some(&executor),
        &bg_sub_by_session,
        &bg_wake_pending,
        MAINTENANCE_SUBMIT_BUDGET,
        &HashSet::new(),
    );
    assert_eq!(
        next_tick_jobs,
        vec![(root, MaintenanceDrainKind::CompletionDrains)]
    );
    assert!(!deferred);
}

/// The Tier-2 refresh scheduler is ticked only from the watcher drain. A
/// root that falls quiet after its last edit has no watcher work left, so
/// gating the drain on watcher paths alone would leave the refresh the
/// scheduler has already promised waiting for the next file change.
#[test]
fn quiet_root_with_an_overdue_tier2_deadline_still_gets_a_watcher_drain() {
    let (_dir, root) = test_root("maintenance-tier2-deadline");
    let ctx = test_ctx();
    assert!(
        !ctx.watcher_drain_has_work(),
        "the fixture root has no watcher work"
    );
    assert!(
        !ctx.tier2_refresh_dispatch_due(),
        "a scheduler with no demand publishes no deadline"
    );

    let executor = Executor::new();
    assert!(executor.register_actor(root.clone(), Arc::clone(&ctx)));
    let mut live_roots = HashMap::from([(root.clone(), RootMeta::new(Instant::now()))]);
    let bg_sub_by_session = BgSubsBySession::new();
    let bg_wake_pending = BgWakePending::new();

    let (quiet_jobs, deferred) = due_maintenance_jobs(
        &mut live_roots,
        Some(&executor),
        &bg_sub_by_session,
        &bg_wake_pending,
        MAINTENANCE_SUBMIT_BUDGET,
        &HashSet::new(),
    );
    assert!(quiet_jobs.is_empty());
    assert!(!deferred);

    // Configure, one watcher batch, then silence: the debounce deadline
    // elapses with no watcher event left to carry a tick.
    let configured_at = Instant::now()
        .checked_sub(
            crate::inspect::tier2_scheduler::TIER2_REFRESH_COLD_CACHE_DELAY
                + crate::inspect::tier2_scheduler::TIER2_REFRESH_DEBOUNCE
                + Duration::from_secs(5),
        )
        .expect("monotonic clock is older than the scheduler's windows");
    ctx.reset_tier2_refresh_scheduler_at(configured_at);
    assert_eq!(
        ctx.tick_tier2_refresh_scheduler_at(configured_at + Duration::from_secs(1), 3),
        None
    );
    assert!(ctx.tier2_refresh_dispatch_due());
    assert!(!ctx.watcher_drain_has_work());

    let (due_jobs, deferred) = due_maintenance_jobs(
        &mut live_roots,
        Some(&executor),
        &bg_sub_by_session,
        &bg_wake_pending,
        MAINTENANCE_SUBMIT_BUDGET,
        &HashSet::new(),
    );
    assert_eq!(due_jobs, vec![(root, MaintenanceDrainKind::Watcher)]);
    assert!(!deferred);
}

/// The maintenance probes run on the frame loop, which also answers
/// health checks and routes requests. A probe that waits for its source's
/// lock parks the whole module for as long as another thread holds it,
/// so each probe must take a contended source as pending work instead.
#[test]
fn maintenance_probes_count_a_held_source_lock_as_pending_without_waiting() {
    use aft_engine::test_bridge::display_data::context::{
        hold_maintenance_probe_lock_for_test, MaintenanceProbeLock,
    };

    fn drain_kind(lock: MaintenanceProbeLock) -> MaintenanceDrainKind {
        match lock {
            MaintenanceProbeLock::WatcherReceiver
            | MaintenanceProbeLock::WatcherDrainSlice
            | MaintenanceProbeLock::Tier2RefreshScheduler => MaintenanceDrainKind::Watcher,
            MaintenanceProbeLock::LspManager => MaintenanceDrainKind::Lsp,
            MaintenanceProbeLock::ConfigureMaintenanceJobs
            | MaintenanceProbeLock::ParkedConfigureTail => MaintenanceDrainKind::ConfigureTail,
            MaintenanceProbeLock::SemanticIndexReceiver
            | MaintenanceProbeLock::SemanticRefreshEvents
            | MaintenanceProbeLock::SemanticRefreshWorker => MaintenanceDrainKind::CompletionDrains,
        }
    }

    // Generous for a probe that never waits, and far shorter than the
    // holder below would keep the lock if a probe did wait.
    const PROBE_DEADLINE: Duration = Duration::from_secs(5);

    for lock in MaintenanceProbeLock::ALL {
        let (_dir, root) = test_root("maintenance-probe-held-lock");
        let ctx = test_ctx();
        let executor = Arc::new(Executor::new());
        assert!(executor.register_actor(root.clone(), Arc::clone(&ctx)));

        // With nothing held the fixture root has no work of any kind, so
        // a pending kind below can only come from the held lock.
        let mut idle_roots = HashMap::from([(root.clone(), RootMeta::new(Instant::now()))]);
        let (idle_jobs, _) = due_maintenance_jobs(
            &mut idle_roots,
            Some(executor.as_ref()),
            &BgSubsBySession::new(),
            &BgWakePending::new(),
            MAINTENANCE_SUBMIT_BUDGET,
            &HashSet::new(),
        );
        assert!(idle_jobs.is_empty(), "{lock:?}: fixture root is not idle");

        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder_ctx = Arc::clone(&ctx);
        let holder = std::thread::spawn(move || {
            hold_maintenance_probe_lock_for_test(&holder_ctx, lock, || {
                held_tx.send(()).expect("held signal");
                let _ = release_rx.recv();
            });
        });
        held_rx
            .recv_timeout(PROBE_DEADLINE)
            .unwrap_or_else(|_| panic!("{lock:?}: holder never took the lock"));

        // Probe on its own thread so a probe that waits shows up as a
        // missed deadline rather than hanging the test.
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let probe_executor = Arc::clone(&executor);
        let probe_root = root.clone();
        let probe = std::thread::spawn(move || {
            let mut live_roots = HashMap::from([(probe_root, RootMeta::new(Instant::now()))]);
            let outcome = due_maintenance_jobs(
                &mut live_roots,
                Some(probe_executor.as_ref()),
                &BgSubsBySession::new(),
                &BgWakePending::new(),
                MAINTENANCE_SUBMIT_BUDGET,
                &HashSet::new(),
            );
            let _ = done_tx.send(outcome);
        });
        let outcome = done_rx.recv_timeout(PROBE_DEADLINE);
        release_tx.send(()).expect("release signal");
        holder.join().expect("holder thread");
        probe.join().expect("probe thread");

        let (jobs, deferred) = outcome
            .unwrap_or_else(|_| panic!("{lock:?}: maintenance probe waited for the held lock"));
        assert_eq!(
            jobs,
            vec![(root, drain_kind(lock))],
            "{lock:?}: a held source must count as pending work"
        );
        assert!(!deferred, "{lock:?}");
    }
}

/// Run `call` on its own thread while `hold` keeps a lock on another
/// thread, and return its result, or `None` if it did not finish within
/// `deadline` (it is then left to finish once the lock is released).
fn run_while_held<T: Send + 'static>(
    hold: impl FnOnce(Box<dyn FnOnce() + Send>) + Send + 'static,
    call: impl FnOnce() -> T + Send + 'static,
    deadline: Duration,
) -> Option<T> {
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        hold(Box::new(move || {
            held_tx.send(()).expect("held signal");
            let _ = release_rx.recv();
        }));
    });
    held_rx
        .recv_timeout(deadline)
        .expect("holder never took the lock");
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let caller = std::thread::spawn(move || {
        let _ = done_tx.send(call());
    });
    let outcome = done_rx.recv_timeout(deadline).ok();
    release_tx.send(()).expect("release signal");
    holder.join().expect("holder thread");
    caller.join().expect("caller thread");
    outcome
}

/// The maintenance scheduler reads the executor's actor map on the frame
/// loop; a busy scheduler defers the root to the next tick instead of
/// waiting for it.
#[test]
fn due_maintenance_jobs_defer_a_root_while_the_scheduler_lock_is_held() {
    let (_dir, root) = test_root("maintenance-scheduler-held");
    let ctx = test_ctx();
    let executor = Arc::new(Executor::new());
    assert!(executor.register_actor(root.clone(), ctx));
    let holder_executor = Arc::clone(&executor);
    let probe_executor = Arc::clone(&executor);
    let probe_root = root.clone();
    let outcome = run_while_held(
        move |while_held| holder_executor.hold_state_lock_for_test(while_held),
        move || {
            let mut live_roots = HashMap::from([(probe_root, RootMeta::new(Instant::now()))]);
            due_maintenance_jobs(
                &mut live_roots,
                Some(probe_executor.as_ref()),
                &BgSubsBySession::new(),
                &BgWakePending::new(),
                MAINTENANCE_SUBMIT_BUDGET,
                &HashSet::new(),
            )
        },
        Duration::from_secs(5),
    );
    let (jobs, deferred) =
        outcome.expect("maintenance scheduling waited for the executor state lock");
    assert!(jobs.is_empty());
    assert!(
        deferred,
        "a busy scheduler defers the root to the next tick"
    );
}

#[test]
fn post_bind_configure_and_completion_jobs_are_queued_in_order() {
    let (_dir, root) = test_root("maintenance-post-bind");
    let mut live_roots = HashMap::new();
    live_roots.insert(root.clone(), RootMeta::new(Instant::now()));

    queue_post_bind_configure_and_completion_maintenance(&root, &mut live_roots);
    queue_post_bind_configure_and_completion_maintenance(&root, &mut live_roots);

    let meta = live_roots.get(&root).expect("root metadata");
    assert!(meta.maintenance_pending);
    assert_eq!(meta.maintenance_jobs_in_flight, 0);
    assert_eq!(
        meta.maintenance_queued_kinds
            .iter()
            .copied()
            .collect::<Vec<_>>(),
        vec![
            MaintenanceDrainKind::ConfigureTail,
            MaintenanceDrainKind::CompletionDrains,
        ]
    );

    let (due, deferred) = due_maintenance_jobs_without_actor_context(
        &mut live_roots,
        MAINTENANCE_SUBMIT_BUDGET,
        &HashSet::new(),
    );

    assert_eq!(
        due,
        vec![
            (root.clone(), MaintenanceDrainKind::ConfigureTail),
            (root.clone(), MaintenanceDrainKind::CompletionDrains),
        ]
    );
    assert!(!deferred);
    assert_eq!(live_roots[&root].maintenance_jobs_in_flight, 2);
    assert!(live_roots[&root].maintenance_queued_kinds.is_empty());
}

/// Many roots binding in one burst each queue a configure tail. The loop
/// must admit them a few at a time and never run more than the cap at
/// once, while every root's other drains keep running.
#[test]
fn configure_tails_of_a_bind_burst_are_admitted_gradually() {
    const ROOTS: usize = 40;
    let mut live_roots = HashMap::new();
    let mut _dirs = Vec::new();
    for index in 0..ROOTS {
        let (dir, root_id) = test_root(&format!("tail-burst-{index}"));
        let mut meta = RootMeta::new(Instant::now());
        meta.maintenance_pending = true;
        meta.maintenance_queued_kinds.extend([
            MaintenanceDrainKind::ConfigureTail,
            MaintenanceDrainKind::CompletionDrains,
        ]);
        live_roots.insert(root_id, meta);
        _dirs.push(dir);
    }
    let tails = |due: &[(ProjectRootId, MaintenanceDrainKind)]| {
        due.iter()
            .filter(|(_, kind)| *kind == MaintenanceDrainKind::ConfigureTail)
            .map(|(root, _)| root.clone())
            .collect::<Vec<_>>()
    };

    let (first, deferred) =
        due_maintenance_jobs_without_actor_context(&mut live_roots, usize::MAX, &HashSet::new());
    assert!(deferred);
    assert_eq!(tails(&first).len(), CONFIGURE_TAIL_ADMISSIONS_PER_TICK);
    assert_eq!(
        first
            .iter()
            .filter(|(_, kind)| *kind == MaintenanceDrainKind::CompletionDrains)
            .count(),
        ROOTS,
        "a held tail must not hold the root's other drains"
    );

    let mut running = tails(&first);
    while running.len() < CONFIGURE_TAIL_CONCURRENCY {
        let (next, _) = due_maintenance_jobs_without_actor_context(
            &mut live_roots,
            usize::MAX,
            &HashSet::new(),
        );
        let admitted = tails(&next);
        assert!(!admitted.is_empty());
        assert!(admitted.len() <= CONFIGURE_TAIL_ADMISSIONS_PER_TICK);
        running.extend(admitted);
    }
    assert_eq!(running.len(), CONFIGURE_TAIL_CONCURRENCY);
    let (at_cap, deferred) =
        due_maintenance_jobs_without_actor_context(&mut live_roots, usize::MAX, &HashSet::new());
    assert!(deferred);
    assert!(
        tails(&at_cap).is_empty(),
        "no tail starts while the cap is full"
    );

    // One tail finishes; exactly one slot opens.
    let finished = running.remove(0);
    let meta = live_roots.get_mut(&finished).unwrap();
    meta.configure_tail_in_flight = false;
    note_maintenance_completion(meta, None, false, false);
    let (after_one, _) =
        due_maintenance_jobs_without_actor_context(&mut live_roots, usize::MAX, &HashSet::new());
    assert_eq!(tails(&after_one).len(), 1);
    let still_waiting = live_roots
        .values()
        .filter(|meta| {
            meta.maintenance_queued_kinds
                .contains(&MaintenanceDrainKind::ConfigureTail)
        })
        .count();
    assert_eq!(still_waiting, ROOTS - CONFIGURE_TAIL_CONCURRENCY - 1);
}

#[test]
fn due_maintenance_jobs_defers_unsubmitted_roots_without_marking_pending() {
    let mut live_roots = HashMap::new();
    let mut root_ids = Vec::new();
    let mut _dirs = Vec::new();
    for index in 0..4 {
        let (dir, root_id) = test_root(&format!("maintenance-budget-{index}"));
        live_roots.insert(root_id.clone(), RootMeta::new(Instant::now()));
        root_ids.push(root_id);
        _dirs.push(dir);
    }

    let small_budget = INITIAL_MAINTENANCE_JOB_COUNT + 1;
    let (first_due, first_deferred) =
        due_maintenance_jobs_without_actor_context(&mut live_roots, small_budget, &HashSet::new());

    assert_eq!(first_due.len(), small_budget);
    assert!(first_deferred);
    let first_due_set: HashSet<_> = first_due.into_iter().map(|(root, _)| root).collect();
    assert!(first_due_set
        .iter()
        .all(|root| live_roots[root].maintenance_pending));
    assert!(first_due_set
        .iter()
        .any(|root| !live_roots[root].maintenance_queued_kinds.is_empty()));

    let all_roots: HashSet<_> = root_ids.into_iter().collect();
    let deferred_roots: HashSet<_> = all_roots.difference(&first_due_set).cloned().collect();
    assert!(deferred_roots
        .iter()
        .all(|root| !live_roots[root].maintenance_pending));
}

#[test]
fn due_maintenance_jobs_defers_pending_bind_roots() {
    let (_bind_dir, bind_root) = test_root("maintenance-pending-bind");
    let (_healthy_dir, healthy_root) = test_root("maintenance-no-bind");
    let mut live_roots = HashMap::new();
    live_roots.insert(bind_root.clone(), RootMeta::new(Instant::now()));
    live_roots.insert(healthy_root.clone(), RootMeta::new(Instant::now()));
    let pending_bind_roots = HashSet::from([bind_root.clone()]);

    let (due, deferred) = due_maintenance_jobs_without_actor_context(
        &mut live_roots,
        usize::MAX,
        &pending_bind_roots,
    );

    assert_eq!(due.len(), INITIAL_MAINTENANCE_JOB_COUNT);
    assert!(due.iter().all(|(root, _)| root == &healthy_root));
    assert!(!deferred);
    assert!(!live_roots[&bind_root].maintenance_pending);
    assert!(live_roots[&bind_root].maintenance_queued_kinds.is_empty());
}

#[test]
fn maintenance_pending_survives_requeue_and_clears_after_final_batch() {
    let (_dir, root) = test_root("maintenance-requeue");
    let mut live_roots = HashMap::new();
    live_roots.insert(root.clone(), RootMeta::new(Instant::now()));
    let (due, deferred) =
        due_maintenance_jobs_without_actor_context(&mut live_roots, usize::MAX, &HashSet::new());
    assert_eq!(due.len(), INITIAL_MAINTENANCE_JOB_COUNT);
    assert!(due.iter().all(|(due_root, _)| due_root == &root));
    assert!(!deferred);

    let meta = live_roots.get_mut(&root).unwrap();
    note_maintenance_completion(meta, Some(MaintenanceDrainKind::Watcher), false, false);
    assert!(meta.maintenance_pending);
    assert_eq!(
        meta.maintenance_jobs_in_flight,
        INITIAL_MAINTENANCE_JOB_COUNT - 1
    );
    assert_eq!(meta.maintenance_queued_kinds.len(), 1);

    let (requeued, deferred) =
        due_maintenance_jobs_without_actor_context(&mut live_roots, 1, &HashSet::new());
    assert_eq!(
        requeued,
        vec![(root.clone(), MaintenanceDrainKind::Watcher)]
    );
    assert!(!deferred);
    let meta = live_roots.get_mut(&root).unwrap();
    assert_eq!(
        meta.maintenance_jobs_in_flight,
        INITIAL_MAINTENANCE_JOB_COUNT
    );
    assert!(meta.maintenance_queued_kinds.is_empty());

    for _ in 0..INITIAL_MAINTENANCE_JOB_COUNT {
        note_maintenance_completion(meta, None, false, false);
    }
    assert!(!meta.maintenance_pending);
    assert_eq!(meta.maintenance_jobs_in_flight, 0);
}

#[cfg(unix)]
#[path = "tests/rust_check_maintenance.rs"]
mod rust_check_maintenance;

#[tokio::test]
async fn quiesced_lsp_maintenance_drains_final_events_without_resubmission_loop() {
    let (_dir, root) = test_root("quiesced-lsp-drain");
    let ctx = Arc::new(crate::test_context(
        crate::context::default_language_provider_factory(),
        crate::config::Config::default(),
    ));
    ctx.set_unbound_build_abandon_grace_for_test(Duration::ZERO);
    let executor = Arc::new(Executor::new());
    assert!(executor.register_actor(root.clone(), Arc::clone(&ctx)));
    ctx.mark_subc_bound();
    let mut live_roots = HashMap::from([(root.clone(), RootMeta::new(Instant::now()))]);
    quiesce_unbound_root(&root, &mut live_roots, &executor);
    let metrics = Arc::new(DispatchPathMetrics::new());
    let (tx, mut rx) = mpsc::channel(4);
    // Detached readers can still send final receipts during shutdown.
    // Repeated bursts must be consumed rather than retained until rebind.
    for _ in 0..4 {
        let _reader = aft_engine::test_bridge::search_misc::lsp::manager::regression_tests::enqueue_maintenance_backlog_for_test(&mut ctx.lsp(), root.as_path());
        for remaining in [1, 0] {
            let (due, _) = due_maintenance_jobs(
                &mut live_roots,
                Some(&executor),
                &BgSubsBySession::new(),
                &BgWakePending::new(),
                usize::MAX,
                &HashSet::new(),
            );
            assert_eq!(due, vec![(root.clone(), MaintenanceDrainKind::Lsp)]);
            submit_maintenance_job(
                &executor,
                root.clone(),
                MaintenanceDrainKind::Lsp,
                Vec::new(),
                &tx,
                &metrics,
            );
            let completion = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(completion.response.success, "{:?}", completion.response);
            note_maintenance_completion(
                live_roots.get_mut(&root).unwrap(),
                completion.requeue_kind,
                false,
                true,
            );
            assert_eq!(ctx.lsp().pending_event_count_for_test(), remaining);
        }
    }

    for _ in 0..256 {
        let (due, _) = due_maintenance_jobs(
            &mut live_roots,
            Some(&executor),
            &BgSubsBySession::new(),
            &BgWakePending::new(),
            usize::MAX,
            &HashSet::new(),
        );
        assert!(due.is_empty(), "a drained quiesced root must stay idle");
    }
    assert_eq!(ctx.lsp().pending_event_count_for_test(), 0);

    ctx.mark_subc_bound();
    ctx.lsp().resume();
    live_roots.get_mut(&root).unwrap().unbound_quiesced = false;
    ctx.lsp()
        .enqueue_event_for_test(crate::lsp::client::LspEvent::Notification {
            server_kind: crate::lsp::registry::ServerKind::Rust,
            root: root.as_path().to_path_buf(),
            method: "custom/rebound".into(),
            params: None,
        });
    submit_maintenance_job(
        &executor,
        root,
        MaintenanceDrainKind::Lsp,
        Vec::new(),
        &tx,
        &metrics,
    );
    let rebound = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(rebound.response.success);
    assert_eq!(ctx.lsp().pending_event_count_for_test(), 0);
}

#[tokio::test]
async fn contended_lsp_maintenance_does_not_requeue_without_progress() {
    let (_dir, root) = test_root("lsp-contention-requeue");
    let ctx = Arc::new(crate::test_context(
        crate::context::default_language_provider_factory(),
        crate::config::Config::default(),
    ));
    let executor = Arc::new(Executor::new());
    assert!(executor.register_actor(root.clone(), Arc::clone(&ctx)));
    let metrics = Arc::new(DispatchPathMetrics::new());
    let (tx, mut rx) = mpsc::channel(4);
    let mut held = ctx.lsp();
    let _reader = aft_engine::test_bridge::search_misc::lsp::manager::regression_tests::enqueue_maintenance_backlog_for_test(&mut held, root.as_path());
    let total = held.pending_event_count_for_test();
    submit_maintenance_job(
        &executor,
        root.clone(),
        MaintenanceDrainKind::Lsp,
        Vec::new(),
        &tx,
        &metrics,
    );
    let completion = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await;
    drop(held);
    let completion = completion.expect("a contended drain must finish").unwrap();
    assert!(completion.response.success);
    assert_eq!(
        completion.requeue_kind, None,
        "zero progress must not immediately spin the maintenance lane"
    );
    assert_eq!(
        ctx.lsp().pending_event_count_for_test(),
        total,
        "contention consumes no events"
    );

    // A fresh scheduling turn, rather than a completion-driven loop, is
    // still allowed to retry the source. No events have been lost or taken.
    let held = ctx.lsp();
    let mut live_roots = HashMap::from([(root.clone(), RootMeta::new(Instant::now()))]);
    let (due, _) = due_maintenance_jobs(
        &mut live_roots,
        Some(&executor),
        &BgSubsBySession::new(),
        &BgWakePending::new(),
        usize::MAX,
        &HashSet::new(),
    );
    assert_eq!(
        due.iter()
            .filter(|(_, kind)| *kind == MaintenanceDrainKind::Lsp)
            .count(),
        1
    );
    drop(held);
    submit_maintenance_job(
        &executor,
        root.clone(),
        MaintenanceDrainKind::Lsp,
        Vec::new(),
        &tx,
        &metrics,
    );
    let partial = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        partial.requeue_kind,
        Some(MaintenanceDrainKind::Lsp),
        "a progressing partial batch requeues"
    );
    assert_eq!(ctx.lsp().pending_event_count_for_test(), 1);
    submit_maintenance_job(
        &executor,
        root,
        MaintenanceDrainKind::Lsp,
        Vec::new(),
        &tx,
        &metrics,
    );
    let final_batch = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(final_batch.requeue_kind, None);
    assert_eq!(ctx.lsp().pending_event_count_for_test(), 0);
}

#[test]
fn maintenance_requeue_drops_while_bind_is_pending() {
    let (_dir, root) = test_root("maintenance-bind-requeue");
    let mut live_roots = HashMap::new();
    live_roots.insert(root.clone(), RootMeta::new(Instant::now()));
    let (due, _) =
        due_maintenance_jobs_without_actor_context(&mut live_roots, usize::MAX, &HashSet::new());
    assert_eq!(due.len(), INITIAL_MAINTENANCE_JOB_COUNT);

    let meta = live_roots.get_mut(&root).unwrap();
    note_maintenance_completion(meta, Some(MaintenanceDrainKind::Watcher), false, true);

    assert_eq!(
        meta.maintenance_jobs_in_flight,
        INITIAL_MAINTENANCE_JOB_COUNT - 1
    );
    assert!(meta.maintenance_queued_kinds.is_empty());
    assert!(meta.maintenance_pending);
}

#[test]
fn parked_lsp_completion_never_requiesces_or_cancels_a_pending_bind() {
    let mut meta = RootMeta::new(Instant::now());
    meta.unbound_quiesced = true;

    assert!(!should_requiesce_after_maintenance(
        &meta,
        MaintenanceDrainKind::Lsp,
        false,
    ));
    assert!(!should_requiesce_after_maintenance(
        &meta,
        MaintenanceDrainKind::ConfigureTail,
        true,
    ));
    assert!(should_requiesce_after_maintenance(
        &meta,
        MaintenanceDrainKind::ConfigureTail,
        false,
    ));
}

#[test]
fn maintenance_pending_clears_and_poison_stops_requeue_after_fatal() {
    let (_dir, root) = test_root("maintenance-fatal");
    let mut live_roots = HashMap::new();
    live_roots.insert(root.clone(), RootMeta::new(Instant::now()));
    let (due, _) =
        due_maintenance_jobs_without_actor_context(&mut live_roots, usize::MAX, &HashSet::new());
    assert_eq!(due.len(), INITIAL_MAINTENANCE_JOB_COUNT);

    let meta = live_roots.get_mut(&root).unwrap();
    note_maintenance_completion(meta, Some(MaintenanceDrainKind::Watcher), true, false);
    assert!(meta.maintenance_poisoned);
    assert!(meta.maintenance_queued_kinds.is_empty());

    for _ in 1..INITIAL_MAINTENANCE_JOB_COUNT {
        note_maintenance_completion(meta, None, false, false);
    }
    assert!(!meta.maintenance_pending);
    assert_eq!(meta.maintenance_jobs_in_flight, 0);
}

#[cfg(test)]
use aft_engine::test_bridge::display_data::AppContextTestExt as _;
#[cfg(test)]
use aft_engine::test_bridge::display_data::RetrySlotTestExt as _;
#[cfg(test)]
use aft_engine::test_bridge::search_misc::BuildInputsTestExt as _;
#[cfg(test)]
use aft_engine::test_bridge::search_misc::LspClientTestExt as _;
#[cfg(test)]
use aft_engine::test_bridge::search_misc::LspManagerTestExt as _;
#[cfg(test)]
#[cfg(not(windows))]
use aft_engine::test_bridge::search_misc::WatcherCountersSnapshotTestExt as _;

#[cfg(test)]
#[cfg(not(windows))]
use aft_engine::test_bridge::search_misc::WatcherExclusionPlanningSnapshotTestExt as _;
