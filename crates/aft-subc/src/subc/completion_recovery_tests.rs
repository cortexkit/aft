use super::super::test_support::*;
use super::*;
use crate::bash_background::persistence::{
    create_task_layout, read_task_at, write_task_at, PersistedTask,
};
use crate::bash_background::{BgTaskRegistry, BgTaskStatus};

const TASK: &str = "bash-0000000000000001";
const SESSION: &str = "moved-session";

fn persisted_completion(storage: &Path, root: &ProjectRootId, owner: &RouteIdentity) {
    persisted_completion_at(storage, root, owner, TASK, None);
}

fn persisted_completion_at(
    storage: &Path,
    root: &ProjectRootId,
    owner: &RouteIdentity,
    task_id: &str,
    finished_at: Option<u64>,
) {
    let _scope = crate::bash_background::task_identity_scope(Some(owner.task_identity()));
    let task = create_task_layout(storage, SESSION, task_id).unwrap();
    let mut metadata = PersistedTask::starting(
        task_id.into(),
        SESSION.into(),
        "echo durable".into(),
        root.as_path().into(),
        Some(root.as_path().into()),
        None,
        true,
        false,
    );
    metadata.mark_terminal(BgTaskStatus::Completed, Some(0), None);
    metadata.launching_raw_harness = match &owner.spawn_principal {
        AuthenticatedPrincipal::RouteBind { harness, .. } => Some(harness.clone()),
        _ => None,
    };
    if let Some(finished_at) = finished_at {
        metadata.started_at = finished_at.saturating_sub(1);
        metadata.finished_at = Some(finished_at);
        metadata.duration_ms = Some(1);
    }
    assert!(!metadata.completion_delivered);
    write_task_at(&task, &metadata).unwrap();
}

#[test]
fn maintenance_recovery_skips_ordinary_drains_but_replays_configure_tail_after_bind() {
    let (_dir, root) = test_root("completion-maintenance-gate");
    let storage = tempfile::tempdir().unwrap();
    let owner = tests::caller_route(&root, "direct", "opencode");
    persisted_completion(storage.path(), &root, &owner);
    let registry = BgTaskRegistry::default();
    let metrics = DispatchPathMetrics::new();
    let (writer, mut output) = mpsc::channel(4);
    let channel = route_key(4, 9);
    let routes = HashMap::from([(channel, owner)]);
    let channels = HashMap::from([(root.clone(), HashSet::from([channel]))]);
    let mut buffered = PushBuffer::default();

    // Bind can precede the configure tail's durable task loading.
    recover_registry_completions(
        &writer,
        &metrics,
        &registry,
        &routes,
        &channels,
        &mut buffered,
        &root,
        None,
    );
    assert!(output.try_recv().is_err());
    assert!(metrics.completion_delivery.unacked.lock().unwrap()[&root].is_empty());
    registry.replay_session(storage.path(), SESSION).unwrap();
    assert_eq!(
        registry.pending_completion_ids(),
        HashMap::from([(SESSION.into(), HashSet::from([TASK.into()]))])
    );

    for _ in 0..256 {
        for kind in [
            MaintenanceDrainKind::Watcher,
            MaintenanceDrainKind::Lsp,
            MaintenanceDrainKind::CompletionDrains,
            MaintenanceDrainKind::ConfigReload,
        ] {
            recover_registry_completions_after_maintenance(
                kind,
                &writer,
                &metrics,
                &registry,
                &routes,
                &channels,
                &mut buffered,
                &root,
                None,
            );
        }
    }
    assert!(output.try_recv().is_err());
    assert!(buffered.queues_for_test().is_empty());
    // Recovery refreshes this snapshot even if it finds nothing to send, so
    // keeping the bind's empty snapshot proves no recovery pass ran.
    assert!(metrics.completion_delivery.unacked.lock().unwrap()[&root].is_empty());

    for _ in 0..2 {
        recover_registry_completions_after_maintenance(
            MaintenanceDrainKind::ConfigureTail,
            &writer,
            &metrics,
            &registry,
            &routes,
            &channels,
            &mut buffered,
            &root,
            None,
        );
    }
    let pushed = output.try_recv().unwrap();
    assert_eq!((pushed.header.channel, pushed.header.epoch), (4, 9));
    assert_eq!(push_frame_task_id(&pushed).as_deref(), Some(TASK));
    assert!(
        output.try_recv().is_err(),
        "configure replay must not duplicate"
    );
    assert!(metrics.completion_delivery.unacked.lock().unwrap()[&root][SESSION].contains(TASK));
    registry.detach();
}

#[test]
fn reliable_ingress_overflow_recovers_attached_and_detached_runner_completions_once() {
    let (_dir, root) = test_root("ingress-overflow-attached");
    let (_runner_dir, runner_root) = test_root("ingress-overflow-runner");
    let storage = tempfile::tempdir().unwrap();
    let runner_storage = tempfile::tempdir().unwrap();
    let owner = tests::caller_route(&root, "direct", "opencode");
    let runner = tests::caller_route(&runner_root, "reserved:thalamus-harness", "opencode2");
    let runner_task = "bash-00000000000a0910";
    let executor = Executor::new();
    let app = App::default_shared();
    let metrics = DispatchPathMetrics::new();
    let (ingress, mut receiver) =
        ReliableIngress::channel(metrics.completion_delivery.ingress.clone());
    let capacity = receiver.max_capacity();
    assert_eq!(capacity, 256);
    for index in 0..capacity {
        ingress.send((root.clone(), completion_frame(&format!("filler-{index}"))));
    }
    for (root, owner, storage, task) in [
        (&root, &owner, storage.path(), TASK),
        (&runner_root, &runner, runner_storage.path(), runner_task),
    ] {
        persisted_completion_at(storage, root, owner, task, None);
        let actor = Arc::new(AppContext::from_app(app.clone(), Config::default()));
        let registry = actor.bash_background();
        registry.replay_session(storage, SESSION).unwrap();
        let _owner = crate::bash_background::task_identity_scope(Some(owner.task_identity()));
        let completion = registry
            .pending_completions_for_session(SESSION)
            .pop()
            .unwrap();
        assert_eq!(completion.task_id, task);
        ingress.send((root.clone(), completion.into_push_frame()));
        executor.register_actor(root.clone(), actor);
    }
    assert_eq!(receiver.len(), capacity);
    let warning = crate::protocol::ConfigureWarningsFrame::new("overload", vec![]);
    ingress.send((root.clone(), PushFrame::ConfigureWarnings(warning)));
    let mut watch =
        crate::protocol::BashPatternMatchFrame::task_exit(TASK, SESSION, "exited", "exited");
    watch.durable_pending = true;
    ingress.send((root.clone(), PushFrame::BashPatternMatch(watch)));
    for index in 0..capacity {
        let (_, frame) = receiver.try_recv().unwrap();
        assert_eq!(
            completed_task_id(&frame),
            Some(format!("filler-{index}").as_str())
        );
    }
    assert!(receiver.try_recv().is_err());

    let channel = route_key(3, 1);
    let subscriptions = HashMap::from([(
        (root.clone(), owner.task_identity()),
        HashSet::from([channel]),
    )]);
    let routes = HashMap::from([(channel, owner)]);
    let channels = HashMap::from([(root.clone(), HashSet::from([channel]))]);
    let capture = super::super::runner_notices::test_endpoint::capture(runner_task, false);
    let (writer, mut frames) = mpsc::channel(16);
    let mut wakes = BgWakePending::new();
    let mut wake_epochs = HashMap::new();
    let mut retry = RetryBuffer::new();
    let mut buffered = PushBuffer::default();
    let mut completed = CompletedTaskIds::default();
    let mut tick = || {
        recover_reliable_ingress(
            &writer,
            &metrics,
            &executor,
            &routes,
            &channels,
            &SessionIdentities::default(),
            &mut retry,
            &mut buffered,
            &mut completed,
            &subscriptions,
            &mut wakes,
            &mut wake_epochs,
            None,
        )
    };
    assert!(frames.try_recv().is_err());
    assert!(capture.receiver.try_recv().is_err());
    // Recovery takes the executor's actor list and each registry's pending
    // completions with try-locks, and when either is busy it leaves the
    // missed flag set for the next tick, as the daemon's loop does. The
    // attached and runner completions come from different registries, so
    // either may still need a retry after the other arrives.
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut pushed = None;
    let mut runner_notice = None;
    loop {
        tick();
        pushed = pushed.or_else(|| frames.try_recv().ok());
        runner_notice = runner_notice.or_else(|| capture.receiver.try_recv().ok());
        if pushed.is_some() && runner_notice.is_some() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "recovery did not deliver both completions within 30 s (attached: {}, runner: {})",
            pushed.is_some(),
            runner_notice.is_some(),
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    // Recovery must not push the same completion again on later ticks.
    tick();
    assert_eq!(push_frame_task_id(&pushed.unwrap()).as_deref(), Some(TASK));
    assert!(frames.try_recv().is_err());
    assert_eq!(
        runner_notice.unwrap().request["params"]["send_id"],
        format!("aft:bash:{runner_task}")
    );
    let paths = crate::bash_background::persistence::resolve_task(
        runner_storage.path(),
        SESSION,
        runner_task,
    )
    .unwrap();
    while !read_task_at(&paths).unwrap().completion_delivered {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    tick();
    assert_eq!(read_task_at(&paths).unwrap().runner_completion_offers, 1);
    assert_eq!(capture.effects.load(Ordering::Relaxed), 1);
    assert!(capture.receiver.try_recv().is_err());
    assert!(frames.try_recv().is_err());
    assert!(wakes.contains_key(&channel));
    assert_eq!(wake_epochs.values().copied().collect::<Vec<_>>(), [2]);
    let health = metrics.snapshot(&HashMap::new());
    assert_eq!(health["reliable_push"]["ingress_overflowed_total"], 4);
    assert_eq!(health["reliable_push"]["ingress_unrecoverable_total"], 1);
}

#[test]
fn plugin_completion_churn_recovers_from_registry_once_per_connection() {
    let (_dir, root) = test_root("opencode2-completion-churn");
    let storage = tempfile::tempdir().unwrap();
    let owner = tests::caller_route(&root, "direct", "opencode");
    let core = tests::caller_route(&root, "reserved:prefrontal", "opencode");
    let wrong_harness = tests::caller_route(&root, "direct", "pi");
    persisted_completion(storage.path(), &root, &owner);
    let registry = BgTaskRegistry::default();
    registry.replay_session(storage.path(), SESSION).unwrap();
    let completion = {
        let _scope = crate::bash_background::task_identity_scope(Some(owner.task_identity()));
        registry
            .pending_completions_for_session(SESSION)
            .pop()
            .unwrap()
            .into_push_frame()
    };
    let metrics = DispatchPathMetrics::new();
    let (writer, mut output) = mpsc::channel(16);
    let mut routes = HashMap::from([(route_key(2, 1), core), (route_key(3, 1), wrong_harness)]);
    let mut channels = HashMap::from([(
        root.clone(),
        HashSet::from([route_key(2, 1), route_key(3, 1)]),
    )]);
    let mut buffered = PushBuffer::default();
    let mut retry = RetryBuffer::new();
    let mut completed = CompletedTaskIds::default();
    // The launching route closed; a core catalog route is still open on the
    // same session, and a second plugin uses a different harness.
    process_reliable_push_frame(
        &writer,
        &metrics,
        &routes,
        &channels,
        &SessionIdentities::default(),
        &mut retry,
        &mut buffered,
        &mut completed,
        root.clone(),
        completion.clone(),
        None,
    );
    assert!(output.try_recv().is_err());
    assert_eq!(
        buffered.queues_for_test()[&ReplayKey::from_identity(&owner)].len(),
        1
    );
    assert_eq!(metrics.completion_delivery.health()["unacked_total"], 1);
    recover_registry_completions(
        &writer,
        &metrics,
        &registry,
        &routes,
        &channels,
        &mut buffered,
        &root,
        None,
    );
    assert!(output.try_recv().is_err());
    assert_eq!(metrics.completion_delivery.health()["unacked_total"], 1);

    insert_route_channel(&mut routes, &mut channels, route_key(4, 9), owner.clone());
    // The registry and memory hold describe the same task. Only one push may
    // enter the writer even when bind and maintenance both offer recovery.
    for _ in 0..2 {
        recover_registry_completions(
            &writer,
            &metrics,
            &registry,
            &routes,
            &channels,
            &mut buffered,
            &root,
            None,
        );
    }
    let pushed = output.try_recv().unwrap();
    assert_eq!((pushed.header.channel, pushed.header.epoch), (4, 9));
    assert_eq!(push_frame_task_id(&pushed).as_deref(), Some(TASK));
    assert!(output.try_recv().is_err());
    assert!(buffered.queues_for_test().is_empty());
    // A watchdog emission queued before bind recovery must not duplicate it.
    process_reliable_push_frame(
        &writer,
        &metrics,
        &routes,
        &channels,
        &SessionIdentities::default(),
        &mut retry,
        &mut buffered,
        &mut completed,
        root.clone(),
        completion,
        None,
    );
    assert!(output.try_recv().is_err());
    registry.detach();
}

#[test]
fn plugin_completion_survives_restart_and_late_configure_recovery_until_ack() {
    let (_dir, root) = test_root("opencode2-completion-restart");
    let storage = tempfile::tempdir().unwrap();
    let owner = tests::caller_route(&root, "direct", "opencode");
    let core = tests::caller_route(&root, "reserved:prefrontal", "opencode2");
    persisted_completion(storage.path(), &root, &owner);
    {
        let registry = BgTaskRegistry::default();
        registry.replay_session(storage.path(), SESSION).unwrap();
        let (writer, mut output) = mpsc::channel(4);
        let metrics = DispatchPathMetrics::new();
        let mut buffered = PushBuffer::default();
        let completion = {
            let _scope = crate::bash_background::task_identity_scope(Some(owner.task_identity()));
            registry
                .pending_completions_for_session(SESSION)
                .pop()
                .unwrap()
                .into_push_frame()
        };
        process_reliable_push_frame(
            &writer,
            &metrics,
            &HashMap::new(),
            &HashMap::new(),
            &SessionIdentities::default(),
            &mut RetryBuffer::new(),
            &mut buffered,
            &mut CompletedTaskIds::default(),
            root.clone(),
            completion,
            None,
        );
        assert_eq!(buffered.queues_for_test().len(), 1);
        assert!(output.try_recv().is_err());
        registry.detach();
        // Drop every in-memory hold and the original registry, as AFT restart does.
    }
    let registry = BgTaskRegistry::default();
    let metrics = DispatchPathMetrics::new();
    let (writer, mut output) = mpsc::channel(4);
    let mut buffered = PushBuffer::default();
    let mut routes = HashMap::from([(route_key(2, 1), core)]);
    let mut channels = HashMap::from([(root.clone(), HashSet::from([route_key(2, 1)]))]);
    registry.replay_session(storage.path(), SESSION).unwrap();
    recover_registry_completions(
        &writer,
        &metrics,
        &registry,
        &routes,
        &channels,
        &mut buffered,
        &root,
        None,
    );
    assert!(
        output.try_recv().is_err(),
        "core must never consume the durable owner completion"
    );
    insert_route_channel(&mut routes, &mut channels, route_key(5, 2), owner.clone());
    for _ in 0..2 {
        recover_registry_completions(
            &writer,
            &metrics,
            &registry,
            &routes,
            &channels,
            &mut buffered,
            &root,
            None,
        );
    }
    let pushed = output.try_recv().unwrap();
    assert_eq!((pushed.header.channel, pushed.header.epoch), (5, 2));
    assert_eq!(push_frame_task_id(&pushed).as_deref(), Some(TASK));
    assert!(output.try_recv().is_err());
    let task =
        crate::bash_background::persistence::resolve_task(storage.path(), SESSION, TASK).unwrap();
    let delivery_key = (root.clone(), TASK.to_owned());
    assert!(metrics
        .completion_delivery
        .state
        .lock()
        .unwrap()
        .admitted
        .contains(&delivery_key));
    assert!(
        !read_task_at(&task).unwrap().completion_delivered,
        "push enqueue is not an ack"
    );
    {
        let _scope = crate::bash_background::task_identity_scope(Some(owner.task_identity()));
        assert_eq!(
            registry.ack_completions_for_session(Some(SESSION), &[TASK.into()]),
            vec![TASK]
        );
    }
    {
        let state = metrics.completion_delivery.state.lock().unwrap();
        assert!(
            !state.admitted.contains(&delivery_key),
            "durably delivered completions must not occupy admission space"
        );
        assert!(!state.recipients.contains_key(&delivery_key));
    }
    recover_registry_completions(
        &writer,
        &metrics,
        &registry,
        &routes,
        &channels,
        &mut buffered,
        &root,
        None,
    );
    assert_eq!(metrics.completion_delivery.health()["unacked_total"], 0);
    registry.detach();

    // Deferred configure maintenance may recover tasks after a successful
    // bind. A new connection must also see an acked task as settled then.
    let after_ack = BgTaskRegistry::default();
    let after_ack_metrics = DispatchPathMetrics::new();
    recover_registry_completions(
        &writer,
        &after_ack_metrics,
        &after_ack,
        &routes,
        &channels,
        &mut buffered,
        &root,
        None,
    );
    after_ack.replay_session(storage.path(), SESSION).unwrap();
    recover_registry_completions(
        &writer,
        &after_ack_metrics,
        &after_ack,
        &routes,
        &channels,
        &mut buffered,
        &root,
        None,
    );
    assert!(output.try_recv().is_err());
    after_ack.detach();
}

#[test]
fn plugin_bind_before_configure_tail_recovers_unacked_completion() {
    let (_dir, root) = test_root("opencode2-late-completion-recovery");
    let storage = tempfile::tempdir().unwrap();
    let owner = tests::caller_route(&root, "direct", "opencode");
    persisted_completion(storage.path(), &root, &owner);
    let registry = BgTaskRegistry::default();
    let metrics = DispatchPathMetrics::new();
    let (writer, mut output) = mpsc::channel(4);
    let routes = HashMap::from([(route_key(7, 1), owner)]);
    let channels = HashMap::from([(root.clone(), HashSet::from([route_key(7, 1)]))]);
    let mut buffered = PushBuffer::default();
    recover_registry_completions(
        &writer,
        &metrics,
        &registry,
        &routes,
        &channels,
        &mut buffered,
        &root,
        None,
    );
    assert!(output.try_recv().is_err());
    registry.replay_session(storage.path(), SESSION).unwrap();
    for _ in 0..2 {
        recover_registry_completions(
            &writer,
            &metrics,
            &registry,
            &routes,
            &channels,
            &mut buffered,
            &root,
            None,
        );
    }
    assert_eq!(output.try_recv().unwrap().header.channel, 7);
    assert!(output.try_recv().is_err());
    let completion = {
        let owner = routes.get(&route_key(7, 1)).unwrap();
        let _scope = crate::bash_background::task_identity_scope(Some(owner.task_identity()));
        registry
            .pending_completions_for_session(SESSION)
            .pop()
            .unwrap()
            .into_push_frame()
    };
    process_reliable_push_frame(
        &writer,
        &metrics,
        &routes,
        &channels,
        &SessionIdentities::default(),
        &mut RetryBuffer::new(),
        &mut buffered,
        &mut CompletedTaskIds::default(),
        root.clone(),
        completion,
        None,
    );
    assert!(
        output.try_recv().is_err(),
        "queued live emission duplicated registry recovery"
    );
    assert_eq!(metrics.completion_delivery.health()["unacked_total"], 1);
    registry.detach();
}

#[tokio::test(start_paused = true)]
async fn detached_replay_expiry_recovers_unacked_completion_from_durable_storage() {
    let (_dir, root) = test_root("completion-after-detached-expiry");
    let storage = tempfile::tempdir().unwrap();
    let owner = tests::caller_route(&root, "direct", "opencode");
    persisted_completion(storage.path(), &root, &owner);
    let metrics = DispatchPathMetrics::new();
    let mut identities = SessionIdentities::default();
    identities.remember(&owner);
    identities.detach(&owner);
    let mut buffered = PushBuffer::default();
    {
        let registry = BgTaskRegistry::default();
        registry.replay_session(storage.path(), SESSION).unwrap();
        let _scope = crate::bash_background::task_identity_scope(Some(owner.task_identity()));
        let completion = registry
            .pending_completions_for_session(SESSION)
            .pop()
            .unwrap();
        assert!(metrics.completion_delivery.admit(&root, TASK));
        buffer_push_frame(
            &metrics,
            &mut buffered,
            ReplayKey::from_identity(&owner),
            completion.into_push_frame(),
        );
        registry.detach();
    }
    assert!(!buffered.queues_for_test().is_empty());
    assert!(identities.replay_key(&root, SESSION).is_some());
    tokio::time::advance(super::super::detached_replay::TTL).await;
    identities.expire();
    buffered.expire(&metrics);
    assert!(buffered.queues_for_test().is_empty());
    assert!(identities.replay_key(&root, SESSION).is_none());

    let resumed = BgTaskRegistry::default();
    resumed.replay_session(storage.path(), SESSION).unwrap();
    let (writer, mut output) = mpsc::channel(4);
    let route = route_key(8, 1);
    let routes = HashMap::from([(route, owner)]);
    let roots = HashMap::from([(root.clone(), HashSet::from([route]))]);
    recover_registry_completions(
        &writer,
        &metrics,
        &resumed,
        &routes,
        &roots,
        &mut buffered,
        &root,
        None,
    );
    let recovered = output.try_recv().expect("durable unacked completion");
    assert_eq!(recovered.header.channel, route.channel);
    assert_eq!(push_frame_task_id(&recovered).as_deref(), Some(TASK));
    assert!(output.try_recv().is_err());
    resumed.detach();
}

#[test]
fn completion_buffer_and_drop_health_counts_transport_outcomes() {
    let (_dir, root) = test_root("completion-push-counters");
    let owner = tests::caller_route(&root, "direct", "opencode");
    let key = ReplayKey::from_identity(&owner);
    let frame = completion_frame_with_session(TASK, SESSION);
    let metrics = DispatchPathMetrics::new();
    let mut buffered = PushBuffer::default();
    buffer_push_frame(&metrics, &mut buffered, key.clone(), frame);
    let (writer, output) = mpsc::channel(1);
    drop(output);
    assert_eq!(
        replay_buffered_push_frames(
            &writer,
            &metrics,
            route_key(1, 1),
            &mut buffered,
            &key,
            BindTrust::FirstParty,
            None
        ),
        0
    );
    let health = metrics.snapshot(&HashMap::new());
    assert_eq!(health["reliable_push"]["completions"]["buffered_total"], 1);
    assert_eq!(health["reliable_push"]["completions"]["dropped_total"], 1);
    buffer_push_frame(
        &metrics,
        &mut buffered,
        key,
        completion_frame_with_session(TASK, SESSION),
    );
    purge_completion_root(&metrics, &root, &buffered, &RetryBuffer::new());
    assert_eq!(metrics.completion_delivery.health()["dropped_total"], 2);
    assert!(metrics
        .completion_delivery
        .state
        .lock()
        .unwrap()
        .admitted
        .is_empty());
}

#[test]
fn unacked_completion_reoffers_only_after_every_recipient_route_closes() {
    let (_dir, root) = test_root("completion-offered-route-lifetime");
    let storage = tempfile::tempdir().unwrap();
    let owner = tests::caller_route(&root, "direct", "opencode");
    persisted_completion(storage.path(), &root, &owner);
    let registry = BgTaskRegistry::default();
    registry.replay_session(storage.path(), SESSION).unwrap();
    let completion = {
        let _scope = crate::bash_background::task_identity_scope(Some(owner.task_identity()));
        registry
            .pending_completions_for_session(SESSION)
            .pop()
            .unwrap()
            .into_push_frame()
    };
    let metrics = DispatchPathMetrics::new();
    let (writer, mut output) = mpsc::channel(8);
    let first = route_key(1, 1);
    let second = route_key(2, 1);
    let next = route_key(3, 1);
    let mut routes = HashMap::from([(first, owner.clone()), (second, owner.clone())]);
    let mut channels = HashMap::from([(root.clone(), HashSet::from([first, second]))]);
    let mut buffered = PushBuffer::default();
    process_reliable_push_frame(
        &writer,
        &metrics,
        &routes,
        &channels,
        &SessionIdentities::default(),
        &mut RetryBuffer::new(),
        &mut buffered,
        &mut CompletedTaskIds::default(),
        root.clone(),
        completion,
        None,
    );
    let sent = HashSet::from([
        output.try_recv().unwrap().header.channel,
        output.try_recv().unwrap().header.channel,
    ]);
    assert_eq!(sent, HashSet::from([1, 2]));
    insert_route_channel(&mut routes, &mut channels, next, owner.clone());
    for closing in [first, second] {
        recover_registry_completions(
            &writer,
            &metrics,
            &registry,
            &routes,
            &channels,
            &mut buffered,
            &root,
            None,
        );
        assert!(output.try_recv().is_err(), "an old recipient is still open");
        remove_route_channel(&mut routes, &mut channels, closing);
        metrics.completion_delivery.route_closed(closing);
    }
    for _ in 0..2 {
        recover_registry_completions(
            &writer,
            &metrics,
            &registry,
            &routes,
            &channels,
            &mut buffered,
            &root,
            None,
        );
    }
    assert_eq!(output.try_recv().unwrap().header.channel, 3);
    assert!(output.try_recv().is_err());
    {
        let _scope = crate::bash_background::task_identity_scope(Some(owner.task_identity()));
        assert_eq!(
            registry.ack_completions_for_session(Some(SESSION), &[TASK.into()]),
            vec![TASK]
        );
    }
    remove_route_channel(&mut routes, &mut channels, next);
    metrics.completion_delivery.route_closed(next);
    insert_route_channel(&mut routes, &mut channels, route_key(3, 2), owner);
    recover_registry_completions(
        &writer,
        &metrics,
        &registry,
        &routes,
        &channels,
        &mut buffered,
        &root,
        None,
    );
    assert!(
        output.try_recv().is_err(),
        "acked task must not reoffer on a new epoch"
    );
    registry.detach();
}

#[test]
fn closing_recipient_does_not_duplicate_an_outstanding_retry_copy() {
    let (_dir, root) = test_root("completion-closing-recipient-retry");
    let storage = tempfile::tempdir().unwrap();
    let owner = tests::caller_route(&root, "direct", "opencode");
    persisted_completion(storage.path(), &root, &owner);
    let registry = BgTaskRegistry::default();
    registry.replay_session(storage.path(), SESSION).unwrap();
    let completion = {
        let _scope = crate::bash_background::task_identity_scope(Some(owner.task_identity()));
        registry
            .pending_completions_for_session(SESSION)
            .pop()
            .unwrap()
            .into_push_frame()
    };
    let metrics = DispatchPathMetrics::new();
    let (writer, mut output) = mpsc::channel(1);
    let mut routes = HashMap::from([
        (route_key(1, 1), owner.clone()),
        (route_key(2, 1), owner.clone()),
    ]);
    let mut channels = HashMap::from([(
        root.clone(),
        HashSet::from([route_key(1, 1), route_key(2, 1)]),
    )]);
    let mut buffered = PushBuffer::default();
    let mut retry = RetryBuffer::new();
    process_reliable_push_frame(
        &writer,
        &metrics,
        &routes,
        &channels,
        &SessionIdentities::default(),
        &mut retry,
        &mut buffered,
        &mut CompletedTaskIds::default(),
        root.clone(),
        completion,
        None,
    );
    let sent = output.try_recv().unwrap();
    let closing = route_key(sent.header.channel, sent.header.epoch);
    remove_route_channel(&mut routes, &mut channels, closing);
    metrics.completion_delivery.route_closed(closing);
    insert_route_channel(&mut routes, &mut channels, route_key(3, 1), owner);
    recover_registry_completions(
        &writer,
        &metrics,
        &registry,
        &routes,
        &channels,
        &mut buffered,
        &root,
        None,
    );
    assert!(
        output.try_recv().is_err(),
        "registry duplicated the queued retry"
    );
    assert_eq!(
        drain_retry_buffers_for_bound_routes(&writer, &metrics, &routes, &mut retry),
        1
    );
    assert_ne!(output.try_recv().unwrap().header.channel, 3);
    recover_registry_completions(
        &writer,
        &metrics,
        &registry,
        &routes,
        &channels,
        &mut buffered,
        &root,
        None,
    );
    assert!(output.try_recv().is_err());
    registry.detach();
}

#[test]
fn direct_plugin_callers_acknowledge_completions() {
    let (_dir, root) = test_root("plugin-completion-ack-policy");
    for harness in ["opencode", "pi"] {
        let route = tests::caller_route(&root, "direct", harness);
        assert!(caller_acknowledges_completions(
            route.task_identity().principal.as_deref()
        ));
    }
}

#[test]
fn broca_runner_caller_does_not_acknowledge_completions() {
    let (_dir, root) = test_root("broca-completion-ack-policy");
    let route = tests::caller_route(&root, "reserved:broca", "runner");
    assert!(!caller_acknowledges_completions(
        route.task_identity().principal.as_deref()
    ));
}

#[test]
fn legacy_and_unverified_callers_keep_explicit_ack_policy() {
    assert!(caller_acknowledges_completions(None));
    assert!(caller_acknowledges_completions(Some("unverified")));
}

#[test]
fn runner_notice_recovery_retries_same_id_and_stays_delivered_after_restart() {
    let (_dir, root) = test_root("notice-restart");
    let storage = tempfile::tempdir().unwrap();
    let owner = tests::caller_route(&root, "reserved:thalamus-harness", "opencode2");
    let task_id = "bash-00000000000a0001".to_string();
    persisted_completion_at(storage.path(), &root, &owner, &task_id, None);
    let registry = BgTaskRegistry::default();
    registry.replay_session(storage.path(), SESSION).unwrap();
    let capture = super::super::runner_notices::test_endpoint::capture(&task_id, true);
    let metrics = DispatchPathMetrics::new();
    let (writer, mut frames) = mpsc::channel(16);
    let routes = HashMap::from([(route_key(1, 1), owner)]);
    let channels = HashMap::from([(root.clone(), HashSet::from([route_key(1, 1)]))]);
    for _ in 0..2 {
        recover_registry_completions(
            &writer,
            &metrics,
            &registry,
            &routes,
            &channels,
            &mut PushBuffer::default(),
            &root,
            None,
        );
    }
    let first = capture
        .receiver
        .recv_timeout(Duration::from_secs(30))
        .unwrap();
    let retry = capture
        .receiver
        .recv_timeout(Duration::from_secs(30))
        .unwrap();
    assert_eq!(first.harness, "opencode2");
    assert_eq!(first.session, SESSION);
    assert!(first.scope.is_none());
    assert_eq!(first.request, retry.request);
    assert_eq!(
        first.request["params"]["send_id"],
        format!("aft:bash:{task_id}")
    );
    assert_eq!(capture.effects.load(Ordering::Relaxed), 1);
    let paths =
        crate::bash_background::persistence::resolve_task(storage.path(), SESSION, &task_id)
            .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !read_task_at(&paths).unwrap().completion_delivered {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(read_task_at(&paths).unwrap().runner_completion_offers, 2);
    registry.detach();
    let restarted = BgTaskRegistry::default();
    restarted.replay_session(storage.path(), SESSION).unwrap();
    recover_registry_completions(
        &writer,
        &DispatchPathMetrics::new(),
        &restarted,
        &routes,
        &channels,
        &mut PushBuffer::default(),
        &root,
        None,
    );
    assert!(capture.receiver.try_recv().is_err());
    assert!(frames.try_recv().is_err());
    assert!(restarted
        .pending_completions_for_session(SESSION)
        .is_empty());
}

#[test]
fn retired_thalamus_pi_completion_is_unsendable_without_frames_or_retries() {
    let (_dir, root) = test_root("retired-runner");
    let storage = tempfile::tempdir().unwrap();
    let owner = tests::caller_route(&root, "reserved:thalamus-pi", "pi");
    let task_id = "bash-00000000000a0002".to_string();
    persisted_completion_at(storage.path(), &root, &owner, &task_id, None);
    let registry = BgTaskRegistry::default();
    registry.replay_session(storage.path(), SESSION).unwrap();
    let metrics = DispatchPathMetrics::new();
    let (writer, mut frames) = mpsc::channel(16);
    let routes = HashMap::from([(route_key(1, 1), owner)]);
    let channels = HashMap::from([(root.clone(), HashSet::from([route_key(1, 1)]))]);
    recover_registry_completions(
        &writer,
        &metrics,
        &registry,
        &routes,
        &channels,
        &mut PushBuffer::default(),
        &root,
        None,
    );
    completion_settlement::wait_for_settlements();
    let paths =
        crate::bash_background::persistence::resolve_task(storage.path(), SESSION, &task_id)
            .unwrap();
    assert!(read_task_at(&paths).unwrap().completion_delivered);
    assert_eq!(read_task_at(&paths).unwrap().runner_completion_offers, 0);
    assert!(frames.try_recv().is_err());
}
