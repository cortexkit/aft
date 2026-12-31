use super::super::test_support::*;
use super::*;
use crate::bash_background::persistence::{
    create_task_layout, read_task_at, write_task_at, PersistedTask,
};
use crate::bash_background::{BgTaskRegistry, BgTaskStatus};

const SESSION: &str = "moved-session";

fn persisted_completion_at(
    storage: &Path,
    root: &ProjectRootId,
    owner: &RouteIdentity,
    task_id: &str,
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
    assert!(!metadata.completion_delivered);
    write_task_at(&task, &metadata).unwrap();
}

#[test]
fn maintenance_recovery_skips_ordinary_drains_but_replays_configure_tail_after_bind() {
    let (_dir, root) = test_root("completion-maintenance-gate");
    let storage = tempfile::tempdir().unwrap();
    let owner = tests::caller_route(&root, "reserved:thalamus-harness", "opencode2");
    let task = "bash-00000000000a0911";
    persisted_completion_at(storage.path(), &root, &owner, task);
    let capture = super::super::runner_notices::test_endpoint::capture(task, false);
    let routes = HashMap::from([(route_key(1, 1), owner)]);
    let metrics = DispatchPathMetrics::new();
    let registry = BgTaskRegistry::default();
    recover_registry_completions(&metrics, &registry, &routes, &root);
    assert!(
        capture.receiver.try_recv().is_err(),
        "bind precedes discovery of saved tasks"
    );

    registry.replay_session(storage.path(), SESSION).unwrap();
    for kind in [
        MaintenanceDrainKind::Watcher,
        MaintenanceDrainKind::Lsp,
        MaintenanceDrainKind::CompletionDrains,
        MaintenanceDrainKind::ConfigReload,
    ] {
        recover_registry_completions_after_maintenance(kind, &metrics, &registry, &routes, &root);
    }
    assert!(
        capture
            .receiver
            .recv_timeout(Duration::from_millis(100))
            .is_err(),
        "ordinary maintenance must not replay completions"
    );
    recover_registry_completions_after_maintenance(
        MaintenanceDrainKind::ConfigureTail,
        &metrics,
        &registry,
        &routes,
        &root,
    );
    let notice = capture
        .receiver
        .recv_timeout(Duration::from_secs(30))
        .expect("runner recovery from configure tail");
    assert_eq!(notice.session, SESSION);
    assert_eq!(
        notice.request["params"]["send_id"],
        format!("aft:bash:{task}")
    );
}

#[test]
fn reliable_ingress_overflow_recovers_attached_and_detached_runner_completions_once() {
    let (_attached, attached) = test_root("ingress-overflow-attached");
    let (_detached, detached) = test_root("ingress-overflow-detached");
    let executor = Executor::new();
    let app = App::default_shared();
    let metrics = DispatchPathMetrics::new();
    let (ingress, mut receiver) =
        ReliableIngress::channel(metrics.completion_delivery.ingress.clone());
    let capacity = receiver.max_capacity();
    assert_eq!(capacity, 256);
    let filler_owner =
        tests::caller_route(&attached, "reserved:thalamus-harness", "opencode2").task_identity();
    for index in 0..capacity {
        let PushFrame::BashCompleted(mut frame) = completion_frame(&format!("filler-{index}"))
        else {
            unreachable!()
        };
        frame.launching_identity = Some(filler_owner.clone());
        ingress.send((attached.clone(), PushFrame::BashCompleted(frame)));
    }
    let mut cases = Vec::new();
    for (root, task, route_open) in [
        (&attached, "bash-00000000000a0912", true),
        (&detached, "bash-00000000000a0910", false),
    ] {
        let storage = tempfile::tempdir().unwrap();
        let owner = tests::caller_route(root, "reserved:thalamus-harness", "opencode2");
        let actor = Arc::new(AppContext::from_app(app.clone(), Config::default()));
        let registry = actor.bash_background();
        if route_open {
            recover_registry_completions(
                &metrics,
                registry,
                &HashMap::from([(route_key(3, 1), owner.clone())]),
                root,
            );
        }
        persisted_completion_at(storage.path(), root, &owner, task);
        registry.replay_session(storage.path(), SESSION).unwrap();
        let _owner = crate::bash_background::task_identity_scope(Some(owner.task_identity()));
        let completion = registry
            .pending_completions_for_session(SESSION)
            .pop()
            .unwrap();
        assert_eq!(completion.task_id, task);
        cases.push((
            storage,
            task,
            super::super::runner_notices::test_endpoint::capture(task, false),
        ));
        ingress.send((root.clone(), completion.into_push_frame()));
        executor.register_actor(root.clone(), actor);
    }
    assert_eq!(receiver.len(), capacity);
    let warning = crate::protocol::ConfigureWarningsFrame::new("overload", vec![]);
    ingress.send((attached, PushFrame::ConfigureWarnings(warning)));
    for index in 0..capacity {
        let (_, frame) = receiver.try_recv().unwrap();
        assert_eq!(
            completed_task_id(&frame),
            Some(format!("filler-{index}").as_str())
        );
    }
    assert!(receiver.try_recv().is_err());
    for (_, _, capture) in &cases {
        assert!(capture.receiver.try_recv().is_err());
    }

    let deadline = Instant::now() + Duration::from_secs(30);
    for (storage, task, capture) in &cases {
        let notice = loop {
            recover_reliable_ingress(&metrics, &executor);
            if let Ok(notice) = capture.receiver.try_recv() {
                break notice;
            }
            assert!(
                Instant::now() < deadline,
                "no recovered runner completion for {task}"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(
            notice.request["params"]["send_id"],
            format!("aft:bash:{task}")
        );
        assert_eq!(notice.session, SESSION);
        let path = crate::bash_background::persistence::resolve_task(storage.path(), SESSION, task)
            .unwrap();
        loop {
            let metadata = read_task_at(&path).unwrap();
            if metadata.completion_delivered {
                assert_eq!(metadata.runner_completion_offers, 1);
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        recover_reliable_ingress(&metrics, &executor);
        assert_eq!(capture.effects.load(Ordering::Relaxed), 1);
        assert!(capture.receiver.try_recv().is_err());
    }
    let health = metrics.snapshot(&HashMap::new());
    assert_eq!(health["reliable_push"]["ingress_overflowed_total"], 3);
    assert_eq!(health["reliable_push"]["ingress_unrecoverable_total"], 1);
}

#[test]
fn runner_notice_recovery_retries_same_id_and_stays_delivered_after_restart() {
    let (_dir, root) = test_root("notice-restart");
    let storage = tempfile::tempdir().unwrap();
    let owner = tests::caller_route(&root, "reserved:thalamus-harness", "opencode2");
    let task_id = "bash-00000000000a0001".to_string();
    persisted_completion_at(storage.path(), &root, &owner, &task_id);
    let registry = BgTaskRegistry::default();
    registry.replay_session(storage.path(), SESSION).unwrap();
    let capture = super::super::runner_notices::test_endpoint::capture(&task_id, true);
    let metrics = DispatchPathMetrics::new();
    let routes = HashMap::from([(route_key(1, 1), owner)]);
    for _ in 0..2 {
        recover_registry_completions(&metrics, &registry, &routes, &root);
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
    recover_registry_completions(&DispatchPathMetrics::new(), &restarted, &routes, &root);
    assert!(capture.receiver.try_recv().is_err());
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
    persisted_completion_at(storage.path(), &root, &owner, &task_id);
    let registry = BgTaskRegistry::default();
    registry.replay_session(storage.path(), SESSION).unwrap();
    let metrics = DispatchPathMetrics::new();
    let capture = super::super::runner_notices::test_endpoint::capture(&task_id, false);
    let routes = HashMap::from([(route_key(1, 1), owner)]);
    recover_registry_completions(&metrics, &registry, &routes, &root);
    completion_settlement::wait_for_settlements();
    let paths =
        crate::bash_background::persistence::resolve_task(storage.path(), SESSION, &task_id)
            .unwrap();
    assert!(read_task_at(&paths).unwrap().completion_delivered);
    assert_eq!(read_task_at(&paths).unwrap().runner_completion_offers, 0);
    assert!(capture.receiver.try_recv().is_err());
}
