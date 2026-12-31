use super::*;
use subc_protocol::scope::{ScopeKind, ScopeStamp};

fn stamp() -> ScopeStamp {
    ScopeStamp::new(Principal::Direct, "session-scope", 4, ScopeKind::Head)
}

fn canonical_root(path: &Path) -> PathBuf {
    ProjectRootId::from_path(path).unwrap().into_path_buf()
}

// Exercise admission and completion, not a second implementation of root selection.
fn bind(scope: Option<ScopeStamp>, expected_project_root: &Path) -> Vec<u8> {
    bind_observed_with_scope_setup(scope, expected_project_root, None, |_, _| {})
}

pub(super) struct ScopeSetup<'a> {
    pub harness: &'a str,
    pub principal: Principal,
    pub seed: &'a dyn Fn(&RouteIdentity, &AppContext),
}

pub(super) fn bind_observed_with_scope_setup(
    scope: Option<ScopeStamp>,
    expected_project_root: &Path,
    setup: Option<ScopeSetup<'_>>,
    after_ack: impl FnOnce(&RouteIdentity, &AppContext),
) -> Vec<u8> {
    // The bind resolves its storage root through the process environment,
    // where AFT_STORAGE_DIR overrides the configured root. A test that sets
    // it holds this lock; binding meanwhile would open that test's storage
    // (and wait on its live databases) before acknowledging.
    let _env = crate::test_env::process_env_lock();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let app = crate::test_app();
        let storage = tempfile::tempdir().unwrap();
        let executor = Arc::new(Executor::new());
        let metrics = Arc::new(DispatchPathMetrics::new());
        let (writer_tx, mut writer_rx) = mpsc::channel(8);
        let (completion_tx, mut completion_rx) = mpsc::channel(8);
        let a0 = A0Egress::new(writer_tx.clone(), completion_tx.clone());
        let (lossy_tx, _lossy_rx) = mpsc::channel(8);
        let (reliable_tx, _reliable_rx) = push::ReliableIngress::channel(Arc::default());
        let senders = PushSenders {
            lossy_tx,
            reliable_tx,
            lossy_overflow: Arc::new(push::LossyOverflow::default()),
            lossy_seq: Arc::new(AtomicU64::new(0)),
        };
        let harness = setup.as_ref().map_or("runner", |setup| setup.harness);
        let principal = Some(
            setup
                .as_ref()
                .map_or(Principal::Direct, |setup| setup.principal.clone()),
        );
        let request = serde_json::to_vec(&ModuleControlRequest::RouteBind {
            route_channel: 7,
            epoch: 1,
            target: RouteTarget::ToolProvider {
                module_id: "aft".into(),
            },
            identity: subc_protocol::BindIdentity::new(harness, "folder-session"),
            principal: principal.clone(),
            consumer_capabilities: None,
            admission_facts: Default::default(),
            scope: scope.clone(),
            role_versions: None,
            call_mode: None,
        })
        .unwrap();
        let frame = Frame::build(FrameType::Request, control_flags(), 0, 0, 91, request).unwrap();
        let mut pending = HashMap::new();
        let mut installed = HashMap::new();
        let mut routes = HashMap::new();
        let mut root_channels = RootChannels::default();
        handle_control_request(
            &writer_tx,
            &writer_tx,
            &a0,
            None,
            &frame,
            &app,
            &executor,
            &Arc::new(standing::StandingActor::new(app.clone(), executor.clone())),
            &mut HashMap::new(),
            &mut pending,
            &mut installed,
            &mut routes,
            &mut HashMap::new(),
            &mut root_channels,
            &mut HashMap::new(),
            &mut HashMap::new(),
            &mut HashMap::new(),
            &mut HashMap::new(),
            &mut HashMap::new(),
            &Arc::new(StdMutex::new(HashMap::new())),
            &mut PendingSubcResponses::default(),
            &mut RetryBuffer::new(),
            &mut PushBuffer::default(),
            &mut SessionIdentities::default(),
            &Arc::new(Notify::new()),
            &completion_tx,
            &metrics,
            None,
            &HealthRollupCache::new(),
            &senders,
            |request, ctx| {
                let configured = crate::commands::configure::handle_configure(&request, ctx);
                if !configured.success {
                    return configured;
                }
                Response::success(request.id, request.params)
            },
            // Exercise config loading in the selected project, but keep
            // rootless fixture files in temporary storage rather than /.
            Some(&test_support::bind_config_without_indexes(
                if expected_project_root.as_os_str() == "/" {
                    storage.path()
                } else {
                    expected_project_root
                },
            )),
            None,
            usize::MAX,
            None,
            storage.path(),
        )
        .await
        .unwrap();
        if expected_project_root.as_os_str() == "/" {
            // No actor means no configured context or index can own /.
            assert_eq!(executor.actor_count(), 0);
            assert!(executor.actor_entries().is_empty());
            assert_eq!(app.watcher_count(), 0);
            assert!(completion_rx.try_recv().is_err());
            let ack = writer_rx.recv().await.expect("project-free bind ACK");
            assert_eq!(ack.header.ty, FrameType::Response);
            assert_eq!((ack.header.channel, ack.header.corr), (0, 91));
            return ack.body.clone();
        }
        let completion = tokio::time::timeout(Duration::from_secs(30), completion_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let expected_root = ProjectRootId::from_path(expected_project_root).unwrap();
        let ControlCompletion::ConfigureReady(completion) = completion else {
            panic!("configure completion expected");
        };
        assert!(completion.configure_response.success);
        assert_eq!(completion.bind_root_id, expected_root);
        assert_eq!(completion.identity.root, expected_root);
        assert_eq!(completion.identity.project_root, expected_project_root);
        assert_eq!(completion.identity.scope, scope);
        assert_eq!(
            completion.identity.trust,
            trust_for_bind(harness, &principal)
        );
        match &completion.identity.spawn_principal {
            AuthenticatedPrincipal::RouteBind {
                project_root,
                session_id,
                ..
            } => {
                assert_eq!(project_root, expected_project_root);
                assert_eq!(session_id, "folder-session");
            }
            other => panic!("unexpected spawn principal: {other:?}"),
        }
        assert_eq!(
            completion.configure_response.data["project_root"],
            expected_project_root.to_string_lossy().as_ref()
        );
        assert_eq!(executor.actor_count(), 1);
        assert_eq!(executor.actor_entries()[0].0, expected_root);
        if let Some(setup) = &setup {
            let ctx = executor.actor_context(&expected_root).unwrap();
            (setup.seed)(&completion.identity, &ctx);
        }
        handle_route_bind_completion(
            &writer_tx,
            completion,
            false,
            &a0,
            &mut routes,
            &mut root_channels,
            &mut SessionIdentities::default(),
            &mut PushBuffer::default(),
            &mut HashMap::new(),
            &mut pending,
            &mut installed,
            &executor,
            &Arc::new(Notify::new()),
            &metrics,
            None,
            &Arc::default(),
        )
        .await
        .unwrap();
        assert!(routes.is_empty(), "route must wait for ACK write");
        let mut ack = writer_rx.recv().await.expect("successful bind reply");
        assert!(ack.begin_ack_write());
        ack.finish_ack_write(true);
        let ControlCompletion::AckWritten(completion) = completion_rx.recv().await.unwrap() else {
            panic!("written ACK expected");
        };
        handle_route_bind_completion(
            &writer_tx,
            completion,
            true,
            &a0,
            &mut routes,
            &mut root_channels,
            &mut SessionIdentities::default(),
            &mut PushBuffer::default(),
            &mut HashMap::new(),
            &mut pending,
            &mut installed,
            &executor,
            &Arc::new(Notify::new()),
            &metrics,
            None,
            &Arc::default(),
        )
        .await
        .unwrap();
        assert_eq!(routes[&route_key(7, 1)].root, expected_root);
        assert_eq!(ack.header.ty, FrameType::Response);
        assert_eq!(
            (ack.header.channel, ack.header.epoch, ack.header.corr),
            (0, 0, 91)
        );
        let identity = &routes[&route_key(7, 1)];
        let ctx = executor.actor_context(&identity.root).unwrap();
        if setup.is_some() {
            // The mutating lane runs this after any scope registration queued by the bind.
            let barrier = executor.submit_async(
                identity.root.clone(),
                Lane::Mutating,
                "observe-scope-bind".into(),
                Box::new(|_| Response::success("observe-scope-bind", json!({}))),
            );
            assert!(
                tokio::time::timeout(Duration::from_secs(30), barrier)
                    .await
                    .unwrap()
                    .unwrap()
                    .success
            );
        }
        after_ack(identity, &ctx);
        ack.body.clone()
    })
}

#[test]
fn scope_workdir_stamp_selects_project_config() {
    let dir = tempfile::tempdir().unwrap();
    let root = canonical_root(dir.path());
    let project = root.join("stamped-project");
    let bind_folder = root.join("bind-folder");
    for (folder, tool) in [(&project, "aft_search"), (&bind_folder, "aft_zoom")] {
        let config_dir = folder.join(".cortexkit");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(
            config_dir.join("aft.jsonc"),
            json!({"harnesses": {"opencode": {"disabled_tools": [tool]}}}).to_string(),
        )
        .unwrap();
    }
    bind_observed_with_scope_setup(
        Some(stamp().with_workdir(Some(project.to_string_lossy().into_owned()))),
        &project,
        Some(ScopeSetup {
            harness: "opencode",
            principal: Principal::Reserved {
                module_id: "thalamus-harness".into(),
            },
            seed: &|_, _| {},
        }),
        |identity, _| {
            assert!(identity
                .disabled_tools
                .iter()
                .any(|tool| tool == "aft_search"));
            assert!(!identity
                .disabled_tools
                .iter()
                .any(|tool| tool == "aft_zoom"));
        },
    );
}

#[test]
fn scope_workdir_stamp_recovers_legacy_catalog_state_for_same_path() {
    use crate::exec_remote::persistence::{self as remote_exec, PolicyKey};
    use crate::exec_remote::FrozenParams;

    let dir = tempfile::tempdir().unwrap();
    let root = canonical_root(dir.path());
    let project = root.join("legacy-project");
    std::fs::create_dir(&project).unwrap();
    let db_path = root.join("aft.db");
    // Seed the literal path key written before scope workdirs selected projects.
    // The daemon's project id deliberately differs and must not become the key.
    let legacy_key = PolicyKey {
        project_root: project.display().to_string(),
        harness: "runner".into(),
        session: "folder-session".into(),
        principal: "direct".into(),
        owner: serde_json::to_string(&Principal::Direct).unwrap(),
        scope_ref: "session-scope".into(),
        epoch: 4,
        preset: "worker".into(),
    };
    let policy = FrozenParams {
        siblings: vec!["saved-sibling".into()],
        host: Some("saved-host".into()),
        ..Default::default()
    };
    let conn = crate::db::open(&db_path).unwrap();
    remote_exec::freeze(&conn, &legacy_key, &policy, 1, || {}).unwrap();
    drop(conn);

    let scope = ScopeStamp::new(Principal::Direct, "session-scope", 4, ScopeKind::Worker)
        .with_workdir(Some(project.to_string_lossy().into_owned()))
        .with_project_id(Some("daemon-project-id-not-a-path".into()));
    bind_observed_with_scope_setup(Some(scope), &project, None, |identity, ctx| {
        ctx.set_db(Arc::new(crate::db::DbMutex::new(
            crate::db::open(&db_path).unwrap(),
        )));
        let key = remote_policy::key(identity, Some("worker")).unwrap();
        let db = ctx.db().unwrap();
        let conn = db.lock().unwrap();
        let recovered = remote_exec::lookup(&conn, &key, 2)
            .unwrap()
            .expect("stamped route must find the legacy root-keyed catalog row");
        assert_eq!(recovered.host.as_deref(), Some("saved-host"));
        assert_eq!(recovered.siblings, ["saved-sibling"]);
    });
}

#[test]
fn scope_workdir_bind_reply_is_byte_for_byte_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let root = canonical_root(dir.path());
    let other = root.join("other");
    std::fs::create_dir(&other).unwrap();
    for (scope, expected) in [
        (None, Path::new("/")),
        (Some(stamp()), Path::new("/")),
        (
            Some(stamp().with_workdir(Some(root.to_string_lossy().into_owned()))),
            &root,
        ),
        (
            Some(
                stamp()
                    .with_workdir(Some(other.to_string_lossy().into_owned()))
                    .with_project_id(Some("project-other".into())),
            ),
            &other,
        ),
    ] {
        let reply = bind(scope, expected);
        assert_eq!(reply, br#"{"op":"route.bind"}"#);
    }
}

#[test]
fn scope_workdir_slash_bind_creates_no_project_actor_index_or_watcher() {
    let reply = bind(Some(stamp().with_workdir(Some("/".into()))), Path::new("/"));
    assert_eq!(reply, br#"{"op":"route.bind"}"#);
}

#[cfg(unix)]
#[test]
fn scope_workdir_alias_of_slash_is_not_a_project() {
    assert_eq!(resolve_project_folder(Some(Path::new("/."))).unwrap(), None);
}

#[test]
fn scope_workdir_project_required_sentence_and_detail_are_pinned() {
    let (errors, lines) = crate::logging::capture_log_lines(|| {
        vec![
            project_folder_refusal(PROJECT_REQUIRED_CODE, None, route_key(7, 1), 20),
            project_folder_refusal(PROJECT_REQUIRED_CODE, Some("/"), route_key(7, 1), 21),
            project_folder_refusal("invalid_workdir", Some("."), route_key(7, 1), 22),
        ]
    });
    for error in &errors {
        assert_eq!(
            error.message.as_bytes(),
            b"This connection has no project folder, so AFT cannot run project tools on it."
        );
        assert_eq!(
            error.detail.as_ref().unwrap()["requirement"],
            "absolute_non_root_project_directory"
        );
    }
    assert_eq!(errors[0].code, "project_required");
    assert_eq!(
        errors[0].detail.as_ref().unwrap()["cause"],
        "project_folder_missing"
    );
    assert_eq!(errors[0].detail.as_ref().unwrap()["source"], "none");
    assert!(errors[0].detail.as_ref().unwrap()["folder"].is_null());
    assert_eq!(errors[1].code, "project_required");
    assert_eq!(
        errors[1].detail.as_ref().unwrap()["cause"],
        "filesystem_root"
    );
    assert_eq!(
        errors[1].detail.as_ref().unwrap()["source"],
        "scope_workdir"
    );
    assert_eq!(errors[1].detail.as_ref().unwrap()["folder"], "/");
    assert_eq!(errors[2].code, "invalid_workdir");
    assert_eq!(
        errors[2].detail.as_ref().unwrap()["cause"],
        "invalid_workdir"
    );
    assert_eq!(
        errors[2].detail.as_ref().unwrap()["source"],
        "scope_workdir"
    );
    assert_eq!(errors[2].detail.as_ref().unwrap()["folder"], ".");
    let warnings: Vec<_> = lines
        .iter()
        .filter(|line| line.contains("subc project folder refused:"))
        .collect();
    assert_eq!(warnings.len(), 3, "{lines:?}");
    for (line, cause) in warnings.iter().zip([
        "project_folder_missing",
        "filesystem_root",
        "invalid_workdir",
    ]) {
        assert!(line.starts_with("WARN "), "{line}");
        assert!(line.contains("detail=") && line.contains(cause), "{line}");
    }
}
