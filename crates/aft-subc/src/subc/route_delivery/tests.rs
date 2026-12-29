use super::*;
use std::cell::RefCell;
use test_support::route_identity_with_harness;

thread_local! {
    static POLICY_VISITS: RefCell<Vec<ProjectRootId>> = const { RefCell::new(Vec::new()) };
}

pub(super) fn record_policy_visit(root: &ProjectRootId) {
    POLICY_VISITS.with_borrow_mut(|visits| visits.push(root.clone()));
}

#[test]
fn one_bind_updates_only_its_root_and_publishes_one_shared_snapshot() {
    let (dir, _) = test_support::test_root("route-delivery-fleet");
    let app = crate::test_app();
    let executor = Executor::new();
    let metrics = DispatchPathMetrics::new();
    let delivery = &app.route_delivery_sessions;
    let roots: Vec<_> = (0..120)
        .map(|i| {
            let path = dir.path().join(i.to_string());
            std::fs::create_dir(&path).unwrap();
            let root = ProjectRootId::from_path(&path).unwrap();
            let ctx = Arc::new(AppContext::from_app(Arc::clone(&app), Config::default()));
            assert!(executor.register_actor(root.clone(), Arc::clone(&ctx)));
            (root, ctx)
        })
        .collect();
    let mut routes = HashMap::new();
    let mut root_channels = HashMap::new();
    let observing = |root: &ProjectRootId, session: &str| {
        route_identity_with_harness(root, session, BindTrust::FirstParty, "runner")
    };
    for i in 0..250 {
        let root = &roots[i % roots.len()].0;
        let mut identity = observing(root, &format!("existing-{i}"));
        Arc::get_mut(&mut identity.0).unwrap().scope = Some(
            serde_json::from_value(json!({
                "owner": {"kind": "reserved", "module_id": "prefrontal-core"},
                "ref": "worker", "scope_epoch": 1, "kind": "worker", "owner_authorized": true
            }))
            .unwrap(),
        );
        insert_route_channel(
            &mut routes,
            &mut root_channels,
            route_key(i as u16 + 1, 1),
            identity,
        );
    }
    publish_sessions(delivery, &routes);
    for (root, _) in &roots {
        prepare_bind(
            &executor,
            delivery,
            &routes,
            &root_channels,
            &observing(root, "binding"),
            &metrics,
        );
    }
    let (root, ctx) = &roots[0];
    assert!(!ctx.background_callgraph_refresh_allowed());
    let previous = ctx.bash_background().route_delivery_snapshot();
    POLICY_VISITS.with_borrow_mut(Vec::clear);

    prepare_bind(
        &executor,
        delivery,
        &routes,
        &root_channels,
        &observing(root, "binding"),
        &metrics,
    );
    let after_prepare = ctx.bash_background().route_delivery_snapshot();
    assert!(Arc::ptr_eq(&previous, &after_prepare));
    let channel = route_key(251, 1);
    install_route(
        &executor,
        delivery,
        &mut routes,
        &mut root_channels,
        channel,
        observing(root, "new-session"),
        root,
        &metrics,
    );

    let visits = POLICY_VISITS.with_borrow_mut(std::mem::take);
    assert_eq!(visits, [root.clone(), root.clone()]);
    assert!(ctx.background_callgraph_refresh_allowed());
    assert!(!roots[1].1.background_callgraph_refresh_allowed());
    let installed = ctx.bash_background().route_delivery_snapshot();
    assert_eq!(previous.len(), 250);
    assert_eq!(installed.len(), 251);
    assert!(installed.contains("new-session"));
    let deep_clones = roots
        .iter()
        .filter(|(_, ctx)| {
            !Arc::ptr_eq(&installed, &ctx.bash_background().route_delivery_snapshot())
        })
        .count();
    assert_eq!(
        deep_clones, 0,
        "no registry gets a separate copy of the set"
    );

    // A duplicate observing route and a non-observing route do not change
    // membership. Removing the first observing route still leaves it live.
    let duplicate = route_key(252, 1);
    for (channel, identity) in [
        (duplicate, observing(root, "new-session")),
        (
            route_key(253, 1),
            route_identity_with_harness(root, "untrusted", BindTrust::Untrusted, "runner"),
        ),
    ] {
        install_route(
            &executor,
            delivery,
            &mut routes,
            &mut root_channels,
            channel,
            identity,
            root,
            &metrics,
        );
        assert!(Arc::ptr_eq(
            &installed,
            &ctx.bash_background().route_delivery_snapshot()
        ));
    }
    remove_route_channel(&mut routes, &mut root_channels, channel).unwrap();
    sync_route_change(&executor, delivery, &routes, &root_channels, root, &metrics);
    assert!(Arc::ptr_eq(
        &installed,
        &ctx.bash_background().route_delivery_snapshot()
    ));
    remove_route_channel(&mut routes, &mut root_channels, duplicate).unwrap();
    sync_route_change(&executor, delivery, &routes, &root_channels, root, &metrics);
    assert!(!roots[1]
        .1
        .bash_background()
        .route_delivery_snapshot()
        .contains("new-session"));
}

/// The bind opens the checkout before its route is installed, so what kind of
/// session binds must be known by then: a bind of a worker alone refreshes
/// no call graph.
#[test]
fn a_workers_program_leaves_the_call_graph_of_its_checkout_alone() {
    let (dir, _) = test_support::test_root("route-delivery-run");
    let app = crate::test_app();
    let executor = Executor::new();
    let metrics = DispatchPathMetrics::new();
    let delivery = &app.route_delivery_sessions;
    let root = ProjectRootId::from_path(dir.path()).unwrap();
    let ctx = Arc::new(AppContext::from_app(Arc::clone(&app), Config::default()));
    assert!(executor.register_actor(root.clone(), Arc::clone(&ctx)));
    let route = |session: &str, kind: Option<&str>| {
        let mut identity =
            route_identity_with_harness(&root, session, BindTrust::FirstParty, "runner");
        Arc::get_mut(&mut identity.0).unwrap().scope = kind.map(|kind| {
            serde_json::from_value(json!({
                "owner": {"kind": "reserved", "module_id": "prefrontal-core"},
                "ref": kind, "scope_epoch": 1, "kind": kind, "owner_authorized": true
            }))
            .unwrap()
        });
        identity
    };
    let mut routes = HashMap::new();
    let mut root_channels = HashMap::new();
    let mut allowed_after = |channel: u16, identity: RouteIdentity| {
        prepare_bind(
            &executor,
            delivery,
            &routes,
            &root_channels,
            &identity,
            &metrics,
        );
        let while_binding = ctx.background_callgraph_refresh_allowed();
        install_route(
            &executor,
            delivery,
            &mut routes,
            &mut root_channels,
            route_key(channel, 1),
            identity,
            &root,
            &metrics,
        );
        (while_binding, ctx.background_callgraph_refresh_allowed())
    };
    assert_eq!(
        allowed_after(1, route("worker", Some("worker"))),
        (false, false)
    );
    assert_eq!(
        allowed_after(2, route("worker", Some("ephemeral"))),
        (false, false)
    );
    assert!(allowed_after(3, route("head", Some("head"))).1);
}

#[test]
fn a_bind_knows_its_own_session_before_the_route_is_installed() {
    let (_dir, root) = test_support::test_root("route-delivery-first-bind");
    let ctx = test_support::test_ctx();
    let app = ctx.app();
    let delivery = &app.route_delivery_sessions;
    let executor = Executor::new();
    assert!(executor.register_actor(root.clone(), Arc::clone(&ctx)));
    let metrics = DispatchPathMetrics::new();
    let session = |kind: &str| {
        let mut identity = test_support::route_identity(&root, kind);
        Arc::get_mut(&mut identity.0).unwrap().scope = Some(
            serde_json::from_value(json!({
                "owner": {"kind": "reserved", "module_id": "prefrontal-core"},
                "ref": kind, "scope_epoch": 1, "kind": kind, "owner_authorized": true
            }))
            .unwrap(),
        );
        identity
    };
    let mut routes = HashMap::new();
    let mut root_channels = HashMap::new();
    let prepare = |routes: &_, root_channels: &_, binding: RouteIdentity| {
        prepare_bind(
            &executor,
            delivery,
            routes,
            root_channels,
            &binding,
            &metrics,
        );
        ctx.background_callgraph_refresh_allowed()
    };
    assert!(!prepare(&routes, &root_channels, session("worker")));
    assert!(prepare(&routes, &root_channels, session("head")));

    let head = route_key(1, 1);
    insert_route_channel(&mut routes, &mut root_channels, head, session("head"));
    assert!(
        prepare(&routes, &root_channels, session("worker")),
        "a worker joining a head's root takes nothing from the head"
    );
}

#[test]
fn personal_subagent_keeps_index_refresh_enabled_on_its_own() {
    use super::super::route_test_fixtures::chat_route;
    use subc_protocol::scope::ScopeKind;

    let (_dir, root) = test_support::test_root("personal-index");
    let ctx = test_support::test_ctx();
    let executor = Executor::new();
    let metrics = DispatchPathMetrics::new();
    assert!(executor.register_actor(root.clone(), Arc::clone(&ctx)));
    for (kind, personal, refresh) in [
        (ScopeKind::Worker, false, false),
        (ScopeKind::Head, true, true),
        (ScopeKind::Worker, true, true),
    ] {
        let route = chat_route(&root, "chat", kind, personal);
        let delivery = &ctx.app().route_delivery_sessions;
        let (mut routes, mut channels) = (HashMap::new(), HashMap::new());
        prepare_bind(&executor, delivery, &routes, &channels, &route, &metrics);
        assert_eq!(ctx.background_callgraph_refresh_allowed(), refresh);
        install_route(
            &executor,
            delivery,
            &mut routes,
            &mut channels,
            route_key(1, 1),
            route,
            &root,
            &metrics,
        );
        assert_eq!(ctx.background_callgraph_refresh_allowed(), refresh);
    }
}

#[cfg(unix)]
#[test]
fn bound_legacy_spawn_pushes_completion_without_another_route_sync() {
    use crate::bash_background::{BgTaskStatus, HardKill};

    let (dir, root) = test_support::test_root("route-delivery-bash");
    let ctx = test_support::test_ctx();
    let app = ctx.app();
    let delivery = &app.route_delivery_sessions;
    let executor = Executor::new();
    assert!(executor.register_actor(root.clone(), Arc::clone(&ctx)));
    let metrics = DispatchPathMetrics::new();
    let mut routes = HashMap::new();
    let mut root_channels = HashMap::new();
    prepare_bind(
        &executor,
        delivery,
        &routes,
        &root_channels,
        &test_support::route_identity(&root, "legacy-completion"),
        &metrics,
    );
    let session = "legacy-completion";
    install_route(
        &executor,
        delivery,
        &mut routes,
        &mut root_channels,
        route_key(1, 1),
        test_support::route_identity(&root, session),
        &root,
        &metrics,
    );

    let (tx, rx) = std::sync::mpsc::channel();
    ctx.set_progress_sender(Some(Arc::new(Box::new(move |frame| {
        if let crate::protocol::PushFrame::BashCompleted(done) = frame {
            let _ = tx.send(done);
        }
    }))));
    // No retained launch identity: the completion push must use route liveness.
    let task_id = ctx
        .bash_background()
        .spawn(
            crate::sandbox_spawn::SpawnPlan::Unsandboxed,
            "printf 'finished\\n'",
            session.to_owned(),
            dir.path().to_path_buf(),
            HashMap::new(),
            HardKill::After(Duration::from_secs(10)),
            None,
            ctx.storage_dir(),
            1,
            true,
            false,
            Some(dir.path().to_path_buf()),
        )
        .unwrap();
    let done = rx.recv_timeout(Duration::from_secs(30)).unwrap();
    assert_eq!(done.task_id, task_id);
    assert_eq!(done.session_id, session);
    assert_eq!(done.status, BgTaskStatus::Completed);
    assert!(done.launching_identity.is_none());
}

#[cfg(test)]
use aft_engine::test_bridge::bash_remote::BgTaskRegistryTestExt as _;
#[cfg(test)]
use aft_engine::test_bridge::display_data::AppContextTestExt as _;
