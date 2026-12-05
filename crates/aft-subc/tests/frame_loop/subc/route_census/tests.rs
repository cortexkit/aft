use super::*;

#[derive(Default)]
struct Fixture {
    roots: HashMap<ProjectRootId, RootMeta>,
    channels: HashMap<ProjectRootId, HashSet<RouteChannel>>,
    routes: HashMap<RouteChannel, RouteIdentity>,
    active: ActiveToolCalls,
}

impl Fixture {
    fn bind(
        &mut self,
        root: &ProjectRootId,
        channel: u16,
        scoped: bool,
        principal: &str,
        at: Instant,
    ) {
        let mut identity = test_support::route_identity(root, "head-session");
        let data = Arc::get_mut(&mut identity.0).unwrap();
        if scoped {
            data.scope = Some(ScopeStamp::new(
                Principal::Direct,
                "scope-id",
                7,
                subc_protocol::scope::ScopeKind::Head,
            ));
        }
        if let AuthenticatedPrincipal::RouteBind { principal_id, .. } = &mut data.spawn_principal {
            *principal_id = Some(principal.into());
        }
        let route = route_key(channel, 1);
        insert_route_channel(&mut self.routes, &mut self.channels, route, identity);
        self.roots
            .entry(root.clone())
            .or_insert_with(|| RootMeta::new(at))
            .route_activity
            .insert(route, RouteActivity::new(at));
    }

    fn snapshot(
        &self,
        executor: &Executor,
        metrics: &DispatchPathMetrics,
        at: Instant,
    ) -> Snapshot {
        snapshot(
            &self.roots,
            &self.channels,
            &self.routes,
            &self.active,
            executor,
            metrics,
            at,
        )
    }
}

#[test]
fn route_census_demand_clock_ignores_health_and_resets_only_on_admitted_call() {
    let dir = tempfile::tempdir().unwrap();
    let root = ProjectRootId::from_path(dir.path()).unwrap();
    let now = Instant::now();
    let bound = now - Duration::from_secs(4000);
    let mut fixture = Fixture::default();
    let metrics = DispatchPathMetrics::new();
    let executor = Executor::new();
    fixture.bind(&root, 1, false, "direct", bound);
    let before = fixture.snapshot(&executor, &metrics, now).render(&executor);
    assert_eq!(before["summary"]["all_routes_idle_over_30m_roots"], 1);
    assert_eq!(before["roots"][0]["routes"][0]["bind_age_ms"], 4_000_000);
    assert!(before["roots"][0]["routes"][0]["last_tool_call_age_ms"].is_null());
    note_tool_call(fixture.roots.get_mut(&root).unwrap(), route_key(1, 1), now);
    let later = now + Duration::from_secs(60);
    let mut report = build_health_report(
        &HealthRollupCache::new(),
        &executor,
        &HashMap::new(),
        &metrics,
        &crate::test_app(),
    );
    health::with_route_ownership_summary(
        &mut report,
        fixture.snapshot(&executor, &metrics, later).summary(),
    );
    let polled = fixture
        .snapshot(&executor, &metrics, later)
        .render(&executor);
    assert_eq!(polled["roots"][0]["last_tool_call_age_ms"], 60_000);
    assert_eq!(
        polled["roots"][0]["routes"][0]["last_tool_call_age_ms"],
        60_000
    );
    assert_eq!(polled["summary"]["all_routes_idle_over_30m_roots"], 0);
    note_tool_call(
        fixture.roots.get_mut(&root).unwrap(),
        route_key(1, 1),
        later,
    );
    let reset = fixture
        .snapshot(&executor, &metrics, later)
        .render(&executor);
    assert_eq!(reset["roots"][0]["routes"][0]["idle_age_ms"], 0);
}

#[test]
fn route_census_scope_and_principal_totals_include_omitted_routes_and_overlap_roots() {
    let dir = tempfile::tempdir().unwrap();
    let root = ProjectRootId::from_path(dir.path()).unwrap();
    let now = Instant::now();
    let mut fixture = Fixture::default();
    let metrics = DispatchPathMetrics::new();
    let executor = Executor::new();
    for channel in 1..=40 {
        fixture.bind(
            &root,
            channel,
            channel != 1,
            if channel == 1 {
                "direct"
            } else {
                "reserved:broca"
            },
            now,
        );
    }
    let scope = fixture.routes[&route_key(2, 1)].scope.clone().unwrap();
    metrics.scope_descriptions.lock().unwrap().record(
        &scope,
        Some(&ModuleControlResponseToModule::ScopeDescribe {
            status: subc_protocol::scope::ScopeStatus::Ended,
            scope_epoch: Some(7),
            daemon_incarnation: "not-exposed".into(),
            owner_synced: true,
            owner_configured: true,
            scope: None,
        }),
        now - Duration::from_secs(4),
    );
    let value = fixture.snapshot(&executor, &metrics, now).render(&executor);
    assert_eq!(value["roots"][0]["route_count"], 40);
    assert_eq!(
        value["roots"][0]["routes"].as_array().unwrap().len(),
        ROUTE_LIMIT
    );
    assert_eq!(value["roots"][0]["routes_omitted"], 8);
    assert_eq!(value["summary"]["scoped"], json!({"routes":39,"roots":1}));
    assert_eq!(value["summary"]["unscoped"], json!({"routes":1,"roots":1}));
    assert_eq!(value["summary"]["roots_with_ended_scopes"], 1);
    assert_eq!(
        value["summary"]["by_principal"][1]["principal"],
        "reserved:broca"
    );
    assert_eq!(
        value["summary"]["by_principal"][1]["bound"],
        json!({"routes":39,"roots":1})
    );
    assert_eq!(value["roots"][0]["routes"][0]["scope"], "none");
    assert_eq!(
        value["roots"][0]["routes"][1]["scope"],
        json!({"owner":"direct","ref":"scope-id","epoch":7})
    );
    assert_eq!(
        value["roots"][0]["routes"][1]["scope_describe"]["status"],
        "ended"
    );
    assert_eq!(
        value["roots"][0]["routes"][1]["scope_describe"]["age_ms"],
        4000
    );
    assert!(!value.to_string().contains("not-exposed"));
}

#[test]
fn route_census_shows_running_bash_and_watch_without_reading_output_or_waiting_on_state() {
    use crate::task_watches::WatchPattern;
    use crate::tools_test_support::wait_fixture;
    let (dir, ctx, task) = wait_fixture(None);
    let root = ProjectRootId::from_path(dir.path()).unwrap();
    let registry = ctx.bash_background();
    std::fs::write(&task.paths().stdout, "private task output").unwrap();
    std::fs::write(&task.paths().stderr, "").unwrap();
    let watch = registry
        .register_watch(
            task.task_id().to_owned(),
            WatchPattern::Substring("secret pattern".into()),
            false,
        )
        .unwrap();
    std::fs::remove_file(&task.paths().stdout).unwrap();
    std::fs::remove_file(&task.paths().stderr).unwrap();
    let ctx = Arc::new(ctx);
    let executor = Executor::new();
    executor.register_actor(root.clone(), ctx.clone());
    let mut fixture = Fixture::default();
    let now = Instant::now();
    fixture.bind(&root, 1, false, "direct", now);
    fixture.bind(&root, 2, false, "direct", now);
    let metrics = DispatchPathMetrics::new();
    // Registering the actor wakes the executor scheduler. The census try-locks
    // that scheduler before reading the task registry, so even this process-free
    // fixture can briefly report unknown pins. Retry only unknown snapshots;
    // the running task and watch remain registered for the exact counts below.
    let deadline = Instant::now() + Duration::from_secs(10);
    let value = loop {
        let value = fixture.snapshot(&executor, &metrics, now).render(&executor);
        let rendered = value.to_string();
        assert!(!rendered.contains("secret pattern"));
        assert!(!rendered.contains("fake running command"));
        assert!(!rendered.contains("private task output"));
        if !value["roots"][0]["routes"][0]["pins"]["running_bash"].is_null()
            || Instant::now() >= deadline
        {
            break value;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    for route in value["roots"][0]["routes"].as_array().unwrap() {
        assert_eq!(route["pins"]["running_bash"], 1);
        assert_eq!(route["pins"]["active_watch"], 1);
        assert_eq!(route["last_background_work_age_ms"], 0);
    }
    let guard = task.state().lock().unwrap();
    let busy = fixture.snapshot(&executor, &metrics, now).render(&executor);
    assert!(busy["roots"][0]["routes"][0]["pins"]["running_bash"].is_null());
    drop(guard);
    ctx.bash_background()
        .unregister_watch(&task.task_id(), &watch);
}

#[test]
fn route_census_attributes_inflight_and_read_pins_to_the_calling_route() {
    let dir = tempfile::tempdir().unwrap();
    let root = ProjectRootId::from_path(dir.path()).unwrap();
    let executor = Executor::new();
    executor.register_actor(
        root.clone(),
        Arc::new(AppContext::from_app(crate::test_app(), Config::default())),
    );
    let mut fixture = Fixture::default();
    let metrics = DispatchPathMetrics::new();
    let now = Instant::now();
    fixture.bind(&root, 1, false, "direct", now);
    fixture.bind(&root, 2, false, "direct", now);
    let (started_tx, started_rx) = crossbeam_channel::bounded(1);
    let (release_tx, release_rx) = crossbeam_channel::bounded::<()>(1);
    let response = submit_active_tool_call(
        &executor,
        &fixture.active,
        route_key(1, 1),
        70,
        None,
        root,
        Lane::PureRead,
        "subc-1-70".into(),
        RouteDetachPolicy::RetainForReplay,
        "read",
        RequestFrameMeta {
            ver: PROTOCOL_VERSION,
            flags: control_flags(),
            deadline: None,
        },
        Box::new(move |_| {
            started_tx.send(()).unwrap();
            let _ = release_rx.recv();
            Response::success("subc-1-70", json!({}))
        }),
    );
    started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    // The census reads the executor's running read requests with a
    // try-lock and reports `read_lease: null` (unknown) when the scheduler
    // holds that lock at that instant. Take snapshots until one is not
    // contended; the parked job keeps both pins in place meanwhile.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let value = loop {
        let value = fixture.snapshot(&executor, &metrics, now).render(&executor);
        if !value["roots"][0]["routes"][0]["pins"]["read_lease"].is_null()
            || std::time::Instant::now() >= deadline
        {
            break value;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    drop(release_tx);
    assert!(response.blocking_recv().unwrap().success);
    assert_eq!(value["roots"][0]["routes"][0]["pins"]["in_flight_call"], 1);
    assert_eq!(value["roots"][0]["routes"][0]["pins"]["read_lease"], 1);
    assert_eq!(value["roots"][0]["routes"][1]["pins"]["in_flight_call"], 0);
    assert_eq!(value["roots"][0]["routes"][1]["pins"]["read_lease"], 0);
}

#[test]
fn route_census_200_roots_500_routes_is_a_single_join_pass() {
    let dir = tempfile::tempdir().unwrap();
    let executor = Executor::new();
    let metrics = DispatchPathMetrics::new();
    let now = Instant::now();
    let mut fixture = Fixture::default();
    let mut channel = 1;
    for index in 0..200 {
        let path = dir.path().join(format!("root-{index}"));
        std::fs::create_dir(&path).unwrap();
        let root = ProjectRootId::from_path(&path).unwrap();
        for _ in 0..(if index < 100 { 3 } else { 2 }) {
            fixture.bind(&root, channel, false, "direct", now);
            channel += 1;
        }
    }
    let joined = fixture.snapshot(&executor, &metrics, now);
    assert_eq!(
        joined.routes_examined, 500,
        "the join must visit each route once, not once per root"
    );
    let value = joined.render(&executor);
    assert_eq!(value["roots"].as_array().unwrap().len(), 200);
    assert_eq!(value["summary"]["bound_routes"], 500);
    assert_eq!(
        value["roots"]
            .as_array()
            .unwrap()
            .iter()
            .map(|root| root["routes"].as_array().unwrap().len())
            .sum::<usize>(),
        500
    );
}

#[test]
fn route_census_caps_roots_principals_and_description_history_with_counts() {
    let dir = tempfile::tempdir().unwrap();
    let executor = Executor::new();
    let metrics = DispatchPathMetrics::new();
    let now = Instant::now();
    let mut fixture = Fixture::default();
    for index in 0..ROOT_LIMIT + 2 {
        let path = dir.path().join(format!("root-{index}"));
        std::fs::create_dir(&path).unwrap();
        let root = ProjectRootId::from_path(&path).unwrap();
        fixture.bind(
            &root,
            (index + 1) as u16,
            false,
            &format!("reserved:owner-{index:03}"),
            now,
        );
    }
    let value = fixture.snapshot(&executor, &metrics, now).render(&executor);
    assert_eq!(value["roots"].as_array().unwrap().len(), ROOT_LIMIT);
    assert_eq!(value["roots_omitted"], 2);
    assert_eq!(value["summary"]["bound_roots"], ROOT_LIMIT + 2);
    assert_eq!(
        value["summary"]["principals_omitted"],
        ROOT_LIMIT + 2 - PRINCIPAL_LIMIT
    );
    assert_eq!(
        value["summary"]["omitted_principal_routes"],
        ROOT_LIMIT + 2 - PRINCIPAL_LIMIT
    );
    assert_eq!(
        value["summary"]["omitted_principal_roots"],
        ROOT_LIMIT + 2 - PRINCIPAL_LIMIT
    );
    let mut history = metrics.scope_descriptions.lock().unwrap();
    for epoch in 0..=DESCRIPTION_LIMIT {
        let scope = ScopeStamp::new(
            Principal::Direct,
            "one-scope",
            epoch as u64,
            subc_protocol::scope::ScopeKind::Head,
        );
        history.record(&scope, None, now);
    }
    assert_eq!(history.entries.len(), DESCRIPTION_LIMIT);
    assert_eq!(history.evicted, 1);
}

#[cfg(test)]
use aft_engine::test_bridge::bash_remote::BgTaskTestExt as _;
