use super::*;
use subc_protocol::scope::{ScopeAttributes, ScopeKind, ScopeStamp};

const RETIREMENT_MESSAGE: &str = "This version of AFT works with CortexKit's own plugin. Update it with \"ck setup --with aft\"; AFT's old plugin needs AFT 0.x.";

fn chat_scope(personal: bool) -> ScopeStamp {
    ScopeStamp::new(
        Principal::Reserved {
            module_id: "thalamus-harness".into(),
        },
        "chat",
        1,
        ScopeKind::Head,
    )
    .with_attributes(ScopeAttributes::new().with_personal(personal))
}

#[tokio::test]
async fn old_plugin_binds_fail_before_project_configuration() {
    let (_dir, root) = test_support::test_root("legacy-plugin-bind");
    for broken_config in [false, true] {
        if broken_config {
            let settings = root.as_path().join(".cortexkit");
            std::fs::create_dir_all(&settings).unwrap();
            std::fs::write(settings.join("aft.jsonc"), "{ broken").unwrap();
        }
        for harness in ["opencode", "opencode2", "pi", "omp"] {
            for principal in [Some(Principal::Direct), Some(Principal::Unverified), None] {
                assert_bind_refused(
                    &root,
                    harness,
                    principal,
                    None,
                    "plugin_retired",
                    RETIREMENT_MESSAGE,
                )
                .await;
            }
        }
        assert_bind_refused(
            &root,
            "opencode2",
            Some(Principal::Direct),
            Some(chat_scope(false)),
            "plugin_retired",
            RETIREMENT_MESSAGE,
        )
        .await;
    }
}

#[tokio::test]
async fn stamped_chat_without_ask_capability_keeps_its_bind_refusal() {
    let (_dir, root) = test_support::test_root("personal-bind-without-ask");
    assert_bind_refused(
        &root,
        "opencode2",
        Some(Principal::Direct),
        Some(chat_scope(true)),
        "invalid_request",
        "a person's own chat needs a head or worker scope and a caller that can ask the person",
    )
    .await;
}

async fn assert_bind_refused(
    root: &ProjectRootId,
    harness: &str,
    principal: Option<Principal>,
    scope: Option<ScopeStamp>,
    code: &str,
    message: &str,
) {
    let mut bind = json!({
        "op": "route.bind",
        "route_channel": 7,
        "epoch": 1,
        "target": {"kind": "tool_provider", "module_id": "aft"},
        "identity": {"harness": harness, "session": "chat"}
    });
    if let Some(principal) = principal {
        bind["principal"] = json!(principal);
    }
    if let Some(scope) = scope {
        bind["scope"] = json!(scope);
    }
    crate::subc::stamp_bind_workdir_for_test(&mut bind, root.as_path());
    let frame = Frame::build(
        FrameType::Request,
        control_flags(),
        0,
        0,
        891,
        serde_json::to_vec(&bind).unwrap(),
    )
    .unwrap();

    let app = crate::test_app();
    let executor = Arc::new(Executor::new());
    let (writer, mut frames) = mpsc::channel(8);
    let (completed, mut completions) = mpsc::channel(8);
    let a0 = A0Egress::new(writer.clone(), completed.clone());
    let (lossy_tx, _lossy) = mpsc::channel(8);
    let (reliable_tx, _reliable) = push::ReliableIngress::channel(Arc::default());
    let senders = PushSenders {
        lossy_tx,
        reliable_tx,
        lossy_overflow: Arc::default(),
        lossy_seq: Arc::new(AtomicU64::new(0)),
    };
    let storage = tempfile::tempdir().unwrap();
    let mut live = HashMap::new();
    let mut pending = HashMap::new();
    let mut installed = HashMap::new();
    let mut routes = HashMap::new();
    handle_control_request(
        &writer,
        &writer,
        &a0,
        None,
        &frame,
        &app,
        &executor,
        &Arc::new(standing::StandingActor::new(app.clone(), executor.clone())),
        &mut live,
        &mut pending,
        &mut installed,
        &mut routes,
        &mut HashMap::new(),
        &mut RootChannels::default(),
        &mut HashMap::new(),
        &mut HashMap::new(),
        &mut HashMap::new(),
        &mut HashMap::new(),
        &mut HashMap::new(),
        &Arc::new(StdMutex::new(HashMap::new())),
        &mut PendingSubcResponses::default(),
        &mut HashMap::new(),
        &mut PushBuffer::default(),
        &mut SessionIdentities::default(),
        &Arc::new(Notify::new()),
        &completed,
        &Arc::new(DispatchPathMetrics::new()),
        None,
        &HealthRollupCache::new(),
        &senders,
        |_, _| panic!("a refused bind must not run configure"),
        None,
        None,
        usize::MAX,
        None,
        storage.path(),
    )
    .await
    .unwrap();

    let terminal = frames
        .try_recv()
        .unwrap_or_else(|_| panic!("no refusal for {bind}"));
    assert_eq!(terminal.header.ty, FrameType::Error, "{bind}");
    assert_eq!(terminal.header.corr, frame.header.corr, "{bind}");
    let error: Value = serde_json::from_slice(&terminal.body).unwrap();
    assert_eq!(error["code"], code, "{bind}: {error}");
    assert_eq!(error["message"], message, "{bind}: {error}");
    assert!(frames.try_recv().is_err(), "extra reply for {bind}");
    assert!(completions.try_recv().is_err(), "work started for {bind}");
    assert!(a0.publication(route_key(7, 1)).is_none());
    assert!(live.is_empty() && pending.is_empty() && installed.is_empty() && routes.is_empty());
    assert!(executor.actor_context(root).is_none());
    assert!(std::fs::read_dir(storage.path()).unwrap().next().is_none());
}
