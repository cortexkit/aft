//! Binds that run beside readers, maintenance tails and parked writers.

use super::*;

/// After a daemon restart every session of a root rebinds while that root's
/// configure tail runs one long unit that cannot step aside (artifact and view
/// loads on a large root). A rebind of an unchanged root only reads the
/// published configuration and records its session, so each of the herd must
/// be answered beside the running tail, not after it.
#[test]
fn bind_herd_is_answered_beside_a_same_root_tail_stuck_in_one_long_step() {
    const BINDS: usize = 16;
    let executor = test_executor(4, 2, 2, 2);
    let (_dir, root) = test_root("bind-herd-beside-tail");
    assert!(executor.register_actor(root.clone(), test_ctx()));

    let (tail_started_tx, tail_started_rx) = crossbeam_channel::bounded::<()>(1);
    let (release_tail_tx, release_tail_rx) = crossbeam_channel::bounded::<()>(1);
    let tail = executor.submit_maintenance_async(
        root.clone(),
        Lane::MaintenanceCommit,
        "subc-maintenance-drain-configure-tail-herd".to_string(),
        Box::new(move |_| {
            tail_started_tx.send(()).expect("signal tail start");
            // A tail stage that never polls for waiting writers, like a long
            // stage on a large root that cannot step aside.
            let _ = release_tail_rx.recv_timeout(Duration::from_secs(30));
            ok("tail")
        }),
    );
    tail_started_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("tail starts");

    let submitted_at = Instant::now();
    let (answered_tx, answered_rx) = crossbeam_channel::unbounded::<Duration>();
    let waiters = (0..BINDS)
        .map(|index| {
            let (bind, _token) = submit_repeatable_bind(
                &executor,
                &root,
                &format!("subc-bind-herd-{index}"),
                move |_| {
                    assert!(current_bind_gate_is_shared());
                    ok(format!("subc-bind-herd-{index}"))
                },
            );
            let answered = answered_tx.clone();
            thread::spawn(move || {
                if let Ok(response) = bind.blocking_recv() {
                    assert!(response.success);
                    let _ = answered.send(submitted_at.elapsed());
                }
            })
        })
        .collect::<Vec<_>>();
    let deadline = Instant::now() + BIND_STORM_ACK_BOUND;
    let mut latencies = Vec::new();
    while latencies.len() < BINDS {
        match answered_rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(latency) => latencies.push(latency),
            Err(_) => break,
        }
    }
    let answered_beside_tail = latencies.len();

    let _ = release_tail_tx.send(());
    assert!(recv_async(tail, "herd tail").success);
    for waiter in waiters {
        waiter.join().expect("bind waiter");
    }
    assert_eq!(
        answered_beside_tail, BINDS,
        "only {answered_beside_tail} of {BINDS} same-root binds were answered within \
         {BIND_STORM_ACK_BOUND:?} while the tail held one long step: {latencies:?}"
    );
}

/// A bind admitted beside a tail that turns out to need exclusive use of the
/// actor hands its worker back and is queued again as a writer. The polling
/// tail sees that writer and steps aside, and the bind runs again, this time
/// exclusively, from the start.
///
/// The tail starts polling only after the bind's shared attempt has begun.
/// A freshly submitted bind already counts as a waiting writer while it sits
/// in the queue, so a tail that polls in the moment between the submit and
/// the scheduler admitting the bind steps aside for it; the bind then finds
/// the actor free and correctly runs exclusively on its first attempt, and
/// there is no shared attempt to observe. Waiting for the shared attempt
/// means the only writer the tail can see is the bind queued again.
#[test]
fn bind_needing_exclusive_use_is_rerun_after_a_polling_tail_steps_aside() {
    let executor = test_executor(4, 2, 2, 2);
    let (_dir, root) = test_root("bind-rerun-exclusive");
    assert!(executor.register_actor(root.clone(), test_ctx()));

    let (tail_started_tx, tail_started_rx) = crossbeam_channel::bounded::<()>(1);
    let (shared_attempt_tx, shared_attempt_rx) = crossbeam_channel::bounded::<()>(1);
    let tail = executor.submit_maintenance_async(
        root.clone(),
        Lane::MaintenanceCommit,
        "subc-maintenance-drain-configure-tail-rerun".to_string(),
        Box::new(move |_| {
            tail_started_tx.send(()).expect("signal tail start");
            // If the bind is never admitted beside the tail, give up waiting
            // and poll anyway: the bind then runs only exclusively and the
            // assertions below report it instead of the test hanging.
            let _ = shared_attempt_rx.recv_timeout(Duration::from_secs(5));
            for step in 0..500 {
                if current_actor_writer_waiting() {
                    return ok(format!("stepped-aside-after-{step}"));
                }
                thread::sleep(Duration::from_millis(20));
            }
            ok("ran-to-completion")
        }),
    );
    tail_started_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("tail starts");

    let runs = Arc::new(Mutex::new(Vec::<bool>::new()));
    let recorded = Arc::clone(&runs);
    let submitted_at = Instant::now();
    let (bind, _token) = submit_repeatable_bind(&executor, &root, "subc-bind-rerun", move |_| {
        let shared = current_bind_gate_is_shared();
        recorded.lock().push(shared);
        if shared {
            let _ = shared_attempt_tx.try_send(());
        }
        if request_exclusive_rerun() {
            return Response::error("subc-bind-rerun", "configure_needs_exclusive", "rerun");
        }
        ok("subc-bind-rerun")
    });
    let response = recv_async(bind, "rerun bind");
    let waited = submitted_at.elapsed();
    let tail_response = recv_async(tail, "rerun tail");

    assert!(response.success, "{:?}", response.data);
    assert_eq!(
        *runs.lock(),
        vec![true, false],
        "shared attempt, then exclusive"
    );
    assert!(
        tail_response.id.starts_with("stepped-aside-after-"),
        "the tail must observe the requeued bind: {}",
        tail_response.id
    );
    assert!(
        waited < Duration::from_secs(1),
        "the bind waited {waited:?}"
    );
}

/// A cancel after the token returns to pending but before the worker's full
/// probe must be settled by the worker without queuing exclusive writer demand.
#[test]
fn bind_cancelled_during_the_requeue_handoff_is_settled_without_queuing() {
    let executor = Arc::new(test_executor(4, 2, 2, 2));
    let (_dir, root) = test_root("bind-requeue-handoff-cancel");
    assert!(executor.register_actor(root.clone(), test_ctx()));
    let (_epoch, waiting_writers, _detached) = actor_epoch_and_demand(&executor, &root);

    let (tail_started_tx, tail_started_rx) = crossbeam_channel::bounded::<()>(1);
    let (release_tail_tx, release_tail_rx) = crossbeam_channel::bounded::<()>(1);
    let tail = executor.submit_maintenance_async(
        root.clone(),
        Lane::MaintenanceCommit,
        "subc-maintenance-drain-configure-tail-handoff".to_string(),
        Box::new(move |_| {
            tail_started_tx.send(()).expect("signal tail start");
            let _ = release_tail_rx.recv();
            ok("tail")
        }),
    );
    tail_started_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("tail starts");

    let (token_tx, token_rx) = crossbeam_channel::bounded::<JobCancellation>(1);
    let (cancelled_tx, cancelled_rx) = crossbeam_channel::bounded::<JobCancelOutcome>(1);
    {
        let executor = Arc::clone(&executor);
        let root = root.clone();
        set_requeue_handoff_hook_for_test("subc-bind-handoff", move || {
            let token = token_rx
                .recv_timeout(Duration::from_secs(30))
                .expect("bind token");
            let _ = cancelled_tx.send(executor.cancel_job(&root, &token));
        });
    }
    let (mut bind, token) = submit_repeatable_bind(&executor, &root, "subc-bind-handoff", |_| {
        if request_exclusive_rerun() {
            return Response::error("subc-bind-handoff", "configure_needs_exclusive", "rerun");
        }
        ok("subc-bind-handoff")
    });
    token_tx.send(token).expect("hand the token to the hook");
    let cancel = cancelled_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("the hook ran in the handoff window");

    // The tail still holds the actor, so cancellation must settle before execution.
    let deadline = Instant::now() + Duration::from_secs(30);
    let response = loop {
        if let Ok(response) = bind.try_recv() {
            break Some(response);
        }
        if Instant::now() >= deadline {
            break None;
        }
        thread::sleep(Duration::from_millis(2));
    };
    let demand_while_tail_held = waiting_writers.load(Ordering::Acquire);
    let _ = release_tail_tx.send(());
    assert!(recv_async(tail, "handoff tail").success);
    let response = match response {
        Some(response) => response,
        None => {
            let late = recv_async(bind, "late handoff bind");
            panic!(
                "the cancelled bind was answered only after the tail let go \
                 (writer demand while held: {demand_while_tail_held}): {:?}",
                late.data
            );
        }
    };

    assert_eq!(cancel, JobCancelOutcome::RunningSignalled);
    assert_eq!(response.data["code"], "request_cancelled");
    assert_eq!(
        demand_while_tail_held, 0,
        "no cancelled writer demand queued"
    );
}

/// Cancellation after the worker's full probe must be settled by the scheduler,
/// not left as exclusive writer demand behind an existing reader.
#[test]
fn bind_cancelled_after_the_worker_probe_is_settled_without_queuing() {
    let executor = Arc::new(test_executor(4, 2, 2, 2));
    let (_dir, root) = test_root("bind-after-worker-probe-cancel");
    assert!(executor.register_actor(root.clone(), test_ctx()));
    let (_epoch, waiting_writers, _detached) = actor_epoch_and_demand(&executor, &root);
    let reader = StuckReader::start(&executor, &root, "after-probe-reader", "read");
    let (parked_tx, parked_rx) = crossbeam_channel::bounded(1);
    let (release_tx, release_rx) = crossbeam_channel::bounded(1);
    set_requeue_after_probe_hook_for_test("subc-bind-after-worker-probe", move || {
        parked_tx.send(()).expect("signal post-probe handoff");
        let _ = release_rx.recv();
    });
    let (mut bind, token) =
        submit_repeatable_bind(&executor, &root, "subc-bind-after-worker-probe", |_| {
            assert!(
                request_exclusive_rerun(),
                "the held reader forces a shared attempt"
            );
            ok("subc-bind-after-worker-probe")
        });
    parked_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("the worker's cancellation probe passed");
    let cancel = executor.cancel_job(&root, &token);
    release_tx.send(()).expect("release post-probe handoff");

    // The reader prevents an incorrectly queued exclusive rerun from answering.
    let response = try_recv_within(&mut bind, Duration::from_secs(30));
    let demand_while_reader_held = waiting_writers.load(Ordering::Acquire);
    let queued_while_reader_held = {
        let state = executor.inner.state.lock();
        state.actors[&root].has_queued_mutating_job("subc-bind-after-worker-probe")
    };
    assert!(reader.finish().success);
    let response = response.unwrap_or_else(|| {
        let late = recv_async(bind, "late post-probe cancellation");
        panic!(
            "scheduler left a cancelled post-probe requeue behind the reader \
             (writer demand: {demand_while_reader_held}, queued: {queued_while_reader_held}): {:?}",
            late.data
        );
    });
    assert_eq!(cancel, JobCancelOutcome::RunningSignalled);
    assert!(!response.success);
    assert_eq!(response.data["code"], "request_cancelled");
    assert_eq!(
        demand_while_reader_held, 0,
        "no cancelled writer demand queued"
    );
    assert!(!queued_while_reader_held, "cancelled bind was queued");
}

/// A bind sent back for exclusive use waits in the actor's queue, not on a
/// worker: every worker but the tail's stays idle, it counts as a waiting
/// writer, its diagnostics say why it waits, and cancelling it removes it
/// and its writer demand at once.
#[test]
fn requeued_bind_waits_off_worker_names_its_blockers_and_cancels_cleanly() {
    let executor = test_executor(4, 2, 2, 2);
    let (_dir, root) = test_root("bind-requeued-cancel");
    let ctx = test_ctx();
    assert!(executor.register_actor(root.clone(), Arc::clone(&ctx)));
    let (_epoch, waiting_writers, _detached) = actor_epoch_and_demand(&executor, &root);

    let (tail_started_tx, tail_started_rx) = crossbeam_channel::bounded::<()>(1);
    let (release_tail_tx, release_tail_rx) = crossbeam_channel::bounded::<()>(1);
    let tail = executor.submit_maintenance_async(
        root.clone(),
        Lane::MaintenanceCommit,
        "subc-maintenance-drain-configure-tail-cancel".to_string(),
        Box::new(move |ctx| {
            ctx.note_configure_tail_stage(Some("view_load"));
            tail_started_tx.send(()).expect("signal tail start");
            let _ = release_tail_rx.recv_timeout(Duration::from_secs(30));
            ctx.note_configure_tail_stage(None);
            ok("tail")
        }),
    );
    tail_started_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("tail starts");

    let (bind, token) = submit_repeatable_bind(&executor, &root, "subc-bind-requeued", |_| {
        if request_exclusive_rerun() {
            return Response::error("subc-bind-requeued", "configure_needs_exclusive", "rerun");
        }
        ok("subc-bind-requeued")
    });
    let snapshot = wait_for_bind_snapshot(
        &executor,
        &root,
        "subc-bind-requeued",
        Duration::from_secs(5),
        |snapshot| {
            snapshot.configure_state == "queued"
                && snapshot
                    .blockers
                    .iter()
                    .any(|blocker| blocker == "rerun_as_exclusive_writer")
        },
    );
    let idle_workers = executor.inner.state.lock().idle_workers;
    let total_workers = executor.inner.state.lock().config.total_workers();
    let demand_while_queued = waiting_writers.load(Ordering::Acquire);
    let cancel = executor.cancel_job(&root, &token);
    let demand_after_cancel = waiting_writers.load(Ordering::Acquire);
    let _ = release_tail_tx.send(());
    let response = recv_async(bind, "cancelled bind");
    assert!(recv_async(tail, "cancel tail").success);

    let snapshot = snapshot.expect("the bind is queued again for exclusive use");
    assert!(
        snapshot
            .configure_phase_timings
            .as_deref()
            .is_some_and(|phases| phases.contains("requeued_exclusive=")),
        "{:?}",
        snapshot.configure_phase_timings
    );
    assert!(
        snapshot
            .blockers
            .iter()
            .any(|blocker| blocker.starts_with("configure_tail_stage(stage=view_load,")),
        "{:?}",
        snapshot.blockers
    );
    assert_eq!(
        idle_workers,
        total_workers - 1,
        "only the tail may hold a worker"
    );
    assert_eq!(demand_while_queued, 1, "the queued bind is writer demand");
    assert_eq!(cancel, JobCancelOutcome::QueuedRemoved);
    assert_eq!(demand_after_cancel, 0);
    assert!(!response.success);
    assert_eq!(response.data["code"], "request_cancelled");
}

/// A bind waiting for the epoch write gate (held here the way a detached
/// view publication holds it) watches its cancellation, so a cancelled bind
/// frees its worker without waiting for the gate.
#[test]
fn cancelled_bind_waiting_for_the_epoch_frees_its_worker() {
    let executor = test_executor(4, 2, 2, 2);
    let (_dir, root) = test_root("bind-cancel-epoch-wait");
    assert!(executor.register_actor(root.clone(), test_ctx()));
    let (epoch, _waiting, _detached) = actor_epoch_and_demand(&executor, &root);
    let writer = epoch.write();

    let (bind, token) = executor.submit_cancellable_async(
        root.clone(),
        Lane::Mutating,
        "subc-bind-epoch-wait".to_string(),
        Box::new(|_| ok("subc-bind-epoch-wait")),
    );
    let running = wait_for_bind_snapshot(
        &executor,
        &root,
        "subc-bind-epoch-wait",
        Duration::from_secs(5),
        |snapshot| snapshot.configure_state == "running",
    );
    let cancel = executor.cancel_job(&root, &token);
    let mut bind = bind;
    let deadline = Instant::now() + Duration::from_secs(30);
    let response = loop {
        if let Ok(response) = bind.try_recv() {
            break Some(response);
        }
        if Instant::now() >= deadline {
            break None;
        }
        thread::sleep(Duration::from_millis(5));
    };
    drop(writer);

    assert!(running.is_some(), "the bind was dispatched");
    assert_eq!(cancel, JobCancelOutcome::RunningSignalled);
    let response = response.expect("a cancelled bind must not wait for the epoch");
    assert_eq!(response.data["code"], "request_cancelled");
}

/// A detached view publication holds the epoch write gate for its install,
/// and while it holds it may also wait for the process-wide publication lock
/// behind other roots' installs, so the hold can outlast one install. An
/// exclusive route bind that finds the gate held therefore backs off in the
/// actor's queue, holding no worker, and runs once the gate is free.
#[test]
fn repeatable_bind_blocked_by_a_detached_writer_backs_off_without_a_worker() {
    let executor = test_executor(4, 2, 2, 2);
    let (_dir, root) = test_root("bind-detached-writer-backoff");
    assert!(executor.register_actor(root.clone(), test_ctx()));
    let (epoch, _waiting, _detached) = actor_epoch_and_demand(&executor, &root);
    let writer = epoch.write();

    let runs = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&runs);
    let (bind, _token) = submit_repeatable_bind(&executor, &root, "subc-bind-backoff", move |_| {
        counted.fetch_add(1, Ordering::AcqRel);
        ok("subc-bind-backoff")
    });
    let deadline = Instant::now() + Duration::from_secs(30);
    let queued = loop {
        // Observe queue ownership and worker accounting under the same lock.
        // Retry attempts can consume a worker briefly, so their frequency in a
        // wall-clock sample is not evidence that a worker waits for the gate.
        {
            let state = executor.inner.state.lock();
            let snapshot = state.bind_blocker_snapshot(&root, "subc-bind-backoff");
            if snapshot.configure_state == "queued"
                && snapshot
                    .blockers
                    .iter()
                    .any(|blocker| blocker == "rerun_as_exclusive_writer")
            {
                break Some((state.idle_workers, state.config.total_workers()));
            }
        }
        if Instant::now() >= deadline {
            break None;
        }
        thread::sleep(Duration::from_millis(2));
    };
    let ran_while_held = runs.load(Ordering::Acquire);
    drop(writer);
    let response = recv_async(bind, "backoff bind");

    let (idle_workers, total_workers) =
        queued.expect("the bind waits in the queue, not on a worker");
    assert_eq!(
        idle_workers, total_workers,
        "a queued retry must own no worker"
    );
    assert_eq!(ran_while_held, 0);
    assert!(response.success);
    assert_eq!(runs.load(Ordering::Acquire), 1);
}

/// The epoch lock is task-fair, so a reader waits behind a parked writer even
/// while only readers hold it. With a detached view publication parked on the
/// write gate behind a running tail, a shared bind must not block taking its
/// hold: it is queued again as an exclusive writer at once. The parked
/// publication also counts as writer demand, so the tail can step aside.
#[test]
fn shared_bind_does_not_block_behind_a_parked_publication_writer() {
    let executor = test_executor(4, 2, 2, 2);
    let (_dir, root) = test_root("bind-parked-publication");
    assert!(executor.register_actor(root.clone(), test_ctx()));
    let (epoch, _waiting, detached) = actor_epoch_and_demand(&executor, &root);

    let (tail_started_tx, tail_started_rx) = crossbeam_channel::bounded::<()>(1);
    let (release_tail_tx, release_tail_rx) = crossbeam_channel::bounded::<()>(1);
    let (saw_writer_tx, saw_writer_rx) = crossbeam_channel::bounded::<()>(1);
    let tail = executor.submit_maintenance_async(
        root.clone(),
        Lane::MaintenanceCommit,
        "subc-maintenance-drain-configure-tail-publication".to_string(),
        Box::new(move |_| {
            tail_started_tx.send(()).expect("signal tail start");
            let mut saw_writer = false;
            loop {
                if !saw_writer && current_actor_writer_waiting() {
                    saw_writer = true;
                    let _ = saw_writer_tx.send(());
                }
                if release_tail_rx
                    .recv_timeout(Duration::from_millis(1))
                    .is_ok()
                {
                    break;
                }
            }
            ok(format!("saw-writer-{saw_writer}"))
        }),
    );
    tail_started_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("tail starts");

    // A detached publication, counted as the view-publication thread counts
    // itself, parks on the write gate behind the tail's read hold.
    let publication = {
        let epoch = Arc::clone(&epoch);
        let detached = Arc::clone(&detached);
        thread::spawn(move || {
            detached.fetch_add(1, Ordering::AcqRel);
            let guard = epoch.write();
            detached.fetch_sub(1, Ordering::AcqRel);
            drop(guard);
        })
    };
    let parked_deadline = Instant::now() + Duration::from_secs(15);
    while !epoch.is_locked_exclusive() {
        assert!(Instant::now() < parked_deadline, "publication never parked");
        thread::sleep(Duration::from_millis(1));
    }

    let runs = Arc::new(Mutex::new(Vec::<bool>::new()));
    let recorded = Arc::clone(&runs);
    let (bind, _token) =
        submit_repeatable_bind(&executor, &root, "subc-bind-publication", move |_| {
            recorded.lock().push(current_bind_gate_is_shared());
            ok("subc-bind-publication")
        });
    let requeued = wait_for_bind_snapshot(
        &executor,
        &root,
        "subc-bind-publication",
        Duration::from_secs(30),
        |snapshot| {
            snapshot.configure_state == "queued"
                && snapshot
                    .blockers
                    .iter()
                    .any(|blocker| blocker == "rerun_as_exclusive_writer")
        },
    );
    let tail_saw_writer = saw_writer_rx.recv_timeout(Duration::from_secs(30)).is_ok();
    let _ = release_tail_tx.send(());
    let tail_response = recv_async(tail, "publication tail");
    publication.join().expect("publication thread");
    let response = recv_async(bind, "publication bind");

    let requeued = requeued.expect("the bind was queued again instead of blocking on the lock");
    assert!(
        requeued
            .blockers
            .iter()
            .any(|blocker| blocker == "detached_view_publication_writer_waiting"),
        "{:?}",
        requeued.blockers
    );
    assert!(tail_saw_writer, "the tail sees writer demand");
    assert_eq!(tail_response.id, "saw-writer-true");
    assert!(response.success);
    assert_eq!(*runs.lock(), vec![false], "the bind ran once, exclusively");
}

/// The reserved bind workers run route-bind configures only. An edit queued
/// on the same root ahead of a bind must not ride the bind pass onto a
/// reserved worker (a long edit would then hold it); it waits for the general
/// pool, and the bind is admitted ahead of it.
#[test]
fn reserved_bind_workers_run_only_binds_and_the_bind_jumps_a_queued_edit() {
    let executor = test_executor(4, 2, 2, 2);
    let pool_size = executor.pool_size();
    let mut dirs = Vec::new();

    let (busy_started_tx, busy_started_rx) = crossbeam_channel::unbounded::<()>();
    let (release_busy_tx, release_busy_rx) = crossbeam_channel::unbounded::<()>();
    let mut busy = Vec::new();
    for index in 0..pool_size {
        let (dir, root) = test_root(&format!("reserve-only-busy-{index}"));
        assert!(executor.register_actor(root.clone(), test_ctx()));
        dirs.push(dir);
        let started = busy_started_tx.clone();
        let release = release_busy_rx.clone();
        busy.push(executor.submit_async(
            root,
            Lane::PureRead,
            format!("busy-{index}"),
            Box::new(move |_| {
                let _ = started.send(());
                let _ = release.recv();
                ok("busy")
            }),
        ));
    }
    for occupied in 0..pool_size {
        busy_started_rx
            .recv_timeout(Duration::from_secs(30))
            .unwrap_or_else(|_| panic!("general worker {occupied} occupied"));
    }

    let (_dir, root) = test_root("reserve-only-target");
    assert!(executor.register_actor(root.clone(), test_ctx()));
    let edit_started = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let edit_flag = Arc::clone(&edit_started);
    let (release_edit_tx, release_edit_rx) = crossbeam_channel::bounded::<()>(1);
    let edit = executor.submit_async(
        root.clone(),
        Lane::Mutating,
        "edit-before-bind".to_string(),
        Box::new(move |_| {
            edit_flag.store(true, Ordering::SeqCst);
            let _ = release_edit_rx.recv();
            ok("edit")
        }),
    );
    let (bind_started_tx, bind_started_rx) = crossbeam_channel::bounded::<bool>(1);
    let edit_seen_by_bind = Arc::clone(&edit_started);
    let bind = executor.submit_async(
        root,
        Lane::Mutating,
        "subc-bind-after-edit".to_string(),
        Box::new(move |_| {
            let _ = bind_started_tx.send(edit_seen_by_bind.load(Ordering::SeqCst));
            ok("bind")
        }),
    );

    let bind_start = bind_started_rx.recv_timeout(Duration::from_secs(30));
    // Hold the general pool a moment longer: the edit must not have found a
    // worker while only the reserved ones were free.
    thread::sleep(Duration::from_millis(100));
    let edit_ran_on_reserve = edit_started.load(Ordering::SeqCst);
    for _ in 0..pool_size {
        let _ = release_busy_tx.send(());
    }
    let _ = release_edit_tx.send(());
    assert!(recv_async(bind, "bind behind edit").success);
    assert!(recv_async(edit, "edit ahead of bind").success);
    for handle in busy {
        let _ = recv_async(handle, "busy read");
    }

    assert_eq!(
        bind_start,
        Ok(false),
        "the bind must start on a reserved worker, before the queued edit"
    );
    assert!(
        !edit_ran_on_reserve,
        "an edit must never start on a reserved bind worker"
    );
    assert_eq!(dirs.len(), pool_size);
}

/// A same-root read held on its worker and reported to the scheduler as
/// having run for longer than `READER_STUCK_CENSUS_AGE`, as an indexed grep
/// stuck on a pathological file is. Released when dropped.
struct StuckReader {
    response: Option<tokio::sync::oneshot::Receiver<Response>>,
    finished: Option<Response>,
    release: crossbeam_channel::Sender<()>,
}

impl StuckReader {
    fn start(executor: &Executor, root: &ProjectRootId, request_id: &str, tool: &str) -> Self {
        let (started_tx, started_rx) = crossbeam_channel::bounded::<()>(1);
        let (release_tx, release_rx) = crossbeam_channel::bounded::<()>(1);
        let id = request_id.to_string();
        let (response, _token) = executor.submit_tool_call_cancellable_async(
            root.clone(),
            Lane::PureRead,
            request_id.to_string(),
            tool,
            Box::new(move |_| {
                started_tx.send(()).expect("signal reader start");
                let _ = release_rx.recv();
                ok(id)
            }),
        );
        started_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("the reader starts");
        {
            let mut state = executor.inner.state.lock();
            let running = state
                .running_jobs
                .values_mut()
                .find(|job| job.root_id == *root && job.request_id == request_id)
                .expect("running reader census entry");
            running.started_at = Instant::now()
                .checked_sub(READER_STUCK_CENSUS_AGE + Duration::from_secs(1))
                .expect("monotonic clock is older than the stuck-reader age");
        }
        Self {
            response: Some(response),
            finished: None,
            release: release_tx,
        }
    }

    /// True while the reader's job has not answered.
    fn still_running(&mut self) -> bool {
        if self.finished.is_some() {
            return false;
        }
        match self.response.as_mut().map(|response| response.try_recv()) {
            Some(Ok(response)) => {
                self.finished = Some(response);
                false
            }
            _ => true,
        }
    }

    fn finish(mut self) -> Response {
        let _ = self.release.send(());
        if let Some(response) = self.finished.take() {
            return response;
        }
        recv_async(
            self.response.take().expect("reader response"),
            "stuck reader",
        )
    }
}

impl Drop for StuckReader {
    fn drop(&mut self) {
        // A failed assertion must not leave the reader parked on its worker.
        let _ = self.release.send(());
    }
}

/// A rebind of an unchanged root needs only a shared hold, so a read that has
/// run far longer than the route-bind deadline must not hold it up: the bind
/// is answered beside the reader, within the bound a bind storm is answered
/// in, while the reader is still running.
#[test]
fn shared_bind_is_answered_beside_a_reader_held_past_the_bind_deadline() {
    let executor = test_executor(6, 3, 4, 2);
    let (_dir, root) = test_root("shared-bind-beside-stuck-reader");
    assert!(executor.register_actor(root.clone(), test_ctx()));
    let mut reader = StuckReader::start(&executor, &root, "subc-1-789", "grep");

    let (mut bind, _token) =
        submit_repeatable_bind(&executor, &root, "subc-bind-beside-reader", |_| {
            Response::success(
                "subc-bind-beside-reader",
                serde_json::json!({ "shared": current_bind_gate_is_shared() }),
            )
        });
    let answered = try_recv_within(&mut bind, BIND_STORM_ACK_BOUND);
    let reader_held_at_answer = reader.still_running();
    let blockers = executor
        .try_bind_blocker_snapshot(&root, "subc-bind-beside-reader")
        .map(|snapshot| snapshot.blockers);
    let reader_response = reader.finish();
    if answered.is_none() {
        let _ = recv_async(bind, "bind after the reader released");
    }

    let answered = answered.unwrap_or_else(|| {
        panic!(
            "the bind was not answered within {BIND_STORM_ACK_BOUND:?} beside a stuck reader: \
             {blockers:?}"
        )
    });
    assert!(answered.success, "{:?}", answered.data);
    assert_eq!(
        answered.data["shared"], true,
        "the bind held the gate shared"
    );
    assert!(reader_held_at_answer, "the reader was still running");
    assert!(reader_response.success);
}

/// While a shared bind runs beside a stuck reader, the root keeps serving new
/// reads, including after the bind has waited past the age at which a queued
/// bind starts holding new reads back.
#[test]
fn new_reads_are_admitted_while_a_shared_bind_and_a_stuck_reader_overlap() {
    let executor = test_executor(6, 3, 4, 2);
    let (_dir, root) = test_root("reads-beside-shared-bind-and-stuck-reader");
    assert!(executor.register_actor(root.clone(), test_ctx()));
    let reader = StuckReader::start(&executor, &root, "subc-1-789", "grep");

    let (release_bind_tx, release_bind_rx) = crossbeam_channel::bounded::<()>(1);
    let (bind, _token) = submit_repeatable_bind(&executor, &root, "subc-bind-overlap", move |_| {
        let _ = release_bind_rx.recv();
        ok("subc-bind-overlap")
    });
    thread::sleep(BIND_PROMOTION_AGE + Duration::from_millis(200));

    let (mut read, _read_token) = executor.submit_tool_call_cancellable_async(
        root.clone(),
        Lane::PureRead,
        "subc-1-790".to_string(),
        "read",
        Box::new(|_| ok("subc-1-790")),
    );
    let read_answered = try_recv_within(&mut read, Duration::from_secs(30));
    let blockers = executor
        .try_bind_blocker_snapshot(&root, "subc-bind-overlap")
        .map(|snapshot| snapshot.blockers);
    let _ = release_bind_tx.send(());
    let reader_response = reader.finish();
    let bind_response = recv_async(bind, "overlapping bind");

    let read_answered = read_answered
        .unwrap_or_else(|| panic!("a new read was held back on the root: {blockers:?}"));
    assert!(read_answered.success);
    assert!(bind_response.success, "{:?}", bind_response.data);
    assert!(reader_response.success);
}

/// A bind that must change the root still cannot run beside a reader. It
/// waits in the queue, off any worker, names the stuck reader (job and tool)
/// as its blocker, never runs exclusively while the reader holds the root,
/// and cancelling it removes it and its writer demand at once.
#[test]
fn exclusive_bind_beside_a_held_reader_waits_names_its_blocker_and_cancels_cleanly() {
    let executor = test_executor(6, 3, 4, 2);
    let (_dir, root) = test_root("exclusive-bind-beside-stuck-reader");
    assert!(executor.register_actor(root.clone(), test_ctx()));
    let (_epoch, waiting_writers, _detached) = actor_epoch_and_demand(&executor, &root);
    let reader = StuckReader::start(&executor, &root, "subc-1-791", "grep");

    let runs = Arc::new(Mutex::new(Vec::<bool>::new()));
    let recorded = Arc::clone(&runs);
    let (bind, token) =
        submit_repeatable_bind(&executor, &root, "subc-bind-needs-exclusive", move |_| {
            recorded.lock().push(current_bind_gate_is_shared());
            if request_exclusive_rerun() {
                return Response::error(
                    "subc-bind-needs-exclusive",
                    "configure_needs_exclusive",
                    "rerun",
                );
            }
            ok("subc-bind-needs-exclusive")
        });
    let snapshot = wait_for_bind_snapshot(
        &executor,
        &root,
        "subc-bind-needs-exclusive",
        Duration::from_secs(5),
        |snapshot| {
            snapshot.configure_state == "queued"
                && snapshot
                    .oldest_queued_writer_age_ms
                    .is_some_and(|age| age >= duration_millis_u64(BIND_PROMOTION_AGE) + 100)
                && snapshot
                    .blockers
                    .iter()
                    .any(|blocker| is_stuck_reader_blocker(blocker))
        },
    );
    let (idle_workers, total_workers) = {
        let state = executor.inner.state.lock();
        (state.idle_workers, state.config.total_workers())
    };
    let runs_while_reader_held = runs.lock().clone();
    let demand_while_queued = waiting_writers.load(Ordering::Acquire);
    let cancel = executor.cancel_job(&root, &token);
    let demand_after_cancel = waiting_writers.load(Ordering::Acquire);
    let response = recv_async(bind, "cancelled exclusive bind");
    let reader_response = reader.finish();

    let snapshot = snapshot.expect("the bind waits behind the stuck reader");
    let blocker = snapshot
        .blockers
        .iter()
        .find(|blocker| is_stuck_reader_blocker(blocker))
        .expect("stuck-reader blocker");
    assert!(blocker.contains("job=subc-1-791"), "{blocker}");
    assert!(blocker.contains("command=grep"), "{blocker}");
    assert!(
        runs_while_reader_held.iter().all(|shared| *shared),
        "the bind ran exclusively beside the reader: {runs_while_reader_held:?}"
    );
    assert_eq!(
        idle_workers,
        total_workers - 1,
        "only the reader may hold a worker"
    );
    assert_eq!(demand_while_queued, 1, "the queued bind is writer demand");
    assert_eq!(cancel, JobCancelOutcome::QueuedRemoved);
    assert_eq!(demand_after_cancel, 0);
    assert!(!response.success);
    assert_eq!(response.data["code"], "request_cancelled");
    assert!(reader_response.success);
}

/// A bind that needs exclusive use and has waited past its promotion age
/// would normally stop new reads so the readers ahead of it drain. When every
/// reader ahead of it is stuck, that only freezes the root: new reads must
/// still be admitted, and the blocker the bind reports (what the module names
/// in its refusal when the bind deadline passes) names the stuck job and its
/// tool.
#[test]
fn promoted_bind_does_not_freeze_reads_behind_a_stuck_reader() {
    let executor = test_executor(6, 3, 4, 2);
    let (_dir, root) = test_root("promoted-bind-stuck-reader");
    assert!(executor.register_actor(root.clone(), test_ctx()));
    let reader = StuckReader::start(&executor, &root, "subc-1-792", "grep");

    let (bind, token) = submit_repeatable_bind(&executor, &root, "subc-bind-promoted", |_| {
        if request_exclusive_rerun() {
            return Response::error("subc-bind-promoted", "configure_needs_exclusive", "rerun");
        }
        ok("subc-bind-promoted")
    });
    let snapshot = wait_for_bind_snapshot(
        &executor,
        &root,
        "subc-bind-promoted",
        Duration::from_secs(5),
        |snapshot| {
            snapshot.configure_state == "queued"
                && snapshot
                    .oldest_queued_writer_age_ms
                    .is_some_and(|age| age >= duration_millis_u64(BIND_PROMOTION_AGE) + 100)
        },
    );
    let (mut read, _read_token) = executor.submit_tool_call_cancellable_async(
        root.clone(),
        Lane::PureRead,
        "subc-1-793".to_string(),
        "read",
        Box::new(|_| ok("subc-1-793")),
    );
    let read_answered = try_recv_within(&mut read, Duration::from_secs(30));
    let cancel = executor.cancel_job(&root, &token);
    let bind_response = recv_async(bind, "cancelled promoted bind");
    let reader_response = reader.finish();
    if read_answered.is_none() {
        let _ = recv_async(read, "read after the bind was cancelled");
    }

    let snapshot = snapshot.expect("the bind waits past its promotion age");
    let read_answered = read_answered.unwrap_or_else(|| {
        panic!(
            "a waiting bind froze new reads behind a stuck reader: {:?}",
            snapshot.blockers
        )
    });
    assert!(read_answered.success);
    let stuck = snapshot
        .in_flight_readers
        .iter()
        .find(|reader| reader.request_id == "subc-1-792")
        .expect("the stuck reader is reported");
    assert_eq!(stuck.command, "grep");
    assert!(stuck.started_before_oldest_writer);
    assert!(stuck.started_age_ms >= duration_millis_u64(READER_STUCK_CENSUS_AGE));
    assert_eq!(cancel, JobCancelOutcome::QueuedRemoved);
    assert_eq!(bind_response.data["code"], "request_cancelled");
    assert!(reader_response.success);
}
