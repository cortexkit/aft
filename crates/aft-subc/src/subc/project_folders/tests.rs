use super::*;

pub(super) fn record(root: &Path, state: &str) -> Value {
    let platform = if cfg!(windows) { "windows" } else { "unix" };
    let file_id = dir_identity(root).map(|(volume, index)| format!("{platform}:{volume}:{index}"));
    json!({"root": root, "remotes": [], "identity": "bound", "incarnation": null,
        "fileId": file_id,
        "registrationEpoch": null, "approval": {"state": state, "journalSeq": null},
        "rootKey": {"kind": "label", "rootKey": "source"}})
}

pub(super) fn catalog(roots: &[&Path], records: &[Value], generation: i64) -> EnumerateReply {
    serde_json::from_value(json!({"workspaces": [], "generation": generation,
        "incarnation": "fixture", "projects": [{"projectId": "project-one", "name": "Project",
        "roots": roots, "implicit": false, "refKind": "local", "rootRecords": records}]}))
    .unwrap()
}

pub(super) fn resolution(root: &Path, generation: i64, incarnation: &str) -> ResolveReply {
    serde_json::from_value(
        json!({"projectId": "project-one", "via": "root", "gone": false,
        "canonicalRoot": root, "generation": generation, "incarnation": incarnation}),
    )
    .unwrap()
}

async fn wait_for_held_text(reader: &AppContext) {
    use crate::data_layer::checkout::PlaneStatus;
    use crate::data_layer::surfaces::{report, DataCheckoutProbe};

    let deadline = Instant::now() + Duration::from_secs(30);
    run_configure_tail_maintenance(reader);
    loop {
        if reader
            .project_folder_checkout()
            .and_then(|checkout| checkout.view())
            .is_some_and(|view| !view.rescanning() && view.status().text == PlaneStatus::Ready)
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "held text index did not publish (watcher gap: {}, index: {:?})",
            reader.watcher_gap_pending(),
            report(reader)
        );
        // The tail starts asynchronous index work. Do not keep asking an
        // already bound checkout to refresh while waiting for it to settle.
        if matches!(
            reader.probe_data_checkout(),
            Some(DataCheckoutProbe::NotBound)
        ) {
            run_configure_tail_maintenance(reader);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn project_folder_registry_checks_versions_before_reenumerating() {
    let tmp = tempfile::tempdir().unwrap();
    let new_root = |name| {
        let path = tmp.path().join(name);
        std::fs::create_dir(&path).unwrap();
        ProjectRootId::from_path(&path).unwrap()
    };
    let primary = new_root("primary");
    let old = new_root("old");
    let added = new_root("added");
    let observe = |g| std::future::ready(Ok(resolution(primary.as_path(), g, "fixture")));
    let enumerate = |root: &ProjectRootId, generation| {
        let path = root.as_path();
        std::future::ready(Ok(catalog(
            &[path],
            &[record(path, "approved")],
            generation,
        )))
    };
    let Change::Replace(Some(first)) =
        refresh("project-one", None, observe(1), enumerate(&old, 1)).await
    else {
        panic!("initial enumeration must publish the approved set");
    };
    assert_eq!(
        first.roots.keys().collect::<HashSet<_>>(),
        HashSet::from([&old])
    );
    assert!(matches!(
        refresh("project-one", Some(&first), observe(1), async {
            panic!("same version should not enumerate")
        })
        .await,
        Change::Unchanged
    ));
    let Change::Replace(Some(next)) = refresh(
        "project-one",
        Some(&first),
        observe(2),
        enumerate(&added, 2),
    )
    .await
    else {
        panic!("generation change must replace the approved set");
    };
    assert_eq!(
        next.roots.keys().collect::<HashSet<_>>(),
        HashSet::from([&added])
    );
    let mut restarted = catalog(&[], &[], 0);
    restarted.incarnation = "restarted".to_owned();
    assert!(matches!(refresh("project-one", Some(&next),
        std::future::ready(Ok(resolution(primary.as_path(), 0, "restarted"))),
        std::future::ready(Ok(restarted))).await, Change::Replace(Some(snapshot)) if snapshot.roots.is_empty()));
    assert!(
        matches!(
            refresh("project-one", Some(&next), observe(3), enumerate(&added, 2)).await,
            Change::Replace(None)
        ),
        "a response older than resolve does not verify approvals"
    );
    assert!(matches!(
        refresh(
            "project-one",
            Some(&next),
            std::future::ready(Err("offline".into())),
            async { panic!("an unreachable resolve should not enumerate") }
        )
        .await,
        Change::Unanswered
    ));
}

#[test]
fn approved_records_only_and_no_home_or_volume_root() {
    let tmp = tempfile::tempdir().unwrap();
    let make = |name| {
        let path = tmp.path().join(name);
        std::fs::create_dir(&path).unwrap();
        ProjectRootId::from_path(&path).unwrap().into_path_buf()
    };
    let approved = make("approved");
    let unapproved = make("unapproved");
    let missing_record = make("missing-record");
    let replaced = make("replaced");
    let home = make("home");
    let volume = ProjectRootId::from_path(approved.ancestors().last().unwrap())
        .unwrap()
        .into_path_buf();
    let roots = [
        &*approved,
        &*unapproved,
        &*missing_record,
        &*replaced,
        &*home,
        &*volume,
    ];
    let mut stale = record(&replaced, "approved");
    stale["fileId"] = json!("stale-filesystem-identity");
    let reply = catalog(
        &roots,
        &[
            record(&approved, "approved"),
            record(&unapproved, "unapproved"),
            stale,
            record(&home, "approved"),
            record(&volume, "approved"),
        ],
        1,
    );
    assert_eq!(
        approved_paths(&reply, "project-one", Some(&home), Some(&home))
            .0
            .into_keys()
            .collect::<HashSet<_>>(),
        HashSet::from([ProjectRootId::from_path(&approved).unwrap()])
    );
    assert!(
        approved_paths(&reply, "someone-else", Some(&home), Some(&home))
            .0
            .is_empty()
    );
}

#[test]
fn periodic_identity_check_prunes_replaced_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("side");
    std::fs::create_dir(&path).unwrap();
    let root = ProjectRootId::from_path(&path).unwrap();
    let expected = dir_identity(root.as_path()).unwrap();
    let snapshot = Snapshot {
        version: Version {
            incarnation: "fixture".into(),
            generation: 1,
        },
        roots: HashMap::from([(root.clone(), expected)]),
        missing_file_ids: HashSet::new(),
    };
    assert!(matches!(snapshot.clone().recheck(), Change::Prune(stale) if stale.is_empty()));
    std::fs::rename(&path, tmp.path().join("old-side")).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert!(matches!(snapshot.recheck(), Change::Prune(stale) if stale == [(root, expected)]));
}

#[tokio::test]
async fn missing_file_id_keeps_only_existing_holders_and_retries_same_version() {
    let tmp = tempfile::tempdir().unwrap();
    let create = |name| {
        let path = tmp.path().join(name);
        std::fs::create_dir(&path).unwrap();
        ProjectRootId::from_path(&path).unwrap()
    };
    let primary = create("primary");
    let side = create("side");
    let path = side.as_path();
    let complete = record(path, "approved");
    let mut missing = complete.clone();
    missing.as_object_mut().unwrap().remove("fileId");
    let read = |generation, record| std::future::ready(Ok(catalog(&[path], &[record], generation)));
    let resolve =
        |generation| std::future::ready(Ok(resolution(primary.as_path(), generation, "fixture")));
    let Change::Replace(Some(initially_missing)) =
        refresh("project-one", None, resolve(1), read(1, missing.clone())).await
    else {
        panic!("initial enumeration must publish a snapshot");
    };
    assert!(initially_missing.roots.is_empty());
    let Change::Replace(Some(verified)) = refresh(
        "project-one",
        Some(&initially_missing),
        resolve(1),
        read(1, complete.clone()),
    )
    .await
    else {
        panic!("a missing file id must trigger another enumeration without a version change");
    };
    assert!(verified.roots.contains_key(&side));
    let Change::Replace(Some(incomplete)) =
        refresh("project-one", Some(&verified), resolve(2), read(2, missing)).await
    else {
        panic!("the newer enumeration must publish a snapshot");
    };
    assert_eq!(incomplete.roots.get(&side), verified.roots.get(&side));

    let first = route_key(7, 1);
    let second = route_key(8, 1);
    let make_route = |session| {
        let mut route = test_support::route_identity(&primary, session);
        let mut stamp = ScopeStamp::new(
            subc_protocol::Principal::Direct,
            session,
            1,
            ScopeKind::Head,
        );
        stamp.project_id = Some("project-one".into());
        Arc::get_mut(&mut route.0).unwrap().scope = Some(stamp);
        route
    };
    let routes = HashMap::from([(first, make_route("first")), (second, make_route("second"))]);
    let mut meta = RootMeta::new(Instant::now());
    meta.project_holds
        .insert(first, RouteHold::new(&side, &routes[&first]));
    let live_roots = HashMap::from([(side.clone(), meta)]);
    let mut projects = Projects::default();
    projects.projects.insert(
        "project-one".into(),
        Project {
            snapshot: Some(incomplete),
            routes: HashSet::from([first, second]),
            next_check: Some(Instant::now() + CHECK_INTERVAL),
            ..Default::default()
        },
    );
    let holds = projects.observe(&routes, &live_roots, Path::new("no-live-registry"));
    assert_eq!(holds[&side].channels, HashSet::from([first]));
}

/// Without an answer from the registry nobody knows whether the person still
/// approves a folder. Its reads end after a while; its index waits.
#[tokio::test]
async fn approved_reads_end_while_the_registry_does_not_answer() {
    let tmp = tempfile::tempdir().unwrap();
    let create = |name| {
        let path = tmp.path().join(name);
        std::fs::create_dir(&path).unwrap();
        ProjectRootId::from_path(&path).unwrap()
    };
    let (primary, side) = (create("primary"), create("side"));
    let path = side.as_path();
    let Change::Replace(Some(snapshot)) = refresh(
        "project-one",
        None,
        std::future::ready(Ok(resolution(primary.as_path(), 1, "fixture"))),
        std::future::ready(Ok(catalog(&[path], &[record(path, "approved")], 1))),
    )
    .await
    else {
        panic!("the registry approves the folder");
    };
    let channel = route_key(7, 1);
    let mut route = test_support::route_identity(&primary, "session");
    let mut stamp = ScopeStamp::new(
        subc_protocol::Principal::Direct,
        "session",
        1,
        ScopeKind::Head,
    );
    stamp.project_id = Some("project-one".into());
    Arc::get_mut(&mut route.0).unwrap().scope = Some(stamp);
    let routes = HashMap::from([(channel, route)]);
    let ctx = test_support::test_ctx();
    ctx.set_canonical_cache_root(primary.as_path().to_path_buf());

    let mut projects = Projects::default();
    projects.projects.insert(
        "project-one".into(),
        Project {
            routes: HashSet::from([channel]),
            next_check: Some(Instant::now() + CHECK_INTERVAL),
            ..Default::default()
        },
    );
    let start = Instant::now();
    let readable = |projects: &mut Projects, now| {
        let holds = projects.observe(&routes, &HashMap::new(), Path::new("no-live-registry"));
        assert!(holds.contains_key(&side), "the index stays");
        let mut readers = Default::default();
        projects.record_approved_folders(&routes, &mut readers, now);
        ctx.app().publish_project_folder_readers(readers);
        !ctx.approved_project_folders("session").is_empty()
    };
    let settle = |projects: &mut Projects, answered, change, now| {
        let project = projects.projects.get_mut("project-one").unwrap();
        project.settle(answered, change, now);
    };
    settle(&mut projects, true, Change::Replace(Some(snapshot)), start);
    for (check, open) in [(1, true), (2, true), (3, false)] {
        settle(&mut projects, false, Change::Unanswered, start);
        assert_eq!(readable(&mut projects, start), open, "check {check}");
    }
    settle(&mut projects, true, Change::Unchanged, start);
    assert!(readable(&mut projects, start));
    // Checks can also take too long to fail three times.
    let late = start + MAX_ANSWER_AGE;
    assert!(readable(&mut projects, late - Duration::from_secs(1)));
    assert!(!readable(&mut projects, late));
    settle(&mut projects, true, Change::Unchanged, late);
    assert!(readable(&mut projects, late));
}

#[test]
fn worker_stamp_is_not_a_project_index_holder() {
    let make = |kind| {
        let mut stamp = subc_protocol::scope::ScopeStamp::new(
            subc_protocol::Principal::Direct,
            "scope",
            1,
            kind,
        );
        stamp.project_id = Some("project-one".into());
        stamp
    };
    assert_eq!(project_id(&make(ScopeKind::Head)), Some("project-one"));
    assert_eq!(project_id(&make(ScopeKind::Worker)), None);
}

#[tokio::test]
async fn spend_usage_project_stamp_lives_for_the_extra_folder_hold() {
    use aft_base::spend_usage::{background_owner, Owner};

    let (_primary_dir, primary) = test_support::test_root("spend-project-primary");
    let (extra_dir, extra) = test_support::test_root("spend-project-extra");
    let first = route_key(7, 1);
    let second = route_key(8, 1);
    let stamped_route = |session: &str| {
        let mut route = test_support::route_identity(&primary, session);
        let mut stamp = ScopeStamp::new(
            subc_protocol::Principal::Direct,
            session,
            1,
            ScopeKind::Head,
        );
        stamp.project_id = Some("project-spend".into());
        stamp.attributes.agent_id = Some("agent-spend".into());
        Arc::get_mut(&mut route.0).unwrap().scope = Some(stamp);
        route
    };
    let mut routes = HashMap::from([
        (first, stamped_route("first")),
        (second, stamped_route("second")),
    ]);
    let mut root_channels =
        RootChannels::from(HashMap::from([(primary, HashSet::from([first, second]))]));
    let pending = HashMap::new();
    let mut live = HashMap::from([(extra.clone(), RootMeta::new(Instant::now()))]);
    let mut projects = Projects::default();

    let app = crate::test_app();
    let executor = Arc::new(Executor::new());
    let standing = Arc::new(standing::StandingActor::new(app.clone(), executor.clone()));
    let (lossy_tx, _lossy) = mpsc::channel(8);
    let (reliable_tx, _reliable) = push::ReliableIngress::channel(Arc::default());
    let push = PushSenders {
        lossy_tx,
        reliable_tx,
        lossy_overflow: Arc::default(),
        lossy_seq: Arc::default(),
    };
    let storage = extra_dir.path().join("storage");
    let runtime = || Runtime {
        app: &app,
        executor: &executor,
        standing: &standing,
        push: &push,
        storage: &storage,
        user_config: None,
        settings: None,
        dispatch: |_, _| panic!("the already configured extra folder needs no bind"),
    };
    let held = HashMap::from([(
        extra.clone(),
        Hold {
            identity: dir_identity(extra.as_path()).unwrap(),
            channels: HashSet::from([first, second]),
        },
    )]);
    assert_eq!(background_owner(Some(extra.as_path())), Owner::default());
    projects.reconcile(
        runtime(),
        held,
        &routes,
        &mut live,
        &mut root_channels,
        &pending,
    );
    let expected = Owner {
        agent_id: None,
        project_id: Some("project-spend".into()),
    };
    assert_eq!(background_owner(Some(extra.as_path())), expected);

    routes.remove(&first);
    remove_route_hold(first, &mut live, &mut root_channels, &pending, &executor);
    assert_eq!(background_owner(Some(extra.as_path())), expected);

    projects.reconcile(
        runtime(),
        Holds::new(),
        &routes,
        &mut live,
        &mut root_channels,
        &pending,
    );
    assert_eq!(background_owner(Some(extra.as_path())), Owner::default());
    assert!(
        routes.contains_key(&second),
        "the route survives revocation of its extra folder"
    );
}

#[tokio::test]
async fn project_folder_binds_share_indexes_and_release_after_the_last_route() {
    crate::subc::lower_hooks::register();
    let tmp = tempfile::tempdir().unwrap();
    let create = |name| {
        let path = tmp.path().join(name);
        std::fs::create_dir_all(path.join("src")).unwrap();
        ProjectRootId::from_path(&path).unwrap()
    };
    let primary = create("origin");
    let side = create("side");
    let nested = create("origin/nested");
    let parent = primary.as_path().parent().unwrap();
    let storage = tmp.path().join("storage");
    let file = side.as_path().join("src/lib.rs");
    let blocked = side.as_path().join("blocked.txt");
    std::fs::write(&blocked, "unrelated denied file\n").unwrap();
    assert!(std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(side.as_path())
        .status()
        .unwrap()
        .success());
    std::fs::write(
        side.as_path().join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::write(
        &file,
        "pub fn the_target() {}\npub fn held_folder_witness() { the_target(); }\n",
    )
    .unwrap();
    let user_config = tmp.path().join("aft.jsonc");
    std::fs::write(
        &user_config,
        r#"{"indexes":{"trigram":true,"callgraph":true,"semantic":false}}"#,
    )
    .unwrap();

    let app = crate::test_app();
    let executor = Arc::new(Executor::new());
    let standing = Arc::new(standing::StandingActor::new(app.clone(), executor.clone()));
    let (lossy_tx, _lossy) = mpsc::channel(8);
    let (reliable_tx, _reliable) = push::ReliableIngress::channel(Arc::default());
    let senders = PushSenders {
        lossy_tx,
        reliable_tx,
        lossy_overflow: Arc::default(),
        lossy_seq: Arc::default(),
    };
    let runtime = || Runtime {
        app: &app,
        executor: &executor,
        standing: &standing,
        push: &senders,
        storage: &storage,
        user_config: Some(&user_config),
        settings: None,
        dispatch: |req, ctx| crate::commands::configure::handle_configure(&req, ctx),
    };
    let channel_a = route_key(8, 1);
    let channel_b = route_key(7, 1);
    let make = |session: &str| {
        let mut identity = test_support::route_identity(&primary, session);
        let mut stamp = ScopeStamp::new(
            subc_protocol::Principal::Direct,
            session,
            1,
            ScopeKind::Head,
        );
        stamp.project_id = Some("project-one".into());
        stamp.attributes.agent_id = Some(format!("agent-{session}"));
        Arc::get_mut(&mut identity.0).unwrap().scope = Some(stamp);
        identity
    };
    let mut routes = HashMap::from([(channel_a, make("first")), (channel_b, make("second"))]);
    let mut primary_channels = RootChannels::from(HashMap::from([(
        primary.clone(),
        HashSet::from([channel_a, channel_b]),
    )]));
    let pending = HashMap::new();
    let mut live = HashMap::new();
    let mut projects = Projects::default();
    let Change::Replace(Some(snapshot)) = refresh(
        "project-one",
        None,
        std::future::ready(Ok(resolution(primary.as_path(), 1, "fixture"))),
        std::future::ready(Ok(catalog(
            &[side.as_path(), nested.as_path(), parent],
            &[
                record(side.as_path(), "approved"),
                record(nested.as_path(), "approved"),
                record(parent, "approved"),
            ],
            1,
        ))),
    )
    .await
    else {
        panic!("the fake registry must resolve both chats' project")
    };
    projects.projects.insert(
        "project-one".into(),
        Project {
            snapshot: Some(snapshot),
            routes: HashSet::from([channel_a, channel_b]),
            next_check: Some(Instant::now() + CHECK_INTERVAL),
            ..Default::default()
        },
    );
    let holds = projects.observe(&routes, &HashMap::new(), Path::new("no-live-registry"));
    assert_eq!(holds.len(), 1, "overlapping roots are not held");
    assert_eq!(
        holds.get(&side).map(|hold| &hold.channels),
        Some(&HashSet::from([channel_a, channel_b]))
    );
    projects.reconcile(
        runtime(),
        holds.clone(),
        &routes,
        &mut live,
        &mut primary_channels,
        &pending,
    );
    let reader = executor.actor_context(&side).unwrap();
    assert_eq!(live[&side].project_owner, Some(channel_a));
    let deadline = Instant::now() + Duration::from_secs(30);
    while live[&side].project_bind.is_some() {
        assert!(
            Instant::now() < deadline,
            "project folder configure did not finish"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
        projects.reconcile(
            runtime(),
            holds.clone(),
            &routes,
            &mut live,
            &mut primary_channels,
            &pending,
        );
    }
    assert!(!live[&side].unbound_quiesced);
    assert!(reader.has_meaning_opener());
    assert_eq!(
        reader.project_folder_agent_ids(),
        ["agent-first", "agent-second"]
    );
    assert_eq!(projects.next_bind, 1, "the two chats share one configure");
    wait_for_held_text(&reader).await;
    let deadline = Instant::now() + Duration::from_secs(30);

    let caller = AppContext::from_app(
        Arc::clone(&app),
        Config {
            project_root: Some(primary.as_path().to_path_buf()),
            storage_dir: Some(storage.clone()),
            ..Default::default()
        },
    );
    caller.set_canonical_cache_root(primary.as_path().to_path_buf());
    let approved = caller.approved_project_folders("first");
    assert!(approved.contains(&nested.as_path().to_path_buf()));
    assert!(approved.contains(&parent.to_path_buf()));
    assert!(caller.approved_project_folders("other-session").is_empty());
    let _approval =
        crate::access_policy::ask_route_guard(Some(crate::access_policy::AskRoute::Consent {
            once: vec![crate::access_policy::AccessGrant {
                path: side.as_path().to_path_buf(),
                kind: crate::access_policy::GrantKind::Subtree,
                operation: crate::access_policy::AccessOperation::Read,
            }],
            launch: None,
        }));
    caller
        .validate_index_member(
            "project-folder-clean-read",
            "first",
            side.as_path(),
            crate::context::WorkerSearchTool::Grep,
        )
        .expect(
            "an existing subtree grant covers the clean held folder without requesting approval",
        );
    let req = |command: &str, params: Value| RawRequest {
        id: format!("project-folder-{command}"),
        command: command.into(),
        session_id: Some("first".into()),
        lsp_hints: None,
        params,
    };
    let grep = crate::commands::grep::handle_grep(
        &req(
            "grep",
            json!({
                "pattern": "held_folder_witness", "path": file.parent(), "include": ["lib.rs"],
            }),
        ),
        &caller,
    );
    assert_eq!(grep.data["index_status"], "Ready", "{grep:?}");
    assert!(grep.data.to_string().contains("held_folder_witness"));
    let default = crate::commands::grep::handle_grep(
        &req(
            "grep",
            json!({
                "pattern": "held_folder_witness",
            }),
        ),
        &caller,
    );
    assert_eq!(default.data["total_matches"], 0, "{default:?}");
    let callgraph = crate::commands::callers::handle_callers(
        &req(
            "callers",
            json!({
                "file": file, "symbol": "the_target",
            }),
        ),
        &caller,
    );
    assert!(callgraph.success, "{callgraph:?}");
    assert_eq!(callgraph.data["total_callers"], 1, "{callgraph:?}");
    assert!(callgraph.data.to_string().contains("held_folder_witness"));
    let search = crate::commands::semantic_search::handle_semantic_search(
        &req(
            "semantic_search",
            json!({
                "pattern": "held_folder_witness", "path": side.as_path(),
            }),
        ),
        &caller,
    );
    assert!(search.success, "{search:?}");
    assert_eq!(
        search.data["external_root"],
        side.as_path().display().to_string(),
        "{search:?}"
    );
    assert!(search.data["unindexed_scan"].is_null(), "{search:?}");

    caller.update_config(|config| config.sandbox.read_deny.push(blocked.clone()));
    let denied_grep = crate::commands::grep::handle_grep(
        &req(
            "grep",
            json!({
                "pattern": "held_folder_witness", "path": side.as_path(),
            }),
        ),
        &caller,
    );
    assert_eq!(
        denied_grep.data["index_status"], "Fallback",
        "{denied_grep:?}"
    );
    let denied_search = crate::commands::semantic_search::handle_semantic_search(
        &req(
            "semantic_search",
            json!({
                "pattern": "held_folder_witness", "path": side.as_path(),
            }),
        ),
        &caller,
    );
    assert!(
        denied_search.data["unindexed_scan"].is_object(),
        "{denied_search:?}"
    );
    caller.update_config(|config| config.sandbox.read_deny.clear());

    let metrics = DispatchPathMetrics::new();
    let status = route_census::snapshot(
        &live,
        &primary_channels,
        &routes,
        &ActiveToolCalls::default(),
        &executor,
        &metrics,
        Instant::now(),
    )
    .render(&executor);
    assert_eq!(status["summary"]["bound_routes"], 2);
    assert!(status["roots"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["root_id"] == json!(side.as_path()) && row["route_count"] == 2));

    let added = create("added");
    let entry = |root: &ProjectRootId| record(root.as_path(), "approved");
    for (generation, keep_added) in [(2, true), (3, false)] {
        let project = projects.projects.get_mut("project-one").unwrap();
        let previous = project.snapshot.take().unwrap();
        let reply = if keep_added {
            catalog(
                &[side.as_path(), added.as_path()],
                &[entry(&side), entry(&added)],
                generation,
            )
        } else {
            catalog(&[side.as_path()], &[entry(&side)], generation)
        };
        let Change::Replace(snapshot) = refresh(
            "project-one",
            Some(&previous),
            std::future::ready(Ok(resolution(primary.as_path(), generation, "fixture"))),
            std::future::ready(Ok(reply)),
        )
        .await
        else {
            panic!("a new generation must replace the hold set")
        };
        project.snapshot = snapshot;
        let changed = projects.observe(&routes, &live, Path::new("no-live-registry"));
        projects.reconcile(
            runtime(),
            changed,
            &routes,
            &mut live,
            &mut primary_channels,
            &pending,
        );
        assert_eq!(
            live[&added].project_holds.len(),
            if keep_added { 2 } else { 0 }
        );
        assert_eq!(
            caller
                .approved_project_folders("first")
                .contains(&added.as_path().to_path_buf()),
            keep_added,
        );
    }
    while live[&added].project_bind.is_some() {
        assert!(
            Instant::now() < deadline,
            "released configure did not settle"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
        projects.reconcile(
            runtime(),
            holds.clone(),
            &routes,
            &mut live,
            &mut primary_channels,
            &pending,
        );
    }
    assert!(live[&added].unbound_quiesced && live[&added].project_meaning.is_none());

    let indexed = reader.project_folder_checkout().expect("existing index");
    for (channel, is_last) in [(channel_a, false), (channel_b, true)] {
        routes.remove(&channel);
        remove_route_hold(
            channel,
            &mut live,
            &mut primary_channels,
            &pending,
            &executor,
        );
        assert_eq!(live[&side].unbound_quiesced, is_last);
        if !is_last {
            projects.reconcile(
                runtime(),
                holds.clone(),
                &routes,
                &mut live,
                &mut primary_channels,
                &pending,
            );
            assert_eq!(live[&side].project_owner, Some(channel_b));
            assert!(
                live[&side].project_bind.is_some(),
                "owner loss must schedule configure"
            );
            while live[&side].project_bind.is_some() {
                assert!(
                    Instant::now() < deadline,
                    "replacement owner did not configure"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
                projects.reconcile(
                    runtime(),
                    holds.clone(),
                    &routes,
                    &mut live,
                    &mut primary_channels,
                    &pending,
                );
            }
            assert!(live[&side].project_retry_at.is_none());
            wait_for_held_text(&reader).await;
            assert!(
                Arc::ptr_eq(&indexed, &reader.project_folder_checkout().unwrap()),
                "the replacement owner has the same index settings"
            );
        }
    }
    assert!(!reader.has_meaning_opener());
    assert!(reader.project_folder_agent_ids().is_empty());
    assert!(reader.project_folder_checkout().is_none());
    let released = crate::commands::grep::handle_grep(
        &req(
            "grep",
            json!({
                "pattern": "held_folder_witness", "path": side.as_path(),
            }),
        ),
        &caller,
    );
    assert_eq!(released.data["index_status"], "Fallback", "{released:?}");
    let after_idle = Instant::now() + IDLE_ROOT_TTL + Duration::from_secs(1);
    while !live[&side].idle_artifacts_evicted {
        assert!(
            Instant::now() < deadline,
            "idle artifacts were not released"
        );
        let _ = reap_idle_roots(
            after_idle,
            &mut live,
            &pending,
            &primary_channels,
            &executor,
            &metrics,
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// An approval is bound to one checkout. A record whose identity says the
/// checkout at that path was replaced (or retired, or cannot be verified) and
/// that carries no file identity must not make the folder a held index root.
#[test]
fn approved_record_whose_checkout_was_replaced_is_not_held() {
    let tmp = tempfile::tempdir().unwrap();
    let folder = tmp.path().join("replaced-checkout");
    std::fs::create_dir(&folder).unwrap();
    let folder = ProjectRootId::from_path(&folder).unwrap().into_path_buf();
    let mut stale = record(&folder, "approved");
    stale["identity"] = json!("replaced");
    let reply = catalog(&[&*folder], &[stale], 1);
    assert!(
        approved_paths(&reply, "project-one", None, None)
            .0
            .is_empty(),
        "an approval for a replaced checkout was treated as current"
    );
}

/// Two approved folders, one inside the other, both outside the chat's own
/// folder. Holding both indexes the inner folder twice, and a query for a file
/// in the inner folder is answered from the inner index alone, so callers in
/// the rest of the outer folder drop out of `aft_callgraph` answers.
#[tokio::test]
async fn approved_folder_inside_another_held_folder_is_not_held_twice() {
    let tmp = tempfile::tempdir().unwrap();
    let create = |name: &str| {
        let path = tmp.path().join(name);
        std::fs::create_dir_all(&path).unwrap();
        ProjectRootId::from_path(&path).unwrap()
    };
    let primary = create("origin");
    let outer = create("side");
    let inner = create("side/packages/ui");
    let Change::Replace(Some(snapshot)) = refresh(
        "project-one",
        None,
        std::future::ready(Ok(resolution(primary.as_path(), 1, "fixture"))),
        std::future::ready(Ok(catalog(
            &[outer.as_path(), inner.as_path()],
            &[
                record(outer.as_path(), "approved"),
                record(inner.as_path(), "approved"),
            ],
            1,
        ))),
    )
    .await
    else {
        panic!("the fake registry must resolve the chat's project")
    };
    let channel = route_key(7, 1);
    let mut identity = test_support::route_identity(&primary, "first");
    let mut stamp = ScopeStamp::new(
        subc_protocol::Principal::Direct,
        "first",
        1,
        ScopeKind::Head,
    );
    stamp.project_id = Some("project-one".into());
    Arc::get_mut(&mut identity.0).unwrap().scope = Some(stamp);
    let routes = HashMap::from([(channel, identity)]);
    let mut projects = Projects::default();
    projects.projects.insert(
        "project-one".into(),
        Project {
            snapshot: Some(snapshot),
            routes: HashSet::from([channel]),
            next_check: Some(Instant::now() + CHECK_INTERVAL),
            ..Default::default()
        },
    );
    let holds = projects.observe(&routes, &HashMap::new(), Path::new("no-live-registry"));
    assert!(
        holds.contains_key(&outer),
        "control: the outer folder is held"
    );
    assert!(
        !holds.contains_key(&inner),
        "the folder inside a held folder was held as a second index"
    );
}

/// A chat whose read rules refuse a file in a project folder must not get an
/// index answer for that folder. The held path falls back to the plain scan;
/// the published-only lookup must not answer from the publication the hold
/// built, neither for another session nor after the hold is released.
#[tokio::test]
async fn denied_chat_gets_no_index_answer_from_a_held_folder_publication() {
    crate::subc::lower_hooks::register();
    let tmp = tempfile::tempdir().unwrap();
    let create = |name| {
        let path = tmp.path().join(name);
        std::fs::create_dir_all(path.join("src")).unwrap();
        ProjectRootId::from_path(&path).unwrap()
    };
    let primary = create("origin");
    let side = create("side");
    let storage = tmp.path().join("storage");
    assert!(std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(side.as_path())
        .status()
        .unwrap()
        .success());
    std::fs::write(
        side.as_path().join("src/lib.rs"),
        "pub fn held_folder_witness() {}\n",
    )
    .unwrap();
    let blocked = side.as_path().join("src/blocked.rs");
    std::fs::write(&blocked, "pub fn denied_witness_token() {}\n").unwrap();
    // Seed a publication explicitly so the read-fence test does not depend on
    // background indexing finishing under the runner's timing.
    crate::data_layer::surfaces::index_root(
        side.as_path(),
        &storage,
        crate::data_layer::checkout::Planes {
            text: true,
            callgraph: false,
        },
    )
    .unwrap();
    let user_config = tmp.path().join("aft.jsonc");
    std::fs::write(
        &user_config,
        r#"{"indexes":{"trigram":true,"callgraph":false,"semantic":false}}"#,
    )
    .unwrap();

    let app = crate::test_app();
    let executor = Arc::new(Executor::new());
    let standing = Arc::new(standing::StandingActor::new(app.clone(), executor.clone()));
    let (lossy_tx, _lossy) = mpsc::channel(8);
    let (reliable_tx, _reliable) = push::ReliableIngress::channel(Arc::default());
    let senders = PushSenders {
        lossy_tx,
        reliable_tx,
        lossy_overflow: Arc::default(),
        lossy_seq: Arc::default(),
    };
    let runtime = || Runtime {
        app: &app,
        executor: &executor,
        standing: &standing,
        push: &senders,
        storage: &storage,
        user_config: Some(&user_config),
        settings: None,
        dispatch: |req, ctx| crate::commands::configure::handle_configure(&req, ctx),
    };
    let channel = route_key(7, 1);
    let mut identity = test_support::route_identity(&primary, "first");
    let mut stamp = ScopeStamp::new(
        subc_protocol::Principal::Direct,
        "first",
        1,
        ScopeKind::Head,
    );
    stamp.project_id = Some("project-one".into());
    Arc::get_mut(&mut identity.0).unwrap().scope = Some(stamp);
    let mut routes = HashMap::from([(channel, identity)]);
    let mut primary_channels =
        RootChannels::from(HashMap::from([(primary.clone(), HashSet::from([channel]))]));
    let pending = HashMap::new();
    let mut live = HashMap::new();
    let mut projects = Projects::default();
    let Change::Replace(Some(snapshot)) = refresh(
        "project-one",
        None,
        std::future::ready(Ok(resolution(primary.as_path(), 1, "fixture"))),
        std::future::ready(Ok(catalog(
            &[side.as_path()],
            &[record(side.as_path(), "approved")],
            1,
        ))),
    )
    .await
    else {
        panic!("the fake registry must resolve the chat's project")
    };
    projects.projects.insert(
        "project-one".into(),
        Project {
            snapshot: Some(snapshot),
            routes: HashSet::from([channel]),
            next_check: Some(Instant::now() + CHECK_INTERVAL),
            ..Default::default()
        },
    );
    let holds = projects.observe(&routes, &HashMap::new(), Path::new("no-live-registry"));
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        projects.reconcile(
            runtime(),
            holds.clone(),
            &routes,
            &mut live,
            &mut primary_channels,
            &pending,
        );
        if live[&side].project_bind.is_none() {
            break;
        }
        assert!(Instant::now() < deadline, "configure did not finish");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let reader = executor.actor_context(&side).unwrap();
    wait_for_held_text(&reader).await;

    let caller = AppContext::from_app(
        Arc::clone(&app),
        Config {
            project_root: Some(primary.as_path().to_path_buf()),
            storage_dir: Some(storage.clone()),
            ..Default::default()
        },
    );
    caller.set_canonical_cache_root(primary.as_path().to_path_buf());
    // The chat may read the folder, but its rules refuse one file in it.
    caller.update_config(|config| config.sandbox.read_deny.push(blocked.clone()));
    let _approval =
        crate::access_policy::ask_route_guard(Some(crate::access_policy::AskRoute::Consent {
            once: vec![crate::access_policy::AccessGrant {
                path: side.as_path().to_path_buf(),
                kind: crate::access_policy::GrantKind::Subtree,
                operation: crate::access_policy::AccessOperation::Read,
            }],
            launch: None,
        }));
    let search = |session: &str| {
        crate::commands::semantic_search::handle_semantic_search(
            &RawRequest {
                id: format!("review-{session}"),
                command: "semantic_search".into(),
                session_id: Some(session.into()),
                lsp_hints: None,
                params: json!({"pattern": "denied_witness_token", "path": side.as_path()}),
            },
            &caller,
        )
    };
    // Whether the answer came from an index rather than the plain scan.
    let indexed = |response: &Response| response.data["unindexed_scan"].is_null();

    let holder = search("first");
    assert!(
        !response_failed(&holder) && !indexed(&holder),
        "control: the holding chat takes the plain scan: {holder:?}"
    );
    // Same folder, same rules, a session that holds nothing.
    let other = search("other-session");
    // The holding chat after its hold is released.
    routes.remove(&channel);
    remove_route_hold(
        channel,
        &mut live,
        &mut primary_channels,
        &pending,
        &executor,
    );
    assert!(reader.project_folder_checkout().is_none());
    let released = search("first");
    assert!(
        !indexed(&other) && !indexed(&released),
        "the publication the hold built answered a chat the read fence refuses: \
         other session indexed={}, after release indexed={};\n\
         other session: {other:?}\nafter release: {released:?}",
        indexed(&other),
        indexed(&released)
    );
}

/// The plain scan that a refused chat falls back to must itself leave out the
/// file the chat's rules refuse. No hold is involved: this is the fallback the
/// read fence relies on.
#[test]
fn plain_scan_of_another_folder_leaves_out_a_refused_file() {
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    let side = tmp.path().join("side");
    std::fs::create_dir_all(&origin).unwrap();
    std::fs::create_dir_all(side.join("src")).unwrap();
    let origin = ProjectRootId::from_path(&origin).unwrap().into_path_buf();
    let side = ProjectRootId::from_path(&side).unwrap().into_path_buf();
    assert!(std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&side)
        .status()
        .unwrap()
        .success());
    let blocked = side.join("src/blocked.rs");
    std::fs::write(&blocked, "pub fn denied_witness_token() {}\n").unwrap();
    std::fs::write(
        side.join("src/lib.rs"),
        "pub fn denied_witness_token() { /* readable */ }\n",
    )
    .unwrap();
    let caller = AppContext::from_app(
        crate::test_app(),
        Config {
            project_root: Some(origin.clone()),
            storage_dir: Some(tmp.path().join("storage")),
            ..Default::default()
        },
    );
    caller.set_canonical_cache_root(origin.clone());
    caller.update_config(|config| config.sandbox.read_deny.push(blocked.clone()));
    let _approval =
        crate::access_policy::ask_route_guard(Some(crate::access_policy::AskRoute::Consent {
            once: vec![crate::access_policy::AccessGrant {
                path: side.clone(),
                kind: crate::access_policy::GrantKind::Subtree,
                operation: crate::access_policy::AccessOperation::Read,
            }],
            launch: None,
        }));
    let response = crate::commands::semantic_search::handle_semantic_search(
        &RawRequest {
            id: "review-plain-scan".into(),
            command: "semantic_search".into(),
            session_id: Some("first".into()),
            lsp_hints: None,
            params: json!({"pattern": "denied_witness_token", "path": side}),
        },
        &caller,
    );
    assert!(
        caller
            .validate_read_path("review-plain-scan", "first", &blocked)
            .is_err(),
        "control: the chat's rules refuse the file"
    );
    assert!(
        response.success
            && !response
                .data
                .to_string()
                .contains("denied_witness_token() {}"),
        "the plain scan returned a refused file's contents: {response:?}"
    );
    // The walk leaves the refused file out before the scan would read it, and
    // the reply says so.
    assert_eq!(response.data["skipped_denied"], 1, "{response:?}");
    assert!(
        response.data.to_string().contains("/* readable */"),
        "{response:?}"
    );

    let response = crate::commands::semantic_search::handle_semantic_search(
        &RawRequest {
            id: "external-identifier-sweep".into(),
            command: "semantic_search".into(),
            session_id: Some("first".into()),
            lsp_hints: None,
            params: json!({"query": "denied_witness_token", "path": side}),
        },
        &caller,
    );
    assert!(
        response.success
            && !response
                .data
                .to_string()
                .contains("denied_witness_token() {}")
            && response.data.to_string().contains("/* readable */"),
        "{response:?}"
    );
}

fn response_failed(response: &Response) -> bool {
    !response.success
}
