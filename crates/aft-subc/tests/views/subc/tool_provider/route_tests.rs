mod carrier_samples;
#[path = "route_tests/operation_admission.rs"]
mod operation_admission;
mod thalamus_fork_samples;

use super::super::*;
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
static ACTIONS: AtomicUsize = AtomicUsize::new(0);
/// Dispatches whose request carried the delegated-worker caller role.
static WORKER_ACTIONS: AtomicUsize = AtomicUsize::new(0);
/// The last dispatched request's command, session and parameters.
static LAST_DISPATCH: std::sync::Mutex<Option<Value>> = std::sync::Mutex::new(None);
static EXCHANGE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test]
async fn tool_views_answers_current_versioned_bash_and_file_tool_pins() {
    use cortexkit_role_tool_provider::views::{ViewManifest, ViewsReply, ViewsRequest};

    let tools: Vec<_> = tools_for_session(CatalogPreset::Head, &[], false, true, false)
        .into_iter()
        .filter(|tool| matches!(tool.name.as_str(), "bash" | "edit" | "write" | "patch"))
        .collect();
    assert_eq!(tools.len(), 4);
    let pins: Vec<_> = tools
        .iter()
        .map(|tool| tool.schema_pin().encode().unwrap())
        .collect();
    let frame = exchange(
        json!({"op":"tool.views","pins":pins}),
        RouteRole::ToolProviderV1,
        "versioned-views",
        vec![],
    )
    .await;
    assert_eq!(frame.header.ty, FrameType::Response);
    let answer: Value = serde_json::from_slice(&frame.body).unwrap();
    let reply: ViewsReply = serde_json::from_value(answer.clone()).unwrap();
    reply
        .validate_for(&ViewsRequest::new(pins.clone()))
        .unwrap();
    for (tool, pin) in tools.iter().zip(pins) {
        assert!(pin.starts_with("tp2:"));
        let manifest: ViewManifest = serde_json::from_value(answer["views"][&pin].clone()).unwrap();
        assert!(manifest.check_pin(&pin).unwrap());
        let legacy_pin = SchemaPin::new(&tool.name, &tool.schema_digest, tool.semantics)
            .encode()
            .unwrap();
        let legacy_view = super::super::tool_views::view(&legacy_pin).unwrap();
        assert_eq!(manifest.record_schema, legacy_view.record_schema);
        assert_eq!(manifest.template, legacy_view.template);
    }
}

#[tokio::test]
async fn catalog_tools_serves_exact_reader_names_on_the_real_handler() {
    let (_dir, root) = test_support::test_root("reader-tool-catalog");
    let root = &root;
    let fetch = |search_name: &'static str| async move {
        exchange_with_actor(
            json!({
                "op": "tool.catalog",
                "preset": "reader",
                "params": {"tools": ["read", "grep", "glob", search_name]},
                "system_text": {"preset": "reader"},
            }),
            test_support::route_identity(root, "reader-tool-catalog"),
            test_support::test_ctx(),
            &Arc::new(DispatchPathMetrics::new()),
            |_, _| panic!("catalog must not dispatch a tool call"),
        )
        .await
    };
    let reply = fetch("search").await;
    let answer: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(reply.header.ty, FrameType::Response, "{answer}");
    let names: Vec<_> = answer["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["read", "grep", "glob", "search"]);
    assert_eq!(
        answer["system_text"]["tool_names"],
        json!(["glob", "grep", "read", "search"])
    );

    let reply = fetch("aft_search").await;
    assert_eq!(reply.header.ty, FrameType::Error);
    let error: ErrorBody = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(error.code, errors::INVALID_REQUEST);
    assert_eq!(
        errors::invalid_request_field(&error),
        Some("params.tools[3]")
    );
}

#[tokio::test]
async fn tool_views_every_shipped_pin_remains_servable_on_the_real_handler() {
    let baseline: Value = serde_json::from_str(include_str!(
        "../../../../../aft/tests/fixtures/tool_views/shipped-v1.json"
    ))
    .unwrap();
    let pins: Vec<_> = baseline.as_object().unwrap().keys().cloned().collect();
    let frame = exchange(
        json!({"op":"tool.views","pins":pins}),
        RouteRole::ToolProviderV1,
        "view-history",
        vec![],
    )
    .await;
    assert_eq!(frame.header.ty, FrameType::Response);
    let answer: Value = serde_json::from_slice(&frame.body).unwrap();
    assert_eq!(answer["views"].as_object().unwrap().len(), pins.len());
    for pin in pins {
        assert!(
            answer["views"][&pin].is_object(),
            "never retire served pin {pin}"
        );
        assert_eq!(
            answer["views"][&pin]["record_schema"],
            baseline[&pin]["history"][0]["record_schema"]
        );
        assert_eq!(
            answer["views"][&pin]["reads"],
            baseline[&pin]["history"][0]["reads"]
        );
    }
}

async fn exchange(
    body: Value,
    role: RouteRole,
    session: &str,
    disabled: Vec<String>,
) -> WriterFrame {
    let scope = serde_json::from_value(json!({"owner": {"kind": "direct"}, "ref": "scope", "scope_epoch": 1, "kind": "head", "owner_authorized": true})).unwrap();
    // A scoped route refuses a tool call that names no preset, so the
    // tool calls these tests send under a head scope name `head`, as a
    // runner that fetched the head catalog would. Role operations and
    // management ops carry no preset.
    let mut body = body;
    let is_tool_call = body
        .get("name")
        .and_then(Value::as_str)
        .is_some_and(|name| !recognized_operation(name));
    if is_tool_call && body.get("preset").is_none() {
        body["preset"] = json!("head");
    }
    exchange_with_scope(body, role, session, disabled, Some(scope)).await
}

async fn exchange_with_scope(
    body: Value,
    role: RouteRole,
    session: &str,
    disabled: Vec<String>,
    scope: Option<subc_protocol::scope::ScopeStamp>,
) -> WriterFrame {
    exchange_with_metrics(
        body,
        role,
        session,
        disabled,
        scope,
        &Arc::new(DispatchPathMetrics::new()),
    )
    .await
}

async fn exchange_with_metrics(
    body: Value,
    role: RouteRole,
    session: &str,
    disabled: Vec<String>,
    scope: Option<subc_protocol::scope::ScopeStamp>,
    metrics: &Arc<DispatchPathMetrics>,
) -> WriterFrame {
    let (_dir, root) = test_support::test_root("tool-provider-admission");
    let ctx = test_support::test_ctx();
    ctx.mark_database_runtime_initializing_for_test();
    let identity = RouteIdentity::new(Arc::new(RouteIdentityData {
        output_scope: Default::default(),
        root: root.clone(),
        project_root: root.as_path().into(),
        harness: "runner".into(),
        session: session.into(),
        role,
        trust: BindTrust::FirstParty,
        spawn_principal: AuthenticatedPrincipal::FirstParty,
        consumer_elicitation_capable: false,
        held_reply: false,
        held_update: false,
        call_keepalive: false,
        call_yield: false,
        held_release: false,
        tool_result_body: false,
        disabled_tools: Arc::new(disabled),
        scope,
        run_scope: std::sync::OnceLock::new(),
        call_mode: subc_protocol::call_mode::CallMode::Classic,
        made_tool_call: AtomicBool::new(false),
        run_owner: None,
    }));
    exchange_with_actor(body, identity, ctx, metrics, |request, _| {
        ACTIONS.fetch_add(1, Ordering::SeqCst);
        if request.worker_session() {
            WORKER_ACTIONS.fetch_add(1, Ordering::SeqCst);
        }
        *LAST_DISPATCH.lock().unwrap() = Some(json!({
            "command": request.command,
            "session_id": request.session_id,
            "params": request.params,
        }));
        Response::success(request.id, json!({}))
    })
    .await
}

async fn exchange_with_actor(
    body: Value,
    identity: RouteIdentity,
    ctx: Arc<AppContext>,
    metrics: &Arc<DispatchPathMetrics>,
    dispatch: DispatchFn,
) -> WriterFrame {
    let frame = Frame::build(
        FrameType::Request,
        control_flags(),
        41,
        1,
        7,
        serde_json::to_vec(&body).unwrap(),
    )
    .unwrap();
    exchange_frame_with_actor(frame, identity, ctx, metrics, dispatch).await
}

async fn exchange_frame_with_actor(
    frame: Frame,
    identity: RouteIdentity,
    ctx: Arc<AppContext>,
    metrics: &Arc<DispatchPathMetrics>,
    dispatch: DispatchFn,
) -> WriterFrame {
    let executor = Arc::new(Executor::new());
    assert!(executor.register_actor(identity.root.clone(), ctx));
    let routes = HashMap::from([(route_key(41, 1), identity)]);
    // As on the frame loop, a scoped worker's saved confinement is read
    // off the loop first when memory cannot answer for it.
    let decoded = DecodedFrame {
        parsed_body: Default::default(),
        confinement: None,
        launch_restore: None,
        codemode_policies: None,
        frame,
        phase_trace: PhaseTrace::new(Instant::now()),
    };
    let mut waits = super::super::persistence::DatabaseWaits::default();
    let decoded = match waits.read_confinement(decoded, &routes, &executor) {
        Ok(()) => waits.next().await,
        Err(decoded) => decoded,
    };
    exchange_decoded_with_actor(decoded, &routes, &executor, metrics, dispatch).await
}

pub(in crate::subc) async fn exchange_decoded_with_actor(
    decoded: DecodedFrame,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    executor: &Arc<Executor>,
    metrics: &Arc<DispatchPathMetrics>,
    dispatch: DispatchFn,
) -> WriterFrame {
    exchange_decoded_with_capabilities(
        decoded,
        routes,
        executor,
        metrics,
        dispatch,
        crate::subc::rich_ui::session::ProofCapabilities::from_manifest(
            &manifest::build_manifest(),
        ),
    )
    .await
}

pub(in crate::subc) async fn exchange_decoded_with_capabilities(
    decoded: DecodedFrame,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    executor: &Arc<Executor>,
    metrics: &Arc<DispatchPathMetrics>,
    dispatch: DispatchFn,
    proofs: crate::subc::rich_ui::session::ProofCapabilities,
) -> WriterFrame {
    let (writer, mut replies) = mpsc::channel(8);
    let (bash_tx, _bash_rx) = mpsc::channel(8);
    let (touch_tx, _touch_rx) = mpsc::channel(8);
    let (deferred_tx, mut deferred_rx) = mpsc::unbounded_channel();
    let deferred_tx = super::super::DeferredResponseSender {
        entries: deferred_tx,
        wake: crate::pending_response::DeferredResponseWake::default(),
    };
    let frame = decoded.frame;
    handle_tool_call_with_capabilities(
        &writer,
        &frame,
        None,
        decoded.confinement,
        decoded.phase_trace,
        routes,
        &HashMap::new(),
        &crate::subc::ReclaimedRoutes::default(),
        &mut HashMap::new(),
        executor,
        &Arc::default(),
        &Arc::new(PendingDeferredSetups::default()),
        &Arc::new(Notify::new()),
        &PersistentCancelSignal::new(),
        &bash_tx,
        &touch_tx,
        metrics,
        &mut HashMap::new(),
        &mut HashMap::new(),
        &mut 1,
        &mut HashMap::new(),
        &mut HashMap::new(),
        &mut HashMap::new(),
        &mut HashMap::new(),
        dispatch,
        &deferred_tx,
        false,
        1024 * 1024,
        &drain::ModuleDrainWindow::default(),
        None,
        proofs,
    )
    .await
    .unwrap();
    let mut reply = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::select! {
            reply = replies.recv() => reply.unwrap(),
            entry = deferred_rx.recv() => {
                let mut entry = entry.expect("deferred tool setup");
                let ctx = executor.actor_context(&entry.root).unwrap();
                let response = loop {
                    if let Some(response) = (entry.pending.poll)(&ctx) {
                        break response;
                    }
                    deferred_tx.wake.notified().await;
                };
                deliver_resolved_subc_response(
                    &writer, ResolvedSubcResponse { entry, response }, routes,
                    &mut HashMap::new(), executor, &Arc::default(),
                    &Arc::new(Notify::new()), metrics, 1024 * 1024,
                ).await.unwrap();
                replies.recv().await.unwrap()
            }
        }
    })
    .await
    .unwrap();
    reply.project_tool_result().unwrap();
    assert!(matches!(
        reply.header.ty,
        FrameType::Response | FrameType::Error | FrameType::StreamEnd
    ));
    assert!(
        tokio::time::timeout(Duration::from_millis(30), replies.recv())
            .await
            .is_err()
    );
    reply
}

fn occipital_identity(root: &ProjectRootId, role: RouteRole) -> RouteIdentity {
    let mut identity = test_support::route_identity(root, "session-s");
    let data = Arc::get_mut(&mut identity.0).unwrap();
    data.role = role;
    data.trust = BindTrust::Untrusted;
    data.scope = Some(stamp("worker"));
    data.spawn_principal = AuthenticatedPrincipal::RouteBind {
        trust: crate::sandbox_spawn::PrincipalTrust::Untrusted,
        route_channel: 41,
        route_epoch: 1,
        project_root: root.as_path().into(),
        harness: data.harness.clone(),
        session_id: data.session.clone(),
        principal_id: Some("reserved:occipital".into()),
    };
    identity
}

#[tokio::test]
async fn occipital_refuses_unlisted_tools_before_dispatch() {
    let _guard = EXCHANGE_LOCK.lock().await;
    ACTIONS.store(0, Ordering::SeqCst);
    let (_dir, root) = test_support::test_root("occipital-denied");
    let mut names: Vec<_> = METADATA
        .iter()
        .map(|(name, _, _)| *name)
        .filter(|name| {
            !matches!(
                *name,
                "read"
                    | "grep"
                    | "glob"
                    | "bash_status"
                    | "outline"
                    | "zoom"
                    | "search"
                    | "callgraph"
            )
        })
        .collect();
    names.extend([
        "aft_inspect",
        "aft_delete",
        "aft_move",
        "aft_import",
        "aft_safety",
        "future_tool",
        "configure",
        "grants.revoke",
        "call.withdraw",
    ]);
    for role in [RouteRole::ToolProviderV1, RouteRole::Legacy] {
        for name in &names {
            let identity = occipital_identity(&root, role);
            let reply = exchange_with_actor(
                json!({"name": name, "preset": "worker", "arguments": {}}),
                identity,
                test_support::test_ctx(),
                &Arc::new(DispatchPathMetrics::new()),
                |request, _| {
                    ACTIONS.fetch_add(1, Ordering::SeqCst);
                    Response::success(request.id, json!({}))
                },
            )
            .await;
            let body: Value = serde_json::from_slice(&reply.body).unwrap();
            assert_eq!(reply.header.ty, FrameType::Error, "{name}: {body}");
            assert_eq!(body["code"], "carrier_read_only", "{name}: {body}");
            assert_eq!(
                body["message"],
                format!(
                    "This route is read-only: {name} is not available to the rich-UI provider."
                )
            );
            assert_eq!(ACTIONS.load(Ordering::SeqCst), 0, "{name} dispatched");
        }
    }
}

#[tokio::test]
async fn occipital_allowed_reads_require_versioned_operations_on_v1() {
    let _guard = EXCHANGE_LOCK.lock().await;
    let (_dir, root) = test_support::test_root("occipital-allowed");
    for role in [RouteRole::ToolProviderV1, RouteRole::Legacy] {
        for (name, arguments, internal) in [
            ("read", json!({"path":"main.rs"}), "read"),
            ("aft_outline", json!({"target":"main.rs"}), "outline"),
            (
                "aft_zoom",
                json!({"batch":[{"target":"main.rs","symbols":"main"}]}),
                "zoom",
            ),
            ("aft_search", json!({"query":"main"}), "semantic_search"),
            ("grep", json!({"pattern":"main"}), "grep"),
            ("glob", json!({"pattern":"*.rs"}), "glob"),
            (
                "aft_callgraph",
                json!({"path":"main.rs","symbol":"main","op":"callers"}),
                "callers",
            ),
        ] {
            *LAST_DISPATCH.lock().unwrap() = None;
            let identity = occipital_identity(&root, role);
            let reply = exchange_with_actor(
                json!({"name":name,"preset":"worker","arguments":arguments}),
                identity,
                test_support::test_ctx(),
                &Arc::new(DispatchPathMetrics::new()),
                |request, _| {
                    assert!(matches!(
                        crate::access_policy::current_ask_route(),
                        crate::access_policy::AskRoute::Deny
                    ));
                    *LAST_DISPATCH.lock().unwrap() = Some(json!({
                        "command":request.command, "session":request.session(),
                    }));
                    Response::success(request.id, json!({"marker":"session-read"}))
                },
            )
            .await;
            let body: Value = serde_json::from_slice(&reply.body).unwrap();
            assert_eq!(reply.header.ty, FrameType::Response, "{name}: {body}");
            if role == RouteRole::ToolProviderV1 {
                assert_eq!(
                    body,
                    super::super::rich_ui::carrier::error_body("rich_ui_op_malformed")
                );
                assert_eq!(*LAST_DISPATCH.lock().unwrap(), None);
                continue;
            }
            assert_eq!(body["isError"], false, "{name}: {body}");
            assert_eq!(
                *LAST_DISPATCH.lock().unwrap(),
                Some(json!({"command":internal,"session":"session-s"})),
                "{name}"
            );
        }
    }
}

/// The role's published fork-call samples.
fn fork_call_vectors() -> Value {
    let (_, text) = cortexkit_role_tool_provider::vectors::FILES
        .iter()
        .find(|(file, _)| *file == "fork-calls.json")
        .expect("the role ships its fork-call samples");
    serde_json::from_str(text).unwrap()
}

/// A tool-provider/v1 route whose access questions go to an OpenCode
/// plugin prompt, so an outside read on it would normally ask the person.
fn plugin_prompt_v1_identity(root: &crate::path_identity::ProjectRootId) -> RouteIdentity {
    RouteIdentity::new(Arc::new(RouteIdentityData {
        output_scope: Default::default(),
        root: root.clone(),
        project_root: root.as_path().into(),
        harness: "opencode".into(),
        session: "head-session".into(),
        role: RouteRole::ToolProviderV1,
        trust: BindTrust::FirstParty,
        spawn_principal: AuthenticatedPrincipal::FirstParty,
        consumer_elicitation_capable: false,
        held_reply: false,
        held_update: false,
        call_keepalive: false,
        call_yield: false,
        held_release: false,
        tool_result_body: false,
        disabled_tools: Arc::new(Vec::new()),
        scope: None,
        run_scope: std::sync::OnceLock::new(),
        call_mode: subc_protocol::call_mode::CallMode::Classic,
        made_tool_call: AtomicBool::new(false),
        run_owner: None,
    }))
}

/// Records the ask route a call ran under, then answers as the access
/// policy answers a read outside the project: a route that cannot ask
/// refuses, any other route reads.
fn outside_read_dispatch(request: crate::protocol::RawRequest, _: &AppContext) -> Response {
    use crate::access_policy::AskRoute;
    let route = crate::access_policy::current_ask_route();
    let label = match &route {
        AskRoute::Plugin { .. } => "plugin".to_owned(),
        AskRoute::Fork { tool } => format!("fork:{tool}"),
        other => format!("{other:?}"),
    };
    *LAST_DISPATCH.lock().unwrap() = Some(json!(label));
    let outside = std::path::Path::new("/outside/protected.txt");
    crate::access_policy::unasked_refusal(
        &route,
        &request.id,
        outside,
        outside,
        crate::access_policy::AccessOperation::Read,
    )
    .unwrap_or_else(|| Response::success(request.id, json!({"text": "found"})))
}

async fn fork_exchange(body: Value) -> (FrameType, Value, Option<Value>) {
    let (_dir, root) = test_support::test_root("fork-calls");
    *LAST_DISPATCH.lock().unwrap() = None;
    let reply = exchange_with_actor(
        body,
        plugin_prompt_v1_identity(&root),
        test_support::test_ctx(),
        &Arc::new(DispatchPathMetrics::new()),
        outside_read_dispatch,
    )
    .await;
    let dispatched = LAST_DISPATCH.lock().unwrap().take();
    (
        reply.header.ty,
        serde_json::from_slice(&reply.body).unwrap(),
        dispatched,
    )
}

/// A call without `fork_id` runs exactly as before, under its route's
/// own prompt. A fork call to a marked tool runs under a route that
/// refuses instead of asking, answered with the role's ERROR, and a fork
/// call to an unmarked tool or with a malformed marker never runs. The
/// refusals are compared with the role's published samples.
#[tokio::test]
async fn fork_calls_refuse_instead_of_asking_and_plain_calls_are_unchanged() {
    let _guard = EXCHANGE_LOCK.lock().await;
    let vectors = fork_call_vectors();
    let [unmarked, needs_consent] = [&vectors["refusals"][0], &vectors["refusals"][1]];
    assert_eq!(unmarked["name"], "unmarked");
    assert_eq!(needs_consent["name"], "needs consent");

    let plain = json!({"op": "tool.call", "name": "read", "arguments": {"path": "protected.txt"}});
    let (ty, body, dispatched) = fork_exchange(plain).await;
    assert_eq!(ty, FrameType::Response, "{body}");
    assert_eq!(dispatched, Some(json!("plugin")));

    let (ty, body, dispatched) = fork_exchange(needs_consent["call"].clone()).await;
    assert_eq!(ty, FrameType::Error, "{body}");
    assert_eq!(body, needs_consent["error"]);
    assert_eq!(dispatched, Some(json!("fork:read")));

    let (ty, body, dispatched) = fork_exchange(unmarked["call"].clone()).await;
    assert_eq!(ty, FrameType::Error, "{body}");
    assert_eq!(body, unmarked["error"]);
    assert_eq!(dispatched, None, "an unmarked tool must not run");

    let mut malformed = vectors["call"].clone();
    malformed["fork_id"] = json!("not valid");
    let (ty, body, dispatched) = fork_exchange(malformed).await;
    assert_eq!(ty, FrameType::Error, "{body}");
    let error: ErrorBody = serde_json::from_value(body).unwrap();
    assert_eq!(errors::invalid_request_field(&error), Some("fork_id"));
    assert_eq!(dispatched, None, "a malformed marker must not run");
}

#[tokio::test]
async fn occipital_refuses_future_tools_by_default() {
    let (_dir, root) = test_support::test_root("occipital-future-tool");
    for role in [RouteRole::ToolProviderV1, RouteRole::Legacy] {
        let reply = exchange_with_actor(
            json!({"name":"future_tool","preset":"worker","arguments":{}}),
            occipital_identity(&root, role),
            test_support::test_ctx(),
            &Arc::new(DispatchPathMetrics::new()),
            |_, _| panic!("unknown tools must not dispatch"),
        )
        .await;
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(reply.header.ty, FrameType::Error, "{body}");
        assert_eq!(body["code"], "carrier_read_only", "{body}");
    }
}

#[tokio::test]
async fn occipital_tool_refusal_precedes_target_refusal_for_both_result_bodies() {
    let (_dir, root) = test_support::test_root("occipital-refusal-order");
    for tool_result_body in [false, true] {
        for name in ["write", "future_tool"] {
            for target in ["https://example.com/doc", "issue://123", "pr://123"] {
                let mut identity = occipital_identity(&root, RouteRole::ToolProviderV1);
                Arc::get_mut(&mut identity.0).unwrap().tool_result_body = tool_result_body;
                let reply = exchange_with_actor(
                    json!({"name":name,"preset":"worker","arguments":{"path":target,"content":"never written"}}),
                    identity, test_support::test_ctx(), &Arc::new(DispatchPathMetrics::new()),
                    |_, _| panic!("forbidden tool must not dispatch"),
                ).await;
                let body: Value = serde_json::from_slice(&reply.body).unwrap();
                assert_eq!(reply.header.ty, FrameType::Error, "{body}");
                assert_eq!(body["code"], "carrier_read_only", "{body}");
                assert_eq!(
                    body["message"],
                    format!(
                        "This route is read-only: {name} is not available to the rich-UI provider."
                    )
                );
            }
        }
    }
}

#[tokio::test]
async fn occipital_unpublished_read_uses_closed_carrier_body() {
    let _manifest = super::super::rich_ui::authorization::set_test_manifest_for_test(None);
    let (_dir, root) = test_support::test_root("occipital-tool-result");
    let mut identity = occipital_identity(&root, RouteRole::ToolProviderV1);
    Arc::get_mut(&mut identity.0).unwrap().tool_result_body = true;
    let reply = exchange_with_actor(
        json!({"name":"read","preset":"worker","arguments":{"path":"local.txt","rich_ui_op":"read@1"}}),
        identity,
        test_support::test_ctx(),
        &Arc::new(DispatchPathMetrics::new()),
        |_, _| panic!("unpublished operations must not dispatch"),
    )
    .await;
    assert_eq!(reply.header.ty, FrameType::Response);
    let body: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(
        body,
        super::super::rich_ui::carrier::error_body("operation_version_unsupported")
    );
    super::super::rich_ui::carrier::validate_body(None, &body).unwrap();
}

#[tokio::test]
async fn occipital_refuses_management_operations_and_spoofed_identity() {
    let (_dir, root) = test_support::test_root("occipital-operations");
    for operation in [
        "grants.revoke",
        "grants.list",
        "call.withdraw",
        "call.pull",
        "configure",
        "health.digest",
        "bg_events",
        "future.operation",
    ] {
        let reply = exchange_with_actor(
            json!({"op":operation,"principal":"reserved:broca","params":{}}),
            occipital_identity(&root, RouteRole::ToolProviderV1),
            test_support::test_ctx(),
            &Arc::new(DispatchPathMetrics::new()),
            |_, _| panic!("refused operation must not dispatch"),
        )
        .await;
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(reply.header.ty, FrameType::Error, "{operation}: {body}");
        assert_eq!(body["code"], "carrier_read_only", "{operation}: {body}");
    }
}

async fn occipital_network_target_case(name: &str, target: &str, kind: &str) {
    let _guard = EXCHANGE_LOCK.lock().await;
    ACTIONS.store(0, Ordering::SeqCst);
    let (_dir, root) = test_support::test_root("occipital-network-target");
    let arguments = match name {
        "read" => json!({"path": target}),
        "aft_outline" => json!({"target": target}),
        "aft_zoom" => json!({"batch":[{"target":target,"symbols":"Overview"}]}),
        _ => panic!("unexpected target-bearing tool"),
    };
    for role in [RouteRole::ToolProviderV1, RouteRole::Legacy] {
        let reply = exchange_with_actor(
            json!({"name":name,"preset":"worker","arguments":arguments}),
            occipital_identity(&root, role),
            test_support::test_ctx(),
            &Arc::new(DispatchPathMetrics::new()),
            |request, _| {
                ACTIONS.fetch_add(1, Ordering::SeqCst);
                Response::success(request.id, json!({}))
            },
        )
        .await;
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(reply.header.ty, FrameType::Error, "{name} {target}: {body}");
        assert_eq!(body["code"], "carrier_read_only", "{body}");
        assert_eq!(body["message"], format!("This route is read-only: {kind} targets are not available to the rich-UI provider."));
        assert_eq!(
            ACTIONS.load(Ordering::SeqCst),
            0,
            "network target dispatched"
        );
    }
}

macro_rules! network_target_test {
    ($test:ident, $tool:literal, $target:literal, $kind:literal) => {
        #[tokio::test]
        async fn $test() {
            occipital_network_target_case($tool, $target, $kind).await;
        }
    };
}

network_target_test!(
    occipital_denies_read_issue_target,
    "read",
    "issue://123",
    "issue://"
);
network_target_test!(occipital_denies_read_pr_target, "read", "pr://123", "pr://");
network_target_test!(
    occipital_denies_outline_http_target,
    "aft_outline",
    "http://example.com/doc",
    "URL"
);
network_target_test!(
    occipital_denies_outline_https_target,
    "aft_outline",
    "https://example.com/doc",
    "URL"
);
network_target_test!(
    occipital_denies_outline_issue_target,
    "aft_outline",
    "issue://123",
    "issue://"
);
network_target_test!(
    occipital_denies_outline_pr_target,
    "aft_outline",
    "pr://123",
    "pr://"
);
network_target_test!(
    occipital_denies_zoom_http_target,
    "aft_zoom",
    "http://example.com/doc",
    "URL"
);
network_target_test!(
    occipital_denies_zoom_https_target,
    "aft_zoom",
    "https://example.com/doc",
    "URL"
);
network_target_test!(
    occipital_denies_zoom_issue_target,
    "aft_zoom",
    "issue://123",
    "issue://"
);
network_target_test!(
    occipital_denies_zoom_pr_target,
    "aft_zoom",
    "pr://123",
    "pr://"
);

#[tokio::test]
async fn occipital_network_target_aliases_cannot_bypass_admission() {
    let (_dir, root) = test_support::test_root("occipital-target-aliases");
    for (name, arguments) in [
        ("read", json!({"path":"issue://123"})),
        ("outline", json!({"target":["local.rs", "pr://123"]})),
        (
            "zoom",
            json!({"path":"http://example.com/doc","symbol":"Overview"}),
        ),
        (
            "zoom",
            json!({"url":"https://example.com/doc","symbols":"Overview"}),
        ),
        ("zoom", json!({"path":"pr://123","symbol":"1"})),
        (
            "zoom",
            json!({"targets":[{"url":"https://example.com/doc","symbol":"Overview"}]}),
        ),
        (
            "zoom",
            json!({"targets":{"path":"issue://123","symbol":"1"}}),
        ),
        (
            "zoom",
            json!({"batch":"[{\"target\":\"https://example.com/doc\",\"symbols\":\"Overview\"}]"}),
        ),
        (
            "zoom",
            json!({"batch":[{"target":"local.rs","symbols":"main"},{"url":"pr://123","symbols":"1"}]}),
        ),
    ] {
        let reply = exchange_with_actor(
            json!({"name":name,"preset":"worker","arguments":arguments}),
            occipital_identity(&root, RouteRole::Legacy),
            test_support::test_ctx(),
            &Arc::new(DispatchPathMetrics::new()),
            |_, _| panic!("remote target alias must not dispatch"),
        )
        .await;
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(reply.header.ty, FrameType::Error, "{name}: {body}");
        assert_eq!(body["code"], "carrier_read_only", "{name}: {body}");
    }
}

#[tokio::test]
async fn occipital_target_restrictions_do_not_affect_normal_routes() {
    let _guard = EXCHANGE_LOCK.lock().await;
    ACTIONS.store(0, Ordering::SeqCst);
    let (_dir, root) = test_support::test_root("normal-network-target");
    for (name, targets) in [
        ("read", vec!["issue://123", "pr://123"]),
        (
            "outline",
            vec![
                "http://example.com/doc",
                "https://example.com/doc",
                "issue://123",
                "pr://123",
            ],
        ),
        (
            "zoom",
            vec![
                "http://example.com/doc",
                "https://example.com/doc",
                "issue://123",
                "pr://123",
            ],
        ),
    ] {
        for target in targets {
            let arguments = match name {
                "read" => json!({"path": target}),
                "outline" => json!({"target": target}),
                _ => json!({"batch":[{"target":target,"symbols":"Overview"}]}),
            };
            let mut identity = test_support::route_identity(&root, "normal-session");
            Arc::get_mut(&mut identity.0).unwrap().role = RouteRole::ToolProviderV1;
            let reply = exchange_with_actor(
                json!({"name":name,"preset":"worker","arguments":arguments}),
                identity,
                test_support::test_ctx(),
                &Arc::new(DispatchPathMetrics::new()),
                |request, _| {
                    ACTIONS.fetch_add(1, Ordering::SeqCst);
                    Response::success(request.id, json!({}))
                },
            )
            .await;
            let body: Value = serde_json::from_slice(&reply.body).unwrap();
            assert_eq!(
                reply.header.ty,
                FrameType::Response,
                "{name} {target}: {body}"
            );
            assert_eq!(body["isError"], false, "{body}");
        }
    }
    assert_eq!(ACTIONS.load(Ordering::SeqCst), 10);
}

#[tokio::test]
async fn occipital_catalog_is_filtered_before_digest_and_system_text() {
    let (_dir, root) = test_support::test_root("occipital-catalog");
    let ctx = test_support::test_ctx();
    for preset in ["head", "worker"] {
        let identity = occipital_identity(&root, RouteRole::ToolProviderV1);
        let reply = exchange_with_actor(
            json!({"op":"tool.catalog","preset":preset,"system_text":{"preset":preset}}),
            identity.clone(),
            ctx.clone(),
            &Arc::new(DispatchPathMetrics::new()),
            |_, _| panic!("catalog must not dispatch"),
        )
        .await;
        let catalog: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(reply.header.ty, FrameType::Response, "{catalog}");
        let names: std::collections::BTreeSet<_> = catalog["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        let expected: std::collections::BTreeSet<_> = [
            "read",
            "aft_outline",
            "aft_zoom",
            "aft_search",
            "grep",
            "glob",
            "aft_callgraph",
            "bash_status",
            "bash_watch",
        ]
        .into_iter()
        .collect();
        assert_eq!(names, expected);
        let text_names: std::collections::BTreeSet<_> = catalog["system_text"]["tool_names"]
            .as_array()
            .unwrap()
            .iter()
            .map(|name| name.as_str().unwrap())
            .collect();
        assert_eq!(text_names, expected);
        let digest = remote_policy::catalog(
            json!({"preset":preset,"system_text":{"preset":preset},"digest_only":true}),
            &identity,
            &ctx,
        )
        .unwrap();
        assert_eq!(digest["catalog_digest"], catalog["catalog_digest"]);
        let mut disabled = occipital_identity(&root, RouteRole::ToolProviderV1);
        Arc::get_mut(&mut disabled.0).unwrap().disabled_tools = Arc::new(vec!["read".into()]);
        let limited = remote_policy::catalog(json!({"preset":preset}), &disabled, &ctx).unwrap();
        assert!(!limited["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "read"));
        assert_ne!(limited["catalog_digest"], catalog["catalog_digest"]);
        assert!(remote_policy::catalog(
            json!({"preset":preset,"params":{"mode":"full"}}),
            &identity,
            &ctx
        )
        .is_err());
    }
}

#[tokio::test]
async fn occipital_caller_claim_does_not_restrict_other_principals() {
    let _guard = EXCHANGE_LOCK.lock().await;
    ACTIONS.store(0, Ordering::SeqCst);
    let (_dir, root) = test_support::test_root("not-occipital");
    let reply = exchange_with_actor(
        json!({"name":"write", "preset":"worker", "arguments":{"path":"x","content":"x"}, "principal":"reserved:occipital"}),
        test_support::route_identity(&root, "session-s"),
        test_support::test_ctx(), &Arc::new(DispatchPathMetrics::new()),
        |request, _| { ACTIONS.fetch_add(1, Ordering::SeqCst); Response::success(request.id, json!({})) },
    ).await;
    assert_eq!(reply.header.ty, FrameType::Response);
    assert_eq!(ACTIONS.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn occipital_task_observation_is_limited_to_bound_session() {
    use crate::bash_background::persistence::{create_task_layout, write_task_at, PersistedTask};
    use crate::protocol::BgTaskStatus;

    let (dir, root) = test_support::test_root("occipital-tasks");
    let ctx = test_support::test_ctx();
    let storage = dir.path().join("tasks");
    for (session, id, output) in [
        ("session-s", "bash-0123456789abcdef", "own-output-marker"),
        (
            "session-other",
            "bash-fedcba9876543210",
            "foreign-output-marker",
        ),
    ] {
        // Allocate the bundle through the locked production path so the
        // session directory is non-empty before the detached persisted-task
        // GC from the first replay can see it. A bare task_paths +
        // write_task leaves an empty session directory that the sweep can
        // remove between creation and the first file write.
        let task = create_task_layout(&storage, session, id).unwrap();
        let paths = &task.paths;
        let mut metadata = PersistedTask::starting(
            id.into(),
            session.into(),
            "echo output".into(),
            root.as_path().into(),
            Some(root.as_path().into()),
            None,
            false,
            false,
        );
        metadata.mark_terminal(BgTaskStatus::Completed, Some(0), None);
        write_task_at(&task, &metadata).unwrap();
        std::fs::write(&paths.stdout, output).unwrap();
        std::fs::write(&paths.stderr, "").unwrap();
        std::fs::write(&paths.exit, "0\n").unwrap();
        ctx.bash_background()
            .replay_session(&storage, session)
            .unwrap();
    }
    for role in [RouteRole::ToolProviderV1, RouteRole::Legacy] {
        for name in ["bash_status", "bash_watch"] {
            for (id, own) in [
                ("bash-0123456789abcdef", true),
                ("bash-fedcba9876543210", false),
            ] {
                let identity = occipital_identity(&root, role);
                let reply = exchange_with_actor(
                    json!({"name":name,"preset":"worker","arguments":{"taskId":id}}),
                    identity,
                    ctx.clone(),
                    &Arc::new(DispatchPathMetrics::new()),
                    |request, ctx| crate::commands::bash_status::handle(&request, ctx),
                )
                .await;
                let body: Value = serde_json::from_slice(&reply.body).unwrap();
                assert_eq!(reply.header.ty, FrameType::Response, "{name}: {body}");
                if role == RouteRole::ToolProviderV1 {
                    assert_eq!(
                        body,
                        super::super::rich_ui::carrier::error_body("rich_ui_op_malformed")
                    );
                    continue;
                }
                let rendered = body.to_string();
                if own {
                    assert_eq!(body["isError"], false, "{name}: {body}");
                    assert!(rendered.contains("own-output-marker"), "{name}: {body}");
                } else {
                    assert_eq!(body["isError"], true, "{name}: {body}");
                    assert!(
                        !rendered.contains("foreign-output-marker"),
                        "{name}: {body}"
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn task_notices_plain_dispatch_and_finalizer_keep_the_bound_caller() {
    use crate::bash_background::persistence::{create_task_layout, write_task_at, PersistedTask};
    use crate::bash_background::{BgTaskStatus, TaskIdentity};

    let _guard = EXCHANGE_LOCK.lock().await;
    let (dir, root) = test_support::test_root("task-notices-plain-dispatch");
    let ctx = test_support::test_ctx();
    let session = "moved-session";
    let task_id = "bash-0123456789abcdef";
    let storage = dir.path().join("tasks");
    let task = create_task_layout(&storage, session, task_id).unwrap();
    let mut metadata = PersistedTask::starting(
        task_id.into(),
        session.into(),
        "printf owned-notice".into(),
        root.as_path().into(),
        Some(root.as_path().into()),
        None,
        true,
        false,
    );
    metadata.launching_identity = Some(TaskIdentity {
        principal: Some("reserved:thalamus-harness".into()),
        harness: "opencode".into(),
        session: session.into(),
    });
    metadata.harness = Some("opencode".into());
    metadata.mark_terminal(BgTaskStatus::Completed, Some(0), None);
    write_task_at(&task, &metadata).unwrap();
    std::fs::write(&task.paths.stdout, "owned-notice\n").unwrap();
    std::fs::write(&task.paths.stderr, "").unwrap();
    std::fs::write(&task.paths.exit, "0\n").unwrap();
    ctx.bash_background()
        .replay_session(&storage, session)
        .unwrap();

    for name in ["bash_drain_completions", "read"] {
        for (principal, harness, owns) in [
            ("direct", "opencode", false),
            ("reserved:thalamus-harness", "pi", false),
            ("reserved:thalamus-harness", "opencode", true),
        ] {
            let mut identity = test_support::route_identity_with_harness(
                &root,
                session,
                BindTrust::FirstParty,
                harness,
            );
            if let AuthenticatedPrincipal::RouteBind {
                principal_id,
                harness: bound_harness,
                ..
            } = &mut Arc::get_mut(&mut identity.0).unwrap().spawn_principal
            {
                *principal_id = Some(principal.into());
                *bound_harness = harness.into();
            }
            let arguments = if name == "read" {
                json!({"path":"plain-file.txt"})
            } else {
                json!({})
            };
            let reply = exchange_with_actor(
                json!({"name":name,"preset":"worker","arguments":arguments}),
                identity,
                ctx.clone(),
                &Arc::new(DispatchPathMetrics::new()),
                |request, ctx| {
                    let caller = TaskIdentity::current()
                        .expect("ordinary dispatch retains its route identity");
                    assert_eq!(caller.session, request.session());
                    if request.command == "bash_drain_completions" {
                        crate::commands::bash_drain_completions::handle(&request, ctx)
                    } else {
                        let mut response = Response::success(&request.id, json!({}));
                        crate::response_finalize::attach_bg_completions(
                            &mut response,
                            ctx,
                            request.session(),
                            "read",
                        );
                        // Legacy replies carry rendered text, not metadata added
                        // after rendering. Expose the finalizer's selection here.
                        response.data = json!({"content": response.data.to_string()});
                        response
                    }
                },
            )
            .await;
            assert_eq!(reply.header.ty, FrameType::Response);
            let body: Value = serde_json::from_slice(&reply.body).unwrap();
            assert_eq!(
                body["isError"], false,
                "{name} {principal}/{harness}: {body}"
            );
            assert_eq!(
                body.to_string().contains(task_id),
                owns,
                "{name} {principal}/{harness}: {body}"
            );
        }
    }
}

fn task_poll_identity(root: &ProjectRootId, session: &str, carrier: bool) -> RouteIdentity {
    let mut identity = if carrier {
        occipital_identity(root, RouteRole::ToolProviderV1)
    } else {
        test_support::route_identity(root, session)
    };
    let data = Arc::get_mut(&mut identity.0).unwrap();
    // Exercise the observation handlers through the legacy decoder while
    // v1 carrier operation versions remain unpublished.
    data.role = if carrier {
        RouteRole::Legacy
    } else {
        RouteRole::ToolProviderV1
    };
    data.scope = Some(stamp("worker"));
    data.session = session.into();
    if let AuthenticatedPrincipal::RouteBind { session_id, .. } = &mut data.spawn_principal {
        *session_id = session.into();
    }
    identity
}

async fn task_poll_deadline_case(name: &str) {
    use crate::bash_background::persistence::read_task;
    for carrier in [true, false] {
        let (dir, ctx, task) = crate::tools_test_support::wait_fixture(None);
        ctx.update_config(|config| config.bash.worker_wait_max_ms = 3_600_000);
        let root = ProjectRootId::from_path(dir.path()).unwrap();
        let before = std::fs::read(&task.paths().json).unwrap();
        let before_limit = read_task(&task.paths().json).unwrap().timeout_ms.unwrap();
        let ctx = Arc::new(ctx);
        let mut arguments = json!({"taskId":task.task_id()});
        if name == "bash_watch" {
            arguments["timeoutMs"] = json!(1);
        }
        let reply = exchange_with_actor(
            json!({"name":name,"preset":"worker","arguments":arguments}),
            task_poll_identity(&root, &task.session_id(), carrier),
            ctx.clone(),
            &Arc::new(DispatchPathMetrics::new()),
            |request, ctx| crate::commands::bash_status::handle(&request, ctx),
        )
        .await;
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(reply.header.ty, FrameType::Response, "{name}: {body}");
        assert_eq!(body["isError"], false, "{name}: {body}");
        let after = read_task(&task.paths().json).unwrap();
        let live_limit = ctx
            .bash_background()
            .hard_kill_deadline(&task.task_id(), &task.session_id())
            .unwrap()
            .limit_ms;
        if carrier {
            assert_eq!(
                after.timeout_ms,
                Some(before_limit),
                "carrier {name} changed the persisted deadline"
            );
            assert_eq!(
                live_limit, before_limit,
                "carrier {name} changed the live deadline"
            );
            assert_eq!(
                std::fs::read(&task.paths().json).unwrap(),
                before,
                "carrier {name} rewrote task metadata"
            );
        } else {
            assert!(
                after.timeout_ms.unwrap() > before_limit,
                "worker {name} did not persist its renewal"
            );
            assert!(live_limit > before_limit, "worker {name} did not renew");
        }
    }
}

#[tokio::test]
async fn occipital_status_does_not_renew_but_worker_status_does() {
    task_poll_deadline_case("bash_status").await;
}

#[tokio::test]
async fn occipital_watch_does_not_renew_but_worker_watch_does() {
    task_poll_deadline_case("bash_watch").await;
}

#[tokio::test]
async fn occipital_watch_does_not_acknowledge_worker_completion() {
    use crate::bash_background::{
        persistence::{read_task, write_task},
        BgTaskStatus,
    };
    for carrier in [true, false] {
        let (dir, ctx, task) = crate::tools_test_support::wait_fixture(None);
        {
            let mut state = task.lock_state().unwrap();
            state
                .metadata_mut()
                .mark_terminal(BgTaskStatus::Completed, Some(0), None);
            state.metadata_mut().completion_delivered = false;
            write_task(&task.paths().json, state.metadata()).unwrap();
        }
        let root = ProjectRootId::from_path(dir.path()).unwrap();
        let reply = exchange_with_actor(
            json!({"name":"bash_watch","preset":"worker","arguments":{"taskId":task.task_id(),"timeoutMs":1}}),
            task_poll_identity(&root, &task.session_id(), carrier), Arc::new(ctx),
            &Arc::new(DispatchPathMetrics::new()),
            |_, _| panic!("watch uses the deferred handler"),
        ).await;
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(body["isError"], false, "{body}");
        assert_eq!(
            read_task(&task.paths().json).unwrap().completion_delivered,
            !carrier,
            "only the worker's watch may acknowledge its completion"
        );
    }
}

#[tokio::test]
async fn occipital_cold_task_reads_do_not_register_or_rewrite_tasks() {
    for name in ["bash_status", "bash_watch"] {
        let (dir, original, task) = crate::tools_test_support::wait_fixture(None);
        std::fs::write(&task.paths().stdout, "observed-output-marker").unwrap();
        std::fs::write(&task.paths().stderr, "").unwrap();
        let ctx = Arc::new(crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            original.config().as_ref().clone(),
        ));
        let root = ProjectRootId::from_path(dir.path()).unwrap();
        let before = std::fs::read(&task.paths().json).unwrap();
        let mut arguments = json!({"taskId":task.task_id()});
        if name == "bash_watch" {
            arguments["pattern"] = json!("observed-output-marker");
            arguments["timeoutMs"] = json!(100);
        }
        let reply = exchange_with_actor(
            json!({"name":name,"preset":"worker","arguments":arguments}),
            task_poll_identity(&root, &task.session_id(), true),
            ctx.clone(),
            &Arc::new(DispatchPathMetrics::new()),
            |request, ctx| crate::commands::bash_status::handle(&request, ctx),
        )
        .await;
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(reply.header.ty, FrameType::Response, "{name}: {body}");
        assert_eq!(body["isError"], false, "{name}: {body}");
        if name == "bash_watch" {
            assert!(
                body.to_string().contains("observed-output-marker"),
                "{name}: {body}"
            );
        } else {
            assert!(body.to_string().contains("running"), "{name}: {body}");
        }
        assert!(
            ctx.bash_background()
                .task_for_test(&task.task_id())
                .is_none(),
            "carrier {name} registered the task and could re-arm its durable watches"
        );
        assert_eq!(
            std::fs::read(&task.paths().json).unwrap(),
            before,
            "carrier {name} rewrote the task bundle"
        );
    }
}

#[tokio::test]
async fn carried_unconfined_non_shell_is_refused_after_ledger_wait_and_older_epoch_save() {
    carried_unconfined_after_ledger_wait("write", json!({"filePath":"action","content":"x"})).await;
}

#[tokio::test]
async fn carried_unconfined_bash_is_refused_after_ledger_wait_and_older_epoch_save() {
    carried_unconfined_after_ledger_wait(
        "bash",
        json!({"command":"true", "description":"Run the ledger fixture"}),
    )
    .await;
}

async fn carried_unconfined_after_ledger_wait(name: &str, arguments: Value) {
    for memoized in [false, true] {
        let (dir, root) = test_support::test_root("carried-policy-ledger-wait");
        let ctx = test_support::test_ctx();
        ctx.set_db(Arc::new(std::sync::Mutex::new(
            crate::db::open(&dir.path().join("aft.db")).unwrap(),
        )));
        let mut older = test_support::route_identity(&root, "worker");
        let inner = Arc::get_mut(&mut older.0).unwrap();
        inner.role = RouteRole::ToolProviderV1;
        inner.scope = Some(stamp("worker"));
        inner.spawn_principal = AuthenticatedPrincipal::RouteBind {
            trust: crate::sandbox_spawn::PrincipalTrust::FirstParty,
            route_channel: 41,
            route_epoch: 1,
            project_root: root.as_path().into(),
            harness: inner.harness.clone(),
            session_id: inner.session.clone(),
            principal_id: Some("reserved:worker".into()),
        };
        remote_policy::catalog(json!({"preset":"worker"}), &older, &ctx).unwrap();
        let mut newer = test_support::route_identity(&root, "worker");
        let inner = Arc::get_mut(&mut newer.0).unwrap();
        inner.role = older.role;
        inner.scope = older.scope.clone();
        inner.scope.as_mut().unwrap().scope_epoch += 1;
        inner.spawn_principal = older.spawn_principal.clone();
        if memoized {
            assert_eq!(remote_policy::confined(&ctx, &newer), Ok(false));
        }
        let executor = Arc::new(Executor::new());
        assert!(executor.register_actor(root.clone(), ctx.clone()));
        let routes = HashMap::from([(route_key(41, 1), newer.clone())]);
        let decoded = DecodedFrame {
            parsed_body: Default::default(),
            confinement: None,
            launch_restore: None,
            codemode_policies: None,
            frame: Frame::build(
                FrameType::Request,
                control_flags(),
                41,
                1,
                7,
                serde_json::to_vec(&json!({"name":name,"arguments":arguments,
                    "preset":"worker","call_key":"carried-policy"}))
                .unwrap(),
            )
            .unwrap(),
            phase_trace: PhaseTrace::new(Instant::now()),
        };
        let mut waits = persistence::DatabaseWaits::default();
        let decoded = match waits.read_confinement(decoded, &routes, &executor) {
            Ok(()) => waits.next().await,
            Err(decoded) => decoded,
        };
        assert_eq!(
            decoded.confinement.as_ref().map(|read| &read.read),
            Some(&Ok(false))
        );

        // Keep the keyed call in the call-ledger lane while an older
        // epoch saves a fence inherited by the later epoch with no row.
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let held = executor.submit_async(
            root,
            crate::executor::Lane::CallLedger,
            "held-ledger-lane".into(),
            Box::new(move |_| {
                started_tx.send(()).unwrap();
                release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                Response::success("held-ledger-lane", json!({}))
            }),
        );
        started_rx.await.unwrap();
        let (edge, mut ready) = LedgerEdge::new();
        let (writer, _replies) = mpsc::channel(8);
        let metrics = Arc::new(DispatchPathMetrics::new());
        assert!(edge
            .defer(decoded, &routes, &executor, &writer, &metrics)
            .is_ok());
        assert!(ready.try_recv().is_err());
        remote_policy::catalog(
            json!({"preset":"worker","params":{"confine":"root"}}),
            &older,
            &ctx,
        )
        .unwrap();
        assert_eq!(remote_policy::confinement_from_memory(&ctx, &newer), None);
        release_tx.send(()).unwrap();
        held.await.unwrap();
        let decoded = tokio::time::timeout(Duration::from_secs(5), ready.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(!edge.finish_waiting(&decoded.frame));
        let mut admitted_name = name.to_owned();
        let admission = admit_confined_call_name(
            &executor,
            &newer,
            &mut admitted_name,
            decoded.confinement.as_ref(),
        );
        assert!(
            admission.is_err(),
            "{name} admitted a stale unconfined answer, memoized={memoized}"
        );
        let reply =
            exchange_decoded_with_actor(decoded, &routes, &executor, &metrics, |request, _| {
                Response::success(request.id, json!({}))
            })
            .await;
        assert_eq!(
            reply.header.ty,
            FrameType::Error,
            "{name}, memoized={memoized}"
        );
        let error: subc_protocol::ErrorBody = serde_json::from_slice(&reply.body).unwrap();
        assert!(
            matches!(
                error.code.as_str(),
                "tool_not_offered_confined" | "confine_policy_unavailable"
            ),
            "{name}, memoized={memoized}: {error:?}"
        );
    }
}

#[tokio::test]
async fn untrusted_shell_capability_refusal_precedes_unavailable_confinement() {
    for opening in [false, true] {
        for keyed in [false, true] {
            let (_dir, root) = test_support::test_root("untrusted-shell-policy-order");
            let ctx = test_support::test_ctx();
            ctx.mark_database_runtime_initializing_for_test();
            if !opening {
                ctx.finish_database_runtime_error("unreadable database".into(), false);
            }
            let mut identity = test_support::route_identity(&root, "session");
            let inner = Arc::get_mut(&mut identity.0).unwrap();
            inner.role = RouteRole::ToolProviderV1;
            inner.trust = BindTrust::Untrusted;
            inner.consumer_elicitation_capable = false;
            inner.scope = Some(stamp("worker"));
            let mut body = json!({"name":"bash", "arguments":{"command":"true"}});
            if keyed {
                body["call_key"] = json!("no-elicitation");
            }
            // With `opening`, the database never finishes opening, so a
            // refusal that waited for it would hang past any bound. The
            // generous bound only absorbs actor startup on a loaded
            // Windows runner, where one second was not enough.
            let reply = tokio::time::timeout(
                Duration::from_secs(15),
                exchange_with_actor(
                    body,
                    identity,
                    ctx,
                    &Arc::new(DispatchPathMetrics::new()),
                    |_, _| panic!("a refused shell must never dispatch"),
                ),
            )
            .await
            .expect("a capability refusal must not wait for the database");
            assert_eq!(reply.header.ty, FrameType::Error);
            let error: Value = serde_json::from_slice(&reply.body).unwrap();
            assert_eq!(error["code"], "capability_not_admitted");
        }
    }
}

#[cfg(unix)]
fn runner_restore_context(root: &std::path::Path) -> Arc<AppContext> {
    let ctx = Arc::new(crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        crate::config::Config {
            project_root: Some(root.join("project")),
            storage_dir: Some(root.join("storage")),
            harness: Some(crate::harness::Harness::Runner),
            experimental_bash_background: true,
            ..crate::config::Config::default()
        },
    ));
    ctx.update_config(|config| config.sandbox.profile.head = crate::config::SandboxMode::Off);
    ctx.bash_background()
        .set_harness(crate::harness::Harness::Runner);
    ctx.bash_background()
        .set_db_pool(Arc::new(std::sync::Mutex::new(
            crate::db::open(&root.join("storage/aft.db")).unwrap(),
        )));
    ctx
}

#[cfg(unix)]
fn runner_restore_principal(project: &std::path::Path) -> AuthenticatedPrincipal {
    AuthenticatedPrincipal::RouteBind {
        trust: PrincipalTrust::FirstParty,
        route_channel: 41,
        route_epoch: 1,
        project_root: project.into(),
        harness: "runner".into(),
        session_id: "runner-restore".into(),
        principal_id: Some("reserved:broca".into()),
    }
}

/// Invoked in a separate libtest process by the restore regression. A
/// normal test run does nothing; only the explicit fixture directory can
/// create storage or a child, never the operator's storage root.
#[cfg(unix)]
#[test]
fn runner_restore_process_fixture() {
    let Some(root) = std::env::var_os("AFT_TEST_RUNNER_RESTORE_DIR") else {
        return;
    };
    let root = std::path::PathBuf::from(root);
    let ctx = runner_restore_context(&root);
    let request: crate::protocol::RawRequest = serde_json::from_value(json!({
        "id": "runner-start", "command": "bash", "session_id": "runner-restore",
        "params": { "command": format!("printf 'stdout before restart\\n'; printf 'stderr before restart\\n' >&2; {}; printf 'stdout after restart\\n'; printf 'stderr after restart\\n' >&2; {}", crate::test_gate::gate("release", "sleep 0.05"), crate::test_gate::gate("finish", "sleep 0.05")),
            "background": true, "compressed": true },
    })).unwrap();
    let response = crate::sandbox_spawn::with_authenticated_principal(
        runner_restore_principal(&root.join("project")),
        || crate::commands::bash::handle(&request, &ctx),
    );
    assert!(response.success, "{:?}", response.data);
    let task_id = response.data["task_id"].as_str().unwrap();
    let paths = crate::bash_background::persistence::resolve_task(
        &root.join("storage/runner"),
        "runner-restore",
        task_id,
    )
    .unwrap()
    .paths;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !std::fs::read_to_string(&paths.stderr)
        .unwrap()
        .contains("stderr before restart")
    {
        assert!(Instant::now() < deadline, "fixture produced no output");
        std::thread::sleep(Duration::from_millis(10));
    }
    let request: crate::protocol::RawRequest = serde_json::from_value(json!({
        "id": "runner-initial-output", "command": "bash_status", "session_id": "runner-restore",
        "params": { "task_id": task_id, "output_offset": 0, "stderr_offset": 0 },
    }))
    .unwrap();
    let initial = crate::commands::bash_status::handle(&request, &ctx);
    assert!(initial.success, "{:?}", initial.data);
    std::fs::write(
        root.join("initial-status.json"),
        serde_json::to_vec(&initial.data).unwrap(),
    )
    .unwrap();
    std::fs::write(root.join("task-id"), task_id).unwrap();
    ctx.bash_background().detach();
}

#[cfg(unix)]
#[tokio::test]
async fn runner_tool_provider_restore_preserves_minted_task_output_across_processes() {
    use crate::bash_background::persistence::{read_exit_marker, read_task, resolve_task};
    use base64::Engine;
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let project = root.join("project");
    std::fs::create_dir(&project).unwrap();
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "subc::tool_provider::route_tests::runner_restore_process_fixture",
            "--nocapture",
        ])
        .env("AFT_TEST_RUNNER_RESTORE_DIR", &root)
        .output()
        .unwrap();
    assert!(
        child.status.success(),
        "{}",
        String::from_utf8_lossy(&child.stderr)
    );
    let task_id = std::fs::read_to_string(root.join("task-id")).unwrap();
    let initial: Value =
        serde_json::from_slice(&std::fs::read(root.join("initial-status.json")).unwrap()).unwrap();
    assert_eq!(initial["status"], "running");
    for stream in ["stdout", "stderr"] {
        assert!(
            initial["output_preview"]
                .as_str()
                .unwrap()
                .contains(&format!("{stream} before restart")),
            "{initial}"
        );
    }
    let mut offsets = [0, 0];
    let task_storage = root.join("storage/runner");
    let task = resolve_task(&task_storage, "runner-restore", &task_id).unwrap();
    let metadata = read_task(&task.paths.json).unwrap();
    let key = metadata.call_key.as_ref().unwrap();
    assert_eq!(key.requester, "reserved:broca");
    assert_eq!(key.key, task_id);
    assert!(key.minted);
    assert!(!metadata.sandbox_native);
    assert!(task.paths.sandbox_unavailable.exists());

    // Ensure cleanup even when an output assertion fails, and never leave
    // a detached fixture command running past this test.
    struct StopChild(i32);
    impl Drop for StopChild {
        fn drop(&mut self) {
            unsafe {
                libc::killpg(self.0, libc::SIGKILL);
            }
        }
    }
    let _stop = StopChild(metadata.pgid.unwrap());
    let ctx = runner_restore_context(&root);
    let project_id = ProjectRootId::from_path(&project).unwrap();
    let identity = RouteIdentity::new(Arc::new(RouteIdentityData {
        output_scope: Default::default(),
        root: project_id,
        project_root: project.clone(),
        harness: "runner".into(),
        session: "runner-restore".into(),
        role: RouteRole::ToolProviderV1,
        trust: BindTrust::FirstParty,
        spawn_principal: runner_restore_principal(&project),
        consumer_elicitation_capable: false,
        held_reply: false,
        held_update: false,
        call_keepalive: false,
        call_yield: false,
        held_release: false,
        tool_result_body: false,
        disabled_tools: Arc::default(),
        scope: None,
        run_scope: std::sync::OnceLock::new(),
        call_mode: subc_protocol::call_mode::CallMode::Classic,
        made_tool_call: AtomicBool::new(false),
        run_owner: None,
    }));
    // Wait on filesystem evidence, not on the command's completion. The
    // old AFT process has exited while the detached shell keeps writing.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !std::fs::read_to_string(&task.paths.stderr)
        .unwrap()
        .contains("stderr before restart")
    {
        assert!(Instant::now() < deadline, "fixture produced no output");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    for phase in ["before", "after"] {
        if phase == "after" {
            std::fs::write(project.join("release"), "go").unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !std::fs::read_to_string(&task.paths.stderr)
                .unwrap()
                .contains("stderr after restart")
            {
                assert!(
                    Instant::now() < deadline,
                    "fixture stopped writing after restart"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        let reply = exchange_with_actor(
            json!({"name": "bash_status", "arguments": {"taskId": task_id}, "preset": "worker"}),
            identity.clone(),
            ctx.clone(),
            &Arc::new(DispatchPathMetrics::new()),
            |request, ctx| crate::commands::bash_status::handle(&request, ctx),
        )
        .await;
        let reply: Value = serde_json::from_slice(&reply.body).unwrap();
        assert!(reply.get("structuredContent").is_none(), "{reply}");
        // Piped status text deliberately hides running previews to avoid
        // encouraging polling. AFT's native response still retains them.
        assert_eq!(
            reply["content"][0]["text"],
            format!("Task {task_id}: running\nTo wait for it, call bash_watch; don't poll.")
        );
        // Range reads are native protocol fields, not tool-provider
        // catalog arguments. Verify that cursors acquired by the old
        // process can resume exactly at the new bytes after adoption.
        let request: crate::protocol::RawRequest = serde_json::from_value(json!({
            "id": "runner-resumed-output", "command": "bash_status", "session_id": "runner-restore",
            "params": { "task_id": task_id, "output_offset": offsets[0], "stderr_offset": offsets[1] },
        })).unwrap();
        let resumed = crate::commands::bash_status::handle(&request, &ctx);
        assert!(resumed.success, "{:?}", resumed.data);
        assert_eq!(resumed.data["status"], "running");
        for stream in ["stdout", "stderr"] {
            assert!(
                resumed.data["output_preview"]
                    .as_str()
                    .unwrap()
                    .contains(&format!("{stream} {phase} restart")),
                "{:?}",
                resumed.data
            );
        }
        for (index, (stream, chunk, cursor)) in [
            ("stdout", "output_chunk_base64", "output_next_offset"),
            ("stderr", "stderr_chunk_base64", "stderr_next_offset"),
        ]
        .into_iter()
        .enumerate()
        {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(resumed.data[chunk].as_str().unwrap())
                .unwrap();
            assert_eq!(bytes, format!("{stream} {phase} restart\n").as_bytes());
            let next = resumed.data[cursor].as_u64().unwrap();
            assert_eq!(next, offsets[index] + bytes.len() as u64);
            if phase == "before" {
                assert_eq!(resumed.data[chunk], initial[chunk]);
                assert_eq!(resumed.data[cursor], initial[cursor]);
            }
            offsets[index] = next;
        }
    }
    std::fs::write(project.join("finish"), "go").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while read_exit_marker(&task.paths).unwrap().is_none() {
        assert!(Instant::now() < deadline, "fixture did not complete");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let reply = exchange_with_actor(
        json!({"name": "bash_status", "arguments": {"taskId": task_id}, "preset": "worker"}),
        identity,
        ctx.clone(),
        &Arc::new(DispatchPathMetrics::new()),
        |request, ctx| crate::commands::bash_status::handle(&request, ctx),
    )
    .await;
    let reply: Value = serde_json::from_slice(&reply.body).unwrap();
    assert!(reply.get("structuredContent").is_none(), "{reply}");
    let request = serde_json::from_value(json!({
        "id": "runner-completed-output", "command": "bash_status", "session_id": "runner-restore",
        "params": {"task_id": task_id},
    }))
    .unwrap();
    let completed = crate::commands::bash_status::handle(&request, &ctx);
    assert!(completed.success, "{:?}", completed.data);
    assert_eq!(completed.data["status"], "completed");
    let text = reply["content"][0]["text"].as_str().unwrap();
    assert!(
        text.starts_with(&format!("Task {task_id}: completed (exit 0)")),
        "{text}"
    );
    for stream in ["stdout", "stderr"] {
        for phase in ["before", "after"] {
            let expected = format!("{stream} {phase} restart");
            assert!(
                completed.data["output_preview"]
                    .as_str()
                    .unwrap()
                    .contains(&expected),
                "{reply}"
            );
            assert!(text.contains(&expected), "{text}");
        }
    }
    ctx.bash_background().detach();
}

#[test]
fn v1_standard_edit_grammar_does_not_register_or_change_plugin_hashline_bindings() {
    let (_dir, root) = test_support::test_root("v1-edit-grammar");
    let arguments =
        json!({"filePath": "file.rs", "edits": [{"oldString":"old", "newString":"new"}]});
    for session in ["session", crate::protocol::DEFAULT_SESSION_ID] {
        for before in [false, true] {
            let ctx = test_support::test_ctx();
            ctx.update_config(|config| config.hashline_enabled = true);
            let registration = || {
                ctx.hashline_bindings().register(
                    root.as_path(),
                    session,
                    crate::hashline::integration::RegistrationRequest {
                        configured_enabled: true,
                        edit_slot_survives: true,
                        read_slot_survives: true,
                    },
                )
            };
            if before {
                registration();
            }
            let call_context = ToolCallContext {
                project_root: root.as_path().into(),
                session_id: Some(session.into()),
                request_id: "standard-edit".into(),
                diagnostics_on_edit: false,
                preview: false,
                edit_slot_survives: None,
                report_registration_downgrade: false,
                standard_edit_grammar: true,
                head_catalog_key: None,
                disabled_tools: Some(Arc::default()),
                worker_session: false,
                host_tool_names: None,
            };
            let result = prepare_tool_call(
                "edit",
                arguments.clone(),
                &crate::subc_format::FormatContext::default(),
                &call_context,
                &ctx,
                None,
            )
            .unwrap();
            assert_eq!(result.request().command, "batch");
            assert_eq!(result.request().params["edits"][0]["match"], "old");
            assert_eq!(result.request().params["edits"][0]["replacement"], "new");
            registration();
            let capture = ctx.hashline_bindings().capture(root.as_path(), session);
            assert!(crate::hashline::integration::effective_for_capture(
                capture.as_ref()
            ));
            let mut legacy_context = call_context.clone();
            legacy_context.standard_edit_grammar = false;
            assert!(
                prepare_tool_call(
                    "edit",
                    arguments.clone(),
                    &crate::subc_format::FormatContext::default(),
                    &legacy_context,
                    &ctx,
                    None
                )
                .is_err(),
                "legacy hashline binding unexpectedly accepts standard edits"
            );
            let capture = ctx.hashline_bindings().capture(root.as_path(), session);
            assert!(crate::hashline::integration::effective_for_capture(
                capture.as_ref()
            ));
        }
    }
}

/// A v1 route for `root` bound under a head scope, as Broca opens one for a
/// runner head: with the runner's authenticated principal, so the head's
/// catalog can record its edit mode under the route's key. The scope is
/// owned by Prefrontal's current module id: every writable aft.db open
/// moves rows saved under the retired `prefrontal-core` owner to it, so a
/// route stamped with the old owner would not find its own record after a
/// restart.
fn head_route(root: &ProjectRootId, session: &str) -> RouteIdentity {
    let owner = crate::access_policy::prefrontal::MODULE_ID;
    let scope = serde_json::from_value(json!({"owner": {"kind": "reserved", "module_id": owner}, "ref": "head-scope", "scope_epoch": 1, "kind": "head", "owner_authorized": true})).unwrap();
    RouteIdentity::new(Arc::new(RouteIdentityData {
        output_scope: Default::default(),
        root: root.clone(),
        project_root: root.as_path().into(),
        harness: "runner".into(),
        session: session.into(),
        role: RouteRole::ToolProviderV1,
        trust: BindTrust::FirstParty,
        spawn_principal: AuthenticatedPrincipal::RouteBind {
            trust: crate::sandbox_spawn::PrincipalTrust::FirstParty,
            route_channel: 41,
            route_epoch: 1,
            project_root: root.as_path().into(),
            harness: "runner".into(),
            session_id: session.into(),
            principal_id: Some("reserved:broca".into()),
        },
        consumer_elicitation_capable: false,
        held_reply: false,
        held_update: false,
        call_keepalive: false,
        call_yield: false,
        held_release: false,
        tool_result_body: false,
        disabled_tools: Arc::new(vec![]),
        scope: Some(scope),
        run_scope: std::sync::OnceLock::new(),
        call_mode: subc_protocol::call_mode::CallMode::Classic,
        made_tool_call: AtomicBool::new(false),
        run_owner: None,
    }))
}

/// The catalog tools a runner head is served under another name, with
/// that name and arguments its schema admits.
fn renamed_head_tools() -> Vec<(&'static str, &'static str, Value)> {
    let renamed: Vec<_> = METADATA
        .iter()
        .filter_map(|(bare, _, _)| {
            let plugin = runner_tool_name(bare);
            (plugin != *bare).then_some((*bare, plugin))
        })
        .collect();
    let arguments = |bare: &str| match bare {
        "callgraph" => json!({"op": "callers", "path": "a.rs", "symbol": "f"}),
        "import" => json!({"op": "organize", "path": "a.rs"}),
        "outline" => json!({"target": "a.rs"}),
        "safety" => json!({"op": "list"}),
        "search" => json!({"query": "f"}),
        "zoom" => json!({"batch": [{"target": "a.rs", "symbols": "f"}]}),
        "ast_search" => json!({"pattern": "f()", "lang": "rust"}),
        "ast_replace" => json!({"pattern": "f()", "rewrite": "g()", "lang": "rust"}),
        "delete" => json!({"files": ["a.rs"]}),
        "move" => json!({"path": "a.rs", "destination": "b.rs"}),
        _ => json!({}),
    };
    renamed
        .into_iter()
        .map(|(bare, plugin)| (bare, plugin, arguments(bare)))
        .collect()
}

/// Every tool a runner head is served under the plugins' name is admitted
/// by that name, with a schema pin naming it, and translates to the native
/// command its catalog name reaches. A worker's catalog never offered
/// those names, so a worker's call by one is still refused.
#[test]
fn every_runner_head_name_admits_and_translates_as_its_catalog_tool() {
    let (_dir, root) = test_support::test_root("runner-head-names");
    let ctx = test_support::test_ctx();
    let renamed = renamed_head_tools();
    assert_eq!(
        renamed
            .iter()
            .map(|(_, plugin, _)| *plugin)
            .collect::<std::collections::BTreeSet<_>>(),
        std::collections::BTreeSet::from([
            "aft_callgraph",
            "aft_conflicts",
            "aft_delete",
            "aft_import",
            "aft_inspect",
            "aft_move",
            "aft_outline",
            "aft_safety",
            "aft_search",
            "aft_zoom",
            "ast_grep_replace",
            "ast_grep_search",
        ])
    );
    let call_context = ToolCallContext {
        project_root: root.as_path().into(),
        session_id: Some("session".into()),
        request_id: "runner-head-name".into(),
        diagnostics_on_edit: false,
        preview: false,
        edit_slot_survives: None,
        report_registration_downgrade: false,
        standard_edit_grammar: true,
        head_catalog_key: None,
        disabled_tools: Some(Arc::default()),
        worker_session: false,
        host_tool_names: None,
    };
    let command = |name: &str, arguments: &Value| {
        prepare_tool_call(
            name,
            arguments.clone(),
            &crate::subc_format::FormatContext::default(),
            &call_context,
            &ctx,
            None,
        )
        .map(|prepared| prepared.into_parts().0.command)
        .map_err(|_| ())
    };
    for (bare, plugin, arguments) in renamed {
        let served = &served_tools(CatalogPreset::Head)
            .iter()
            .find(|tool| tool.catalog.name == bare)
            .unwrap()
            .catalog;
        let mut call: cortexkit_role_tool_provider::call::ToolCallRequest =
            serde_json::from_value(json!({"name": plugin, "arguments": arguments})).unwrap();
        call.preset = Some("head".into());
        call.schema_pin = Some(
            SchemaPin::new(plugin, &served.schema_digest, served.semantics)
                .encode()
                .unwrap(),
        );
        let mut worker_call = call.clone();
        route_head_call_name(&mut call, true);
        assert_eq!(call.name, bare);
        assert_eq!(
            SchemaPin::parse(call.schema_pin.as_deref().unwrap())
                .unwrap()
                .tool,
            bare
        );
        admit(&call, true, &[], true, "session", true)
            .unwrap_or_else(|error| panic!("{plugin}: {error:?}"));
        assert_eq!(
            command(&call.name, &arguments),
            command(bare, &arguments),
            "{plugin}"
        );
        assert!(command(&call.name, &arguments).is_ok(), "{plugin}");
        worker_call.preset = Some("worker".into());
        route_head_call_name(&mut worker_call, true);
        assert_eq!(worker_call.name, plugin);
        assert_eq!(
            admit(&worker_call, true, &[], true, "session", true)
                .unwrap_err()
                .code,
            errors::UNKNOWN_TOOL,
            "{plugin}"
        );
    }
}

/// On a v1 route, a head's call by a runner-head name reaches the same
/// native command as its catalog name. (Inspect and delete answer through
/// their own deferred handlers, so the unit test above covers them.)
#[tokio::test]
async fn runner_head_names_route_on_a_v1_route() {
    let _guard = EXCHANGE_LOCK.lock().await;
    for (bare, plugin, arguments) in renamed_head_tools() {
        if matches!(bare, "inspect" | "delete") {
            continue;
        }
        let mut outcomes = Vec::new();
        for name in [bare, plugin] {
            LAST_DISPATCH.lock().unwrap().take();
            let reply = exchange(
                json!({"op": "tool.call", "preset": "head", "name": name, "arguments": arguments}),
                RouteRole::ToolProviderV1,
                "runner-head-names",
                vec![],
            )
            .await;
            let text = String::from_utf8_lossy(&reply.body).to_string();
            assert_eq!(reply.header.ty, FrameType::Response, "{name}: {text}");
            assert!(!text.contains(errors::UNKNOWN_TOOL), "{name}: {text}");
            // A call the command core answers without dispatching (an
            // argument it refuses) is compared by its reply instead.
            let outcome = match LAST_DISPATCH.lock().unwrap().take() {
                Some(dispatch) => dispatch["command"].clone(),
                None => json!({"reply": text}),
            };
            outcomes.push(outcome);
        }
        assert_eq!(outcomes[0], outcomes[1], "{plugin}");
    }
}

#[tokio::test]
async fn plugin_completion_ack_tool_call_owns_tasks_and_stays_out_of_catalog() {
    use crate::bash_background::persistence::{
        create_task_layout, read_task_at, write_task_at, PersistedTask,
    };
    use crate::bash_background::{BgTaskStatus, TaskIdentity};

    let _guard = EXCHANGE_LOCK.lock().await;
    for plugin_harness in ["opencode", "pi"] {
        let principal = "direct";
        let (dir, root) = test_support::test_root("plugin-native-completion-ack");
        let ctx = test_support::test_ctx();
        let mut identity = test_support::route_identity_with_harness(
            &root,
            "ack-session",
            BindTrust::FirstParty,
            plugin_harness,
        );
        let data = Arc::get_mut(&mut identity.0).unwrap();
        data.role = RouteRole::ToolProviderV1;
        data.scope = Some(stamp("head"));
        if let AuthenticatedPrincipal::RouteBind { principal_id, .. } = &mut data.spawn_principal {
            *principal_id = Some(principal.into());
        }
        let storage = dir.path().join("tasks");
        let mut saved = Vec::new();
        for (task_id, session, task_principal, harness) in [
            (
                "bash-0000000000000001",
                "ack-session",
                principal,
                plugin_harness,
            ),
            (
                "bash-0000000000000002",
                "foreign-session",
                principal,
                plugin_harness,
            ),
            (
                "bash-0000000000000003",
                "ack-session",
                "reserved:broca",
                plugin_harness,
            ),
            (
                "bash-0000000000000004",
                "ack-session",
                principal,
                if plugin_harness == "pi" {
                    "opencode"
                } else {
                    "pi"
                },
            ),
        ] {
            let task = create_task_layout(&storage, session, task_id).unwrap();
            let mut metadata = PersistedTask::starting(
                task_id.into(),
                session.into(),
                "echo ack".into(),
                root.as_path().into(),
                Some(root.as_path().into()),
                None,
                true,
                false,
            );
            metadata.launching_identity = Some(TaskIdentity {
                principal: Some(task_principal.into()),
                harness: harness.into(),
                session: session.into(),
            });
            metadata.harness = Some(harness.into());
            metadata.mark_terminal(BgTaskStatus::Completed, Some(0), None);
            write_task_at(&task, &metadata).unwrap();
            ctx.bash_background()
                .replay_session(&storage, session)
                .unwrap();
            saved.push(task);
        }
        let metrics = Arc::new(DispatchPathMetrics::new());
        for preset in ["head", "worker", "reader"] {
            let reply = exchange_with_actor(
                json!({"op":"tool.catalog", "preset":preset}),
                identity.clone(),
                ctx.clone(),
                &metrics,
                |_, _| panic!("catalog must not dispatch"),
            )
            .await;
            let body: Value = serde_json::from_slice(&reply.body).unwrap();
            let tools = body["tools"].as_array().expect("catalog tools");
            assert!(!tools
                .iter()
                .any(|tool| tool["name"] == "bash_ack_completions"));
        }
        let reply = exchange_with_actor(
            json!({"op":"tool.call", "name":"bash_ack_completions", "arguments":{
                "session_id":"foreign-session",
                "task_ids":["bash-0000000000000001", "bash-0000000000000002", "bash-0000000000000003", "bash-0000000000000004", "bash-0000000000000099"]
            }}),
            identity.clone(), ctx.clone(), &metrics,
            |request, ctx| {
                assert_eq!(request.command, "bash_ack_completions");
                assert_eq!(request.session(), "ack-session");
                let response = crate::commands::bash_drain_completions::handle_ack(&request, ctx);
                assert_eq!(response.data["acked_task_ids"], json!(["bash-0000000000000001"]));
                assert_eq!(response.data["ignored_task_ids"], json!(["bash-0000000000000002", "bash-0000000000000003", "bash-0000000000000004", "bash-0000000000000099"]));
                response
            },
        ).await;
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(reply.header.ty, FrameType::Response, "{body}");
        assert_eq!(body["isError"], false, "{body}");
        for (index, task) in saved.iter().enumerate() {
            assert_eq!(read_task_at(task).unwrap().completion_delivered, index == 0);
        }
        assert!(admit(
            &serde_json::from_value(
                json!({"name":"bash_ack_completions", "arguments":{"task_ids":[]}})
            )
            .unwrap(),
            false,
            &[],
            true,
            "ack-session",
            false
        )
        .is_err());
        ctx.bash_background().detach();
    }
}

#[tokio::test]
async fn runner_completion_ack_tool_call_is_refused_before_dispatch() {
    let _guard = EXCHANGE_LOCK.lock().await;
    for (principal, harness) in [
        ("reserved:thalamus-harness", "opencode"),
        ("reserved:thalamus-harness", "pi"),
        ("reserved:broca", "broca"),
        ("direct", "runner"),
    ] {
        let (_dir, root) = test_support::test_root("runner-ack-refused");
        let mut identity = test_support::route_identity_with_harness(
            &root,
            "ack-session",
            BindTrust::FirstParty,
            harness,
        );
        let data = Arc::get_mut(&mut identity.0).unwrap();
        data.role = RouteRole::ToolProviderV1;
        if let AuthenticatedPrincipal::RouteBind { principal_id, .. } = &mut data.spawn_principal {
            *principal_id = Some(principal.into());
        }
        let reply = exchange_with_actor(
            json!({"op":"tool.call","name":"bash_ack_completions","arguments":{"task_ids":[]}}),
            identity,
            test_support::test_ctx(),
            &Arc::new(DispatchPathMetrics::new()),
            |_, _| panic!("runner ack must not reach the native handler"),
        )
        .await;
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(reply.header.ty, FrameType::Error);
        assert_eq!(body["code"], "completion_ack_unsupported");
    }
}

/// A context for `root` with hashline edit mode on and its aft.db in
/// `storage`. A second context made the same way stands for AFT after a
/// restart: it shares nothing with the first but the database file.
fn runner_head_ctx(root: &ProjectRootId, storage: &std::path::Path) -> Arc<AppContext> {
    let mut config = crate::config::Config::default();
    config.project_root = Some(root.as_path().into());
    config.storage_dir = Some(storage.into());
    config.hashline_enabled = true;
    let ctx = Arc::new(crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        config,
    ));
    ctx.set_db(Arc::new(std::sync::Mutex::new(
        crate::db::open(&storage.join("aft.db")).unwrap(),
    )));
    ctx
}

/// Runs the native `read` and hashline edit a runner head's calls reach,
/// and records every dispatched command in `LAST_DISPATCH`; any other
/// command is answered without running.
fn read_and_edit(request: RawRequest, ctx: &AppContext) -> Response {
    *LAST_DISPATCH.lock().unwrap() = Some(json!({"command": request.command}));
    match request.command.as_str() {
        "read" => crate::commands::read::handle_read(&request, ctx),
        "hashline_edit" => crate::commands::hashline::handle_edit(&request, ctx),
        _ => Response::success(request.id, json!({})),
    }
}

fn runner_head_fetch(model: &str) -> Value {
    json!({"op": "tool.catalog", "preset": "head", "params": {"model": {"provider": "example", "model": model}}})
}

/// The `edit` tool of a catalog reply.
fn served_edit(reply: &WriterFrame) -> Value {
    let answer: Value = serde_json::from_slice(&reply.body).unwrap();
    answer["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("{answer}"))
        .iter()
        .find(|tool| tool["name"] == "edit")
        .cloned()
        .unwrap_or(Value::Null)
}

/// Read `a.rs` as the runner head on `identity`, and return the hashline
/// header (`[path#TAG]`) the read minted, or `None` for an untagged read.
async fn head_read_tag(
    identity: &RouteIdentity,
    ctx: &Arc<AppContext>,
    metrics: &Arc<DispatchPathMetrics>,
) -> Option<String> {
    let reply = exchange_with_actor(
        json!({"op": "tool.call", "preset": "head", "name": "read", "arguments": {"path": "a.rs"}}),
        identity.clone(),
        ctx.clone(),
        metrics,
        read_and_edit,
    )
    .await;
    let text = String::from_utf8_lossy(&reply.body).to_string();
    assert_eq!(reply.header.ty, FrameType::Response, "{text}");
    assert!(text.contains("one"), "{text}");
    // Shown only when a test fails, to tell an untagged read from a
    // header this helper could not find.
    eprintln!("read reply: {text}");
    let tag_at = text.find("a.rs#")?;
    let start = text[..tag_at].rfind('[')?;
    let end = tag_at + text[tag_at..].find(']')? + 1;
    Some(text[start..end].to_string())
}

/// Send a hashline patch that replaces line 1 of `a.rs` under `header`
/// (`[path#TAG]`), and return the file's content afterwards.
async fn head_patch(
    identity: &RouteIdentity,
    ctx: &Arc<AppContext>,
    metrics: &Arc<DispatchPathMetrics>,
    root: &ProjectRootId,
    header: &str,
) -> String {
    LAST_DISPATCH.lock().unwrap().take();
    let patch = format!("{header}\nPUT 1:\n+changed\n");
    let reply = exchange_with_actor(
        json!({"op": "tool.call", "preset": "head", "name": "edit", "arguments": {"patch": patch}}),
        identity.clone(),
        ctx.clone(),
        metrics,
        read_and_edit,
    )
    .await;
    assert_eq!(
        reply.header.ty,
        FrameType::Response,
        "{}",
        String::from_utf8_lossy(&reply.body)
    );
    std::fs::read_to_string(root.as_path().join("a.rs")).unwrap()
}

/// After a hashline catalog, AFT restarts: a fresh context on the same
/// aft.db, with no binding and no catalog refetch. The head's `read` still
/// mints a tag and its hashline patch still applies.
#[tokio::test]
async fn a_runner_heads_hashline_mode_survives_an_aft_restart() {
    let _guard = EXCHANGE_LOCK.lock().await;
    let (_dir, root) = test_support::test_root("runner-head-restart");
    let storage = tempfile::tempdir().unwrap();
    std::fs::write(root.as_path().join("a.rs"), "one\ntwo\n").unwrap();
    let identity = head_route(&root, "restarted-head");
    let metrics = Arc::new(DispatchPathMetrics::new());
    {
        let ctx = runner_head_ctx(&root, storage.path());
        let reply = exchange_with_actor(
            runner_head_fetch("claude-opus-5-5"),
            identity.clone(),
            ctx,
            &metrics,
            read_and_edit,
        )
        .await;
        assert_eq!(
            served_edit(&reply)["input_schema"]["required"],
            json!(["patch"])
        );
    }
    let ctx = runner_head_ctx(&root, storage.path());
    assert!(ctx.hashline_bindings().is_empty());
    let tag = head_read_tag(&identity, &ctx, &metrics)
        .await
        .expect("the first read after a restart mints a tag");
    assert_eq!(
        head_patch(&identity, &ctx, &metrics, &root, &tag).await,
        "changed\ntwo\n"
    );
}

/// Closing the session's last route tears its hashline binding down (see
/// `teardown_installed_route`); Broca reopens the route without fetching
/// the catalog again. The reopened route's `read` mints a tag again and
/// its hashline patch applies.
#[tokio::test]
async fn a_runner_heads_hashline_mode_survives_a_route_close_and_reopen() {
    let _guard = EXCHANGE_LOCK.lock().await;
    let (_dir, root) = test_support::test_root("runner-head-reopen");
    let storage = tempfile::tempdir().unwrap();
    std::fs::write(root.as_path().join("a.rs"), "one\ntwo\n").unwrap();
    let session = "reopened-head";
    let ctx = runner_head_ctx(&root, storage.path());
    let metrics = Arc::new(DispatchPathMetrics::new());
    let route = head_route(&root, session);
    exchange_with_actor(
        runner_head_fetch("claude-opus-5-5"),
        route.clone(),
        ctx.clone(),
        &metrics,
        read_and_edit,
    )
    .await;
    assert!(head_read_tag(&route, &ctx, &metrics).await.is_some());
    drop(route);
    assert!(ctx.hashline_bindings().teardown(root.as_path(), session));
    let reopened = head_route(&root, session);
    let tag = head_read_tag(&reopened, &ctx, &metrics)
        .await
        .expect("the reopened route's read mints a tag");
    assert_eq!(
        head_patch(&reopened, &ctx, &metrics, &root, &tag).await,
        "changed\ntwo\n"
    );
}

/// A catalog fetched without the hashline arm after a hashline one (here,
/// for a GPT model, which is served no `edit`) records the standard mode:
/// the binding is turned off, `read` mints no tag, and a hashline patch is
/// refused, also after a restart.
#[tokio::test]
async fn a_catalog_without_hashline_after_a_hashline_one_turns_the_mode_off() {
    let _guard = EXCHANGE_LOCK.lock().await;
    let (_dir, root) = test_support::test_root("runner-head-mode-off");
    let storage = tempfile::tempdir().unwrap();
    std::fs::write(root.as_path().join("a.rs"), "one\ntwo\n").unwrap();
    let session = "switched-head";
    let identity = head_route(&root, session);
    let ctx = runner_head_ctx(&root, storage.path());
    let metrics = Arc::new(DispatchPathMetrics::new());
    for model in ["claude-opus-5-5", "gpt-5.5"] {
        exchange_with_actor(
            runner_head_fetch(model),
            identity.clone(),
            ctx.clone(),
            &metrics,
            read_and_edit,
        )
        .await;
    }
    assert!(!ctx
        .hashline_bindings()
        .peek(root.as_path(), session)
        .unwrap()
        .effective());
    for ctx in [ctx, runner_head_ctx(&root, storage.path())] {
        assert_eq!(head_read_tag(&identity, &ctx, &metrics).await, None);
        assert_eq!(
            head_patch(&identity, &ctx, &metrics, &root, "[a.rs#ABCD]").await,
            "one\ntwo\n"
        );
        assert_eq!(
            *LAST_DISPATCH.lock().unwrap(),
            None,
            "the patch reached dispatch"
        );
    }
}

/// A runner head whose catalog recorded no edit mode (one fetched before
/// modes were recorded, or never fetched) keeps the standard grammar:
/// `read` mints no tag, a hashline patch is refused before dispatch, and a
/// standard edit is dispatched as one.
#[tokio::test]
async fn a_runner_head_with_no_recorded_mode_uses_the_standard_grammar() {
    let _guard = EXCHANGE_LOCK.lock().await;
    let (_dir, root) = test_support::test_root("runner-head-no-record");
    let storage = tempfile::tempdir().unwrap();
    std::fs::write(root.as_path().join("a.rs"), "one\ntwo\n").unwrap();
    let identity = head_route(&root, "unrecorded-head");
    let ctx = runner_head_ctx(&root, storage.path());
    let metrics = Arc::new(DispatchPathMetrics::new());
    assert_eq!(head_read_tag(&identity, &ctx, &metrics).await, None);
    assert_eq!(
        head_patch(&identity, &ctx, &metrics, &root, "[a.rs#ABCD]").await,
        "one\ntwo\n"
    );
    assert_eq!(
        *LAST_DISPATCH.lock().unwrap(),
        None,
        "the patch reached dispatch"
    );
    let reply = exchange_with_actor(
        json!({"op": "tool.call", "preset": "head", "name": "edit", "arguments": {"path": "a.rs", "edits": [{"oldString": "one", "newString": "uno"}]}}),
        identity,
        ctx.clone(),
        &metrics,
        read_and_edit,
    )
    .await;
    assert_eq!(reply.header.ty, FrameType::Response);
    let dispatched = LAST_DISPATCH
        .lock()
        .unwrap()
        .take()
        .expect("a standard edit is dispatched");
    assert_ne!(dispatched["command"], "hashline_edit");
    assert!(ctx.hashline_bindings().is_empty());
}

#[tokio::test]
async fn catalog_bypasses_reads_configure_warmup_and_cold_builds() {
    let watchdog = Duration::from_secs(30);
    let (_dir, root) = test_support::test_root("catalog-pure-read");
    let (_heavy_dir, heavy_root) = test_support::test_root("catalog-cold-build");
    let executor = Arc::new(Executor::with_config(crate::executor::ExecutorConfig {
        pool_size: 6,
        read_cap: 1,
        actor_cap: 3,
        heavy_permits: 1,
        drr_quantum: 1,
    }));
    let ctx = test_support::test_ctx();
    ctx.mark_database_runtime_initializing_for_test();
    assert!(executor.register_actor(root.clone(), ctx.clone()));
    assert!(executor.register_actor(heavy_root.clone(), test_support::test_ctx()));
    let (heavy_started, started) = std::sync::mpsc::channel();
    let (release_heavy, heavy_release) = std::sync::mpsc::channel();
    let heavy = executor.submit_async(
        heavy_root,
        Lane::HeavyInit,
        "held-cold-build".into(),
        Box::new(move |_| {
            heavy_started.send(()).unwrap();
            let _ = heavy_release.recv();
            Response::success("heavy", json!({}))
        }),
    );
    started.recv_timeout(watchdog).expect("cold build started");
    let (tail_started, started) = std::sync::mpsc::channel();
    let (release_tail, tail_release) = std::sync::mpsc::channel();
    let tail = executor.submit_maintenance_async(
        root.clone(),
        Lane::MaintenanceCommit,
        "held-configure-warmup".into(),
        Box::new(move |_| {
            tail_started.send(()).unwrap();
            let _ = tail_release.recv();
            Response::success("tail", json!({}))
        }),
    );
    started
        .recv_timeout(watchdog)
        .expect("configure warmup started");
    let (read_started, started) = std::sync::mpsc::channel();
    let (release_read, read_release) = std::sync::mpsc::channel();
    let read = executor.submit_async(
        root.clone(),
        Lane::PureRead,
        "held-read".into(),
        Box::new(move |_| {
            read_started.send(()).unwrap();
            read_release.recv().unwrap();
            Response::success("read", json!({}))
        }),
    );
    started.recv_timeout(watchdog).expect("pure read started");
    let (writer, mut replies) = mpsc::channel(8);
    let frame = Frame::build(FrameType::Request, control_flags(), 41, 1, 7, vec![]).unwrap();
    // None of the holders is released until the real response arrives.
    // The watchdog only breaks a hang; it is not a catalog latency bound.
    let reply = tokio::time::timeout(watchdog, async {
        submit_provider_read(
            &writer,
            &frame,
            test_support::route_identity(&root, "catalog-session"),
            &executor,
            &Arc::default(),
            &Arc::new(DispatchPathMetrics::new()),
            "tool.catalog",
            json!({}),
            PhaseTrace::new(Instant::now()),
            test_support::test_request_meta(),
        )
        .await
        .unwrap();
        replies.recv().await
    })
    .await;
    let warmup_still_pending = ctx.database_runtime_pending("write");
    if reply.is_err() {
        eprintln!(
            "catalog timeout: dispatch={:?} running={:?}",
            executor.try_dispatch_liveness_snapshot(),
            executor.try_take_long_running_interactive_jobs(Duration::ZERO)
        );
    }
    // Release held work even on failure, so a regression cannot hang teardown.
    release_read.send(()).unwrap();
    release_tail.send(()).unwrap();
    release_heavy.send(()).unwrap();
    assert!(read.await.unwrap().success);
    assert!(tail.await.unwrap().success);
    assert!(heavy.await.unwrap().success);
    let reply = reply
        .expect("catalog must answer while index and warmup remain held")
        .unwrap();
    assert_eq!(reply.header.ty, FrameType::Response);
    let trace = reply
        .tool_response_trace
        .expect("tool.catalog replies must carry response timing");
    let now = Instant::now();
    let completed = trace
        .finish(now, now, now, reply.frame.body.len(), None)
        .expect("tool.catalog trace must have executor and writer timings");
    assert_eq!(completed.session, "catalog-session");
    assert!(warmup_still_pending);
    assert_eq!(executor.heavy_permits(), 1);
}

/// Sends `body` through the ledger edge, the frame loop's first stop for a
/// request on a bound route, over a route with a real `aft.db`. `None`
/// means the edge left the request to the ordinary tool-call handler.
async fn custody_exchange(
    body: Value,
    role: RouteRole,
    scope: Option<subc_protocol::scope::ScopeStamp>,
) -> Option<WriterFrame> {
    let (dir, root) = test_support::test_root("custody-ops");
    let ctx = test_support::test_ctx();
    ctx.set_db(Arc::new(std::sync::Mutex::new(
        crate::db::open(&dir.path().join("aft.db")).unwrap(),
    )));
    let mut identity = test_support::route_identity(&root, "session");
    let data = Arc::get_mut(&mut identity.0).unwrap();
    data.role = role;
    data.scope = scope;
    let executor = Arc::new(Executor::new());
    assert!(executor.register_actor(root, ctx));
    let routes = HashMap::from([(route_key(41, 1), identity)]);
    let (edge, _ready) = LedgerEdge::new();
    let decoded = DecodedFrame {
        parsed_body: Default::default(),
        confinement: None,
        launch_restore: None,
        codemode_policies: None,
        frame: Frame::build(
            FrameType::Request,
            control_flags(),
            41,
            1,
            7,
            serde_json::to_vec(&body).unwrap(),
        )
        .unwrap(),
        phase_trace: PhaseTrace::new(Instant::now()),
    };
    let (writer, mut replies) = mpsc::channel(8);
    edge.defer(
        decoded,
        &routes,
        &executor,
        &writer,
        &Arc::new(DispatchPathMetrics::new()),
    )
    .ok()?;
    let reply = tokio::time::timeout(Duration::from_secs(5), replies.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reply.header.corr, 7);
    Some(reply)
}

#[tokio::test]
async fn unscoped_v1_route_runs_plain_calls_and_serves_custody_ops() {
    // A route the daemon stamped with no scope may run plain calls; the
    // conformance suite runs its plain cases on such a route. The custody
    // ops are served on it too: a withdraw there looks up the record keyed
    // on the route's own principal (the principal that raised the call),
    // and late results go to the route's principal as custodian.
    let _guard = EXCHANGE_LOCK.lock().await;
    ACTIONS.store(0, Ordering::SeqCst);
    let reply = exchange_with_scope(
        json!({"name":"grep", "arguments":{"pattern":"x"}}),
        RouteRole::ToolProviderV1,
        "session",
        vec![],
        None,
    )
    .await;
    assert_eq!(reply.header.ty, FrameType::Response);
    assert_eq!(ACTIONS.load(Ordering::SeqCst), 1);
    let withdraw = custody_exchange(
        json!({"name":"tool.withdraw", "arguments":{"call_key":"key"}}),
        RouteRole::ToolProviderV1,
        None,
    )
    .await
    .expect("v1 routes serve tool.withdraw");
    assert_eq!(withdraw.header.ty, FrameType::Response);
    assert_eq!(
        serde_json::from_slice::<Value>(&withdraw.body).unwrap(),
        json!({"answer": "unknown_call"})
    );
    let page = custody_exchange(
        json!({"name":"late_results", "arguments":{"since":null}}),
        RouteRole::ToolProviderV1,
        None,
    )
    .await
    .expect("v1 routes serve late_results");
    assert_eq!(page.header.ty, FrameType::Response);
    let page: Value = serde_json::from_slice(&page.body).unwrap();
    assert_eq!(page["entries"], json!([]));
    assert_eq!(page["more"], false);
    assert_eq!(
        page["cursor"],
        json!({"provider_incarnation": crate::db::call_ledger::provider_incarnation(), "seq": 0})
    );
    let malformed = custody_exchange(
        json!({"name":"late_results.ack", "arguments":{"through":"cursor"}}),
        RouteRole::ToolProviderV1,
        None,
    )
    .await
    .expect("v1 routes serve late_results.ack");
    let error = error_body(&malformed);
    assert_eq!(error.code, "invalid_request");
    assert_eq!(error.detail.unwrap()["field"], "arguments");
    assert_eq!(ACTIONS.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn runner_late_results_are_slim_but_the_ledger_stays_complete() {
    use crate::db::call_ledger::{self as ledger, Key, RecordedFrame, ScopeIdentity, State};
    for principal in ["reserved:broca", "reserved:thalamus-harness"] {
        for tool_result_body in [false, true] {
            let (dir, root) = test_support::test_root("runner-late-results");
            let db = Arc::new(std::sync::Mutex::new(
                crate::db::open(&dir.path().join("aft.db")).unwrap(),
            ));
            let result = ToolCallResult {
                text: "Edited fixture.rs".into(),
                response: Response::success(
                    "edit-id",
                    json!({
                        "metadata": {"diff": "--- a/fixture.rs\n+++ b/fixture.rs\n-old\n+new\n"},
                        "path": "fixture.rs",
                        "output": "internal output", "output_preview": "internal output",
                    }),
                ),
            };
            let mut native = build_tool_response_frame(
                PROTOCOL_VERSION,
                route_key(41, 1),
                7,
                control_flags(),
                &result,
                wire::ToolResponsePolicy::for_retention(),
            )
            .unwrap();
            let legacy = RecordedFrame {
                ty: FrameType::Response,
                body: native.frame.body.clone(),
            };
            let source = native.tool_result_source_for_retention().unwrap().unwrap();
            let full = project_held_ledger_result(&legacy, Some(&source), true)
                .unwrap()
                .body;
            let held = consent::held_frame(PROTOCOL_VERSION, route_key(41, 1), 7, control_flags())
                .unwrap();
            let held_body: Value = serde_json::from_slice(&held.body).unwrap();
            assert_eq!(held_body["held"]["reason"], "consent");
            assert_eq!(held_body["content"][0]["text"], "");
            assert!(
                held_body.get("structuredContent").is_none() && held_body.get("isError").is_none()
            );
            let key = Key {
                carrier: principal.into(),
                call_key: "late-edit".into(),
            };
            let scope = ScopeIdentity {
                owner: principal.into(),
                scope_ref: "work".into(),
                scope_epoch: 1,
            };
            {
                let conn = db.lock().unwrap();
                ledger::admit(&conn, &key, "digest", Some(&scope), State::DispatchStarted).unwrap();
                assert!(ledger::hold_permission(&conn, &key, &held.body, true).unwrap());
                assert!(
                    ledger::record_running_update(&conn, &key, "approval", ledger::now_ms())
                        .unwrap()
                );
                assert!(
                    ledger::transition(&conn, &key, State::Prepared, State::DispatchStarted)
                        .unwrap()
                );
                ledger::settle_with_tool_result_source(
                    &conn,
                    &key,
                    &RecordedFrame {
                        ty: FrameType::Response,
                        body: full.clone(),
                    },
                    "ok",
                    None,
                    ledger::now_ms(),
                    Some(&source),
                )
                .unwrap();
            }
            let ctx = test_support::test_ctx();
            ctx.set_db(db.clone());
            let executor = Arc::new(Executor::new());
            assert!(executor.register_actor(root.clone(), ctx.clone()));
            let mut identity = test_support::route_identity(&root, "runner");
            let data = Arc::get_mut(&mut identity.0).unwrap();
            data.role = RouteRole::ToolProviderV1;
            data.tool_result_body = tool_result_body;
            data.held_reply = tool_result_body;
            data.held_update = tool_result_body;
            data.scope = Some(serde_json::from_value(json!({
                "owner": {"kind":"reserved", "module_id":principal.strip_prefix("reserved:").unwrap()},
                "ref":scope.scope_ref, "scope_epoch":scope.scope_epoch,
                "kind":"head", "owner_authorized":true,
            })).unwrap());
            let AuthenticatedPrincipal::RouteBind { principal_id, .. } = &mut data.spawn_principal
            else {
                unreachable!()
            };
            *principal_id = Some(principal.into());
            let routes = HashMap::from([(route_key(41, 1), identity)]);
            let (edge, _ready) = LedgerEdge::new();
            for body in [
                json!({"name":"late_results", "arguments":{"since":null}}),
                json!({"name":"tool.withdraw", "arguments":{"call_key":"late-edit"}}),
            ] {
                let decoded = DecodedFrame {
                    parsed_body: Default::default(),
                    confinement: None,
                    launch_restore: None,
                    codemode_policies: None,
                    frame: Frame::build(
                        FrameType::Request,
                        control_flags(),
                        41,
                        1,
                        7,
                        serde_json::to_vec(&body).unwrap(),
                    )
                    .unwrap(),
                    phase_trace: PhaseTrace::new(Instant::now()),
                };
                let (writer, mut replies) = mpsc::channel(8);
                edge.defer(
                    decoded,
                    &routes,
                    &executor,
                    &writer,
                    &Arc::new(DispatchPathMetrics::new()),
                )
                .ok()
                .expect("v1 route serves custody operations");
                let reply = tokio::time::timeout(Duration::from_secs(5), replies.recv())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    reply.header.ty,
                    FrameType::Response,
                    "{}",
                    String::from_utf8_lossy(&reply.body)
                );
                let reply: Value = serde_json::from_slice(&reply.body).unwrap();
                let delivered = if body["name"] == "late_results" {
                    let entries = reply["entries"].as_array().unwrap();
                    assert_eq!(entries.len(), if tool_result_body { 2 } else { 1 });
                    if tool_result_body {
                        assert_eq!(entries[0]["kind"], "held");
                        assert_eq!(entries[0]["held"], json!({"reason":"running"}));
                        assert!(
                            entries[0].get("result").is_none()
                                && entries[0].get("structuredContent").is_none()
                        );
                    }
                    &entries.last().unwrap()["result"]
                } else {
                    assert_eq!(reply["answer"], "completed");
                    &reply["result"]
                };
                assert_eq!(
                    delivered,
                    &json!({"content":[{"type":"text","text":"Edited fixture.rs"}], "isError":false})
                );
            }
            let row = ledger::get_for_replay(&db.lock().unwrap(), &key)
                .unwrap()
                .unwrap();
            assert_eq!(row.tool_result_source.as_deref(), Some(source.as_slice()));
            assert_eq!(row.frame.unwrap().body, full);
            let entry: Value = serde_json::from_str(row.late_entry.as_deref().unwrap()).unwrap();
            assert_eq!(
                entry["result"]["structuredContent"]["metadata"]["diff"],
                result.response.data["metadata"]["diff"]
            );
            ctx.clear_db();
            executor.remove_actor(&root);
        }
    }
}

/// Legacy routes keep refusing the custody ops by name: the ledger edge
/// leaves them to the tool-call handler, which answers
/// `unsupported_operation` without dispatching anything.
#[tokio::test]
async fn legacy_routes_refuse_custody_ops_by_name() {
    let _guard = EXCHANGE_LOCK.lock().await;
    ACTIONS.store(0, Ordering::SeqCst);
    for body in [
        json!({"name":"tool.withdraw", "arguments":{"call_key":"key"}}),
        json!({"name":"late_results", "arguments":{"since":null}}),
        json!({"name":"late_results.ack", "arguments":{"through":{"provider_incarnation":"x","seq":0}}}),
    ] {
        for scope in [None, Some(stamp("head"))] {
            assert!(
                custody_exchange(body.clone(), RouteRole::Legacy, scope.clone())
                    .await
                    .is_none(),
                "{body}"
            );
            let reply =
                exchange_with_scope(body.clone(), RouteRole::Legacy, "session", vec![], scope)
                    .await;
            assert_eq!(error_body(&reply).code, "unsupported_operation", "{body}");
        }
    }
    assert_eq!(ACTIONS.load(Ordering::SeqCst), 0);
}

fn stamp(kind: &str) -> subc_protocol::scope::ScopeStamp {
    serde_json::from_value(json!({"owner": {"kind": "direct"}, "ref": "scope", "scope_epoch": 1, "kind": kind, "owner_authorized": true})).unwrap()
}

/// A scoped worker route on its own project and aft.db, with `pin.rs` in
/// the project. The temporary directories must outlive the route.
fn worker_route(
    role: RouteRole,
    call_mode: subc_protocol::call_mode::CallMode,
) -> (
    tempfile::TempDir,
    tempfile::TempDir,
    Arc<AppContext>,
    RouteIdentity,
) {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let root = project.path().canonicalize().unwrap();
    std::fs::write(root.join("pin.rs"), "pub fn pinned_symbol() {}\n").unwrap();
    let ctx = Arc::new(crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        crate::config::Config {
            project_root: Some(root.clone()),
            storage_dir: Some(storage.path().into()),
            restrict_to_project_root: false,
            ..Default::default()
        },
    ));
    ctx.set_db(Arc::new(std::sync::Mutex::new(
        crate::db::open(&storage.path().join("aft.db")).unwrap(),
    )));
    let identity = RouteIdentity::new(Arc::new(RouteIdentityData {
        output_scope: Default::default(),
        root: ProjectRootId::from_path(&root).unwrap(),
        project_root: root.clone(),
        harness: "runner".into(),
        session: "designer".into(),
        role,
        trust: BindTrust::FirstParty,
        spawn_principal: AuthenticatedPrincipal::RouteBind {
            trust: PrincipalTrust::FirstParty,
            route_channel: 41,
            route_epoch: 1,
            project_root: root.clone(),
            harness: "runner".into(),
            session_id: "designer".into(),
            principal_id: Some("reserved:broca".into()),
        },
        consumer_elicitation_capable: false,
        held_reply: false,
        held_update: false,
        call_keepalive: false,
        call_yield: false,
        held_release: false,
        tool_result_body: false,
        disabled_tools: Arc::new(vec![]),
        scope: Some(stamp("worker")),
        run_scope: std::sync::OnceLock::new(),
        call_mode,
        made_tool_call: AtomicBool::new(false),
        run_owner: None,
    }));
    (project, storage, ctx, identity)
}

#[cfg(unix)]
#[tokio::test]
async fn direct_edit_carries_worker_and_untrusted_tool_policy_without_jailing_shared_services() {
    use crate::config::SandboxMode;
    let _guard = EXCHANGE_LOCK.lock().await;
    fn command_mode(policy: &crate::sandbox_spawn::ToolLaunchPolicy) -> String {
        let command = policy
            .command(std::ffi::OsStr::new("formatter-probe"), &[])
            .unwrap();
        if command.get_args().next() == Some(std::ffi::OsStr::new("sandbox-launch")) {
            let profile: crate::sandbox_profile::SandboxProfile =
                serde_json::from_str(command.get_args().nth(2).unwrap().to_str().unwrap()).unwrap();
            profile.mode.to_string()
        } else {
            "off".into()
        }
    }
    fn observe(request: RawRequest, ctx: &AppContext) -> Response {
        let policy = crate::sandbox_spawn::ToolLaunchPolicy::for_request(ctx);
        let mode = command_mode(&policy);
        // LSP startup and other shared services see the original scopes,
        // not the formatter's per-call principal or worker jail.
        assert!(!crate::sandbox_spawn::worker_jail_active());
        assert_eq!(
            crate::sandbox_spawn::current_authenticated_principal(),
            AuthenticatedPrincipal::FirstParty
        );
        Response::success(request.id, json!({"tool_mode": mode}))
    }
    for (worker_mode, untrusted) in [
        (SandboxMode::Off, false),
        (SandboxMode::Standard, false),
        (SandboxMode::Strict, false),
        (SandboxMode::Standard, true),
    ] {
        let (_project, storage, ctx, mut identity) = worker_route(
            RouteRole::ToolProviderV1,
            subc_protocol::call_mode::CallMode::Classic,
        );
        let operator_binary = storage.path().join("operator-aft");
        std::fs::write(&operator_binary, "operator executable fixture").unwrap();
        let _launcher =
            aft_engine::test_bridge::bash_remote::sandbox_spawn::install_sandbox_launcher_for_test(
                &identity.project_root,
                operator_binary.clone(),
            );
        ctx.update_config(|config| {
            config.gh_shim.binary_path = Some(operator_binary);
            config.sandbox.profile.head = if worker_mode == SandboxMode::Off {
                SandboxMode::Strict
            } else {
                SandboxMode::Off
            };
            config.sandbox.profile.worker = worker_mode;
        });
        let data = Arc::get_mut(&mut identity.0).unwrap();
        let mut scope = stamp("worker");
        scope.owner = Principal::Reserved {
            module_id: "prefrontal".into(),
        };
        data.scope = Some(scope);
        if untrusted {
            data.trust = BindTrust::Untrusted;
            if let AuthenticatedPrincipal::RouteBind { trust, .. } = &mut data.spawn_principal {
                *trust = PrincipalTrust::Untrusted;
            }
        }
        assert!(super::super::access_grants::alfonso_worker(&identity));
        let expected = if untrusted {
            SandboxMode::Strict
        } else {
            worker_mode
        };
        let run = PlainToolRun {
            progress: None,
            speech_seed: None,
            bare_name: "write".into(),
            arguments: json!({"path": "pin.rs", "content": "pub fn edited() {}\n"}),
            format_context: Default::default(),
            tool_call_context: ToolCallContext {
                project_root: identity.project_root.clone(),
                session_id: Some(identity.session.clone()),
                request_id: "tool-policy-dispatch".into(),
                diagnostics_on_edit: false,
                preview: false,
                edit_slot_survives: None,
                report_registration_downgrade: false,
                standard_edit_grammar: true,
                head_catalog_key: None,
                disabled_tools: None,
                worker_session: true,
                host_tool_names: None,
            },
            dispatch: observe,
            bind_trust: identity.trust,
            identity,
            request_id: "tool-policy-dispatch".into(),
            ledger_key: None,
            io_budget: crate::bounded_io::Budget::after(Duration::from_secs(30)),
            approved_io_window: None,
            reply_deadline: Instant::now() + Duration::from_secs(30),
        };
        let (done, completion) = oneshot::channel();
        let job = run.job(
            crate::access_policy::AskRoute::Lowered,
            PhaseTrace::new(Instant::now()),
            done,
        );
        let reads = usize::from(
            expected == SandboxMode::Strict
                || (expected == SandboxMode::Standard && !cfg!(target_os = "linux")),
        );
        crate::worker_jail_canary::with_test_preparation_home(storage.path(), reads, || {
            let response = job(&ctx);
            assert_eq!(
                response.data["tool_mode"],
                expected.to_string(),
                "{}",
                response.data
            );
        });
        completion.await.unwrap();
        // A later standalone/head request must not inherit the worker policy.
        let head = crate::sandbox_spawn::ToolLaunchPolicy::for_request(&ctx);
        assert_eq!(
            command_mode(&head),
            ctx.config().sandbox.profile.head.to_string()
        );
    }
}

/// Building a worker's formatter launch policy creates a private task
/// directory and a full sandbox profile, which used to happen before
/// dispatch on every mutating worker call. Calls that launch no formatter
/// or checker must not build it at all; a call that launches tools builds
/// it once and shares it across its commands; and a policy that cannot be
/// built refuses with exactly the text it gave when it was built up front.
#[cfg(unix)]
#[tokio::test]
async fn worker_edit_builds_tool_launch_policy_only_when_a_tool_launches() {
    use crate::sandbox_spawn::{SandboxTaskKind, ToolLaunchPolicy};
    let _guard = EXCHANGE_LOCK.lock().await;
    /// Content `launch` makes the call build a formatter command and,
    /// through a second policy handle, a checker command (building a
    /// command is what resolves the policy); any other content builds no
    /// tool command.
    fn observe(request: RawRequest, ctx: &AppContext) -> Response {
        let policy = ToolLaunchPolicy::for_request(ctx);
        if request.params["content"].as_str() != Some("launch") {
            return Response::success(request.id, json!({"launched": false}));
        }
        let formatter = policy
            .command(std::ffi::OsStr::new("formatter-probe"), &[])
            .map(|_| ());
        let nested = ToolLaunchPolicy::for_request(ctx);
        let checker = nested
            .command(std::ffi::OsStr::new("checker-probe"), &[])
            .map(|_| ());
        match (formatter, checker) {
            (Ok(()), Ok(())) => Response::success(request.id, json!({"launched": true})),
            (Err(formatter), Err(checker)) => {
                assert_eq!(formatter, checker);
                Response::success(request.id, json!({"refusal": formatter}))
            }
            other => panic!("one call's tools must share one policy: {other:?}"),
        }
    }
    let (_project, storage, ctx, mut identity) = worker_route(
        RouteRole::ToolProviderV1,
        subc_protocol::call_mode::CallMode::Classic,
    );
    let operator_binary = storage.path().join("operator-aft");
    std::fs::write(&operator_binary, "operator executable fixture").unwrap();
    let _launcher =
        aft_engine::test_bridge::bash_remote::sandbox_spawn::install_sandbox_launcher_for_test(
            &identity.project_root,
            operator_binary.clone(),
        );
    ctx.update_config(|config| {
        config.gh_shim.binary_path = Some(operator_binary);
        config.sandbox.profile.worker = crate::config::SandboxMode::Standard;
    });
    let data = Arc::get_mut(&mut identity.0).unwrap();
    let mut scope = stamp("worker");
    scope.owner = Principal::Reserved {
        module_id: "prefrontal".into(),
    };
    data.scope = Some(scope);
    assert!(super::super::access_grants::alfonso_worker(&identity));
    let root = identity.project_root.clone();
    crate::sandbox_spawn::install_sandbox_spawn_test_seam(root.clone());
    let tool_policy_builds = || {
        crate::sandbox_spawn::sandbox_spawn_test_observations(&root)
            .into_iter()
            .filter(|observation| observation.task_kind == SandboxTaskKind::ExternalTool)
            .count()
    };
    let call = |content: &str, profile_reads: usize| -> Value {
        let run = PlainToolRun {
            progress: None,
            speech_seed: None,
            bare_name: "write".into(),
            arguments: json!({"path": "pin.rs", "content": content}),
            format_context: Default::default(),
            tool_call_context: ToolCallContext {
                project_root: identity.project_root.clone(),
                session_id: Some(identity.session.clone()),
                request_id: "tool-policy-lazy".into(),
                diagnostics_on_edit: false,
                preview: false,
                edit_slot_survives: None,
                report_registration_downgrade: false,
                standard_edit_grammar: true,
                head_catalog_key: None,
                disabled_tools: None,
                worker_session: true,
                host_tool_names: None,
            },
            dispatch: observe,
            bind_trust: identity.trust,
            identity: identity.clone(),
            request_id: "tool-policy-lazy".into(),
            ledger_key: None,
            io_budget: crate::bounded_io::Budget::after(Duration::from_secs(30)),
            approved_io_window: None,
            reply_deadline: Instant::now() + Duration::from_secs(30),
        };
        let (done, _completion) = oneshot::channel();
        let job = run.job(
            crate::access_policy::AskRoute::Lowered,
            PhaseTrace::new(Instant::now()),
            done,
        );
        // A call that launches nothing must not prepare the account-home
        // marker on Seatbelt. Linux Standard leaves it to the launcher.
        crate::worker_jail_canary::with_test_preparation_home(storage.path(), profile_reads, || {
            job(&ctx).data
        })
    };
    let standard_profile_reads = usize::from(!cfg!(target_os = "linux"));

    for _ in 0..5 {
        let data = call("pub fn edited() {}\n", 0);
        assert_eq!(data["launched"], false, "{data}");
    }
    assert_eq!(
        tool_policy_builds(),
        0,
        "worker calls that launch no tool must not build a launch policy"
    );

    let data = call("launch", standard_profile_reads);
    assert_eq!(data["launched"], true, "{data}");
    assert_eq!(
        tool_policy_builds(),
        1,
        "one call's formatter and checker must share one launch policy"
    );

    // A file where the task directories belong makes the policy's private
    // tool directory impossible to create, so the policy refuses.
    let task_root = storage.path().join("bash-tasks");
    if task_root.is_dir() {
        std::fs::remove_dir_all(&task_root).unwrap();
    }
    std::fs::write(&task_root, "not a directory").unwrap();
    let data = call("launch", 0);
    let built_up_front = crate::sandbox_spawn::with_authenticated_principal(
        identity.spawn_principal.clone(),
        || {
            crate::sandbox_spawn::with_worker_jail(true, || {
                crate::log_ctx::with_session(Some(identity.session.clone()), || {
                    ToolLaunchPolicy::resolve(&ctx)
                })
            })
        },
    );
    let expected = built_up_front
        .command(std::ffi::OsStr::new("formatter-probe"), &[])
        .map(|_| ())
        .unwrap_err();
    assert!(
        expected.starts_with("sandbox_unavailable: failed to allocate a private tool directory"),
        "{expected}"
    );
    assert_eq!(data["refusal"], expected, "{data}");
    crate::sandbox_spawn::clear_sandbox_spawn_test_seam(&root);
}

/// Fetch the worker catalog with `confine: "root"`, which saves the fence.
async fn confine_route(
    identity: &RouteIdentity,
    ctx: &Arc<AppContext>,
    metrics: &Arc<DispatchPathMetrics>,
) {
    let reply = exchange_with_actor(
        json!({"op":"tool.catalog","preset":"worker","params":{"confine":"root"}}),
        identity.clone(),
        ctx.clone(),
        metrics,
        |_, _| panic!("catalog reached file dispatch"),
    )
    .await;
    assert_eq!(reply.header.ty, FrameType::Response);
    let catalog: Value = serde_json::from_slice(&reply.body).unwrap();
    let names = catalog["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(names, ["read", "grep", "glob", "aft_outline"]);
}

#[tokio::test]
async fn confined_route_dispatch_uses_saved_policy_and_public_outline_name() {
    let _guard = EXCHANGE_LOCK.lock().await;
    let (_project, _storage, ctx, identity) = worker_route(
        RouteRole::ToolProviderV1,
        subc_protocol::call_mode::CallMode::Classic,
    );
    let metrics = Arc::new(DispatchPathMetrics::new());
    confine_route(&identity, &ctx, &metrics).await;
    let reply = exchange_with_actor(json!({"op":"tool.call", "preset":"worker", "name":"aft_outline", "arguments":{"target":"pin.rs"}}), identity.clone(), ctx.clone(), &metrics, |request, ctx| {
        assert_eq!(request.command, "outline");
        assert!(ctx.request_force_restrict(&request.id));
        crate::commands::outline::handle_outline(&request, ctx)
    }).await;
    assert_eq!(reply.header.ty, FrameType::Response);
    let result: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(result["isError"], false, "{result}");
    assert!(result.get("structuredContent").is_none(), "{result}");
    assert!(String::from_utf8_lossy(&reply.body).contains("pinned_symbol"));
    for name in ["bash", "inspect", "write"] {
        let reply = exchange_with_actor(
            json!({"op":"tool.call", "preset":"head", "name":name,"arguments":{}}),
            identity.clone(),
            ctx.clone(),
            &metrics,
            |_, _| panic!("unoffered tool reached dispatch"),
        )
        .await;
        assert_eq!(error_body(&reply).code, "tool_not_offered_confined");
    }
}

/// A confined catalog offers outline as `aft_outline` on legacy routes
/// too. Every route kind and call mode must accept that offered name and
/// dispatch the internal `outline` command, while an unconfined worker,
/// whose catalog never offered `aft_outline`, is still refused it.
#[tokio::test]
async fn confined_public_outline_name_runs_on_every_route_and_call_mode() {
    use subc_protocol::call_mode::CallMode;
    let _guard = EXCHANGE_LOCK.lock().await;
    for role in [RouteRole::Legacy, RouteRole::ToolProviderV1] {
        for mode in [CallMode::Classic, CallMode::Codemode, CallMode::Flow] {
            let label = format!("{role:?} {mode:?}");
            let (_project, _storage, ctx, identity) = worker_route(role, mode.clone());
            let metrics = Arc::new(DispatchPathMetrics::new());
            let mut body =
                json!({"preset":"worker", "name":"aft_outline", "arguments":{"target":"pin.rs"}});
            if role == RouteRole::ToolProviderV1 {
                body["op"] = json!("tool.call");
            }
            ACTIONS.store(0, Ordering::SeqCst);
            let reply = exchange_with_actor(
                body.clone(),
                identity.clone(),
                ctx.clone(),
                &metrics,
                |request, _| {
                    ACTIONS.fetch_add(1, Ordering::SeqCst);
                    Response::success(request.id, json!({}))
                },
            )
            .await;
            let text = String::from_utf8_lossy(&reply.body);
            assert_eq!(
                ACTIONS.load(Ordering::SeqCst),
                0,
                "{label} unconfined: {text}"
            );
            assert!(
                text.contains("unknown_tool") || text.contains("call_mode_unsupported"),
                "{label} unconfined: {text}"
            );

            confine_route(&identity, &ctx, &metrics).await;
            let reply = exchange_with_actor(
                body,
                identity.clone(),
                ctx.clone(),
                &metrics,
                |request, ctx| {
                    assert_eq!(request.command, "outline");
                    assert!(ctx.request_force_restrict(&request.id));
                    crate::commands::outline::handle_outline(&request, ctx)
                },
            )
            .await;
            let text = String::from_utf8_lossy(&reply.body);
            assert_eq!(reply.header.ty, FrameType::Response, "{label}: {text}");
            assert!(text.contains("pinned_symbol"), "{label}: {text}");
        }
    }
}

fn error_body(reply: &WriterFrame) -> subc_protocol::ErrorBody {
    assert_eq!(reply.header.ty, FrameType::Error);
    serde_json::from_slice(&reply.body).unwrap()
}

fn presets_health(metrics: &DispatchPathMetrics) -> Value {
    metrics.snapshot(&HashMap::new())["tool_call_presets"].clone()
}

/// Both route kinds, with and without a preset, through the real tool-call
/// handler: a missing preset gets `head` on an unscoped route and is
/// refused by name before dispatch on a scoped one, on legacy and v1
/// routes alike.
#[tokio::test]
async fn missing_preset_is_head_unscoped_and_refused_scoped() {
    let _guard = EXCHANGE_LOCK.lock().await;
    for role in [RouteRole::Legacy, RouteRole::ToolProviderV1] {
        for preset in [None, Some("head"), Some("worker")] {
            for scope in [None, Some(stamp("worker")), Some(stamp("head"))] {
                ACTIONS.store(0, Ordering::SeqCst);
                let scoped = scope.is_some();
                let mut body = json!({"name": "grep", "arguments": {"pattern":"x"}});
                if let Some(preset) = preset {
                    body["preset"] = json!(preset);
                }
                let metrics = Arc::new(DispatchPathMetrics::new());
                let reply =
                    exchange_with_metrics(body, role, "session", vec![], scope, &metrics).await;
                let label = format!("{role:?} preset={preset:?} scoped={scoped}");
                if scoped && preset.is_none() {
                    let error = error_body(&reply);
                    assert_eq!(error.code, "invalid_request", "{label}");
                    assert_eq!(error.detail.unwrap()["field"], "preset", "{label}");
                    assert_eq!(ACTIONS.load(Ordering::SeqCst), 0, "{label} dispatched");
                } else {
                    assert_eq!(reply.header.ty, FrameType::Response, "{label}");
                    assert_eq!(ACTIONS.load(Ordering::SeqCst), 1, "{label}");
                }
                let health = presets_health(&metrics);
                let presetless = u64::from(!scoped && preset.is_none());
                assert_eq!(
                    health["tool_calls_without_preset"]["total"], presetless,
                    "{label}: {health}"
                );
                if presetless == 1 {
                    assert_eq!(
                        health["tool_calls_without_preset"]["by_harness"]["runner"],
                        1
                    );
                }
                assert_eq!(
                    health["scoped_routes_with_tool_calls"],
                    u64::from(scoped),
                    "{label}: {health}"
                );
            }
        }
    }
}

/// The AFT plugins name `head` or `worker` on every call (the bridge's
/// `callPresetFor`), so a plugin route that the daemon stamped with a
/// scope keeps serving them; only a call that names no preset is refused.
#[tokio::test]
async fn scoped_plugin_style_calls_naming_a_preset_are_served() {
    let _guard = EXCHANGE_LOCK.lock().await;
    for (body, worker) in [
        (
            json!({"name": "status", "arguments": {}, "preset": "head"}),
            false,
        ),
        (
            json!({"name": "status", "arguments": {}, "preset": "worker", "worker_session": true}),
            true,
        ),
    ] {
        ACTIONS.store(0, Ordering::SeqCst);
        WORKER_ACTIONS.store(0, Ordering::SeqCst);
        let reply = exchange_with_scope(
            body.clone(),
            RouteRole::Legacy,
            "session",
            vec![],
            Some(stamp("head")),
        )
        .await;
        assert_eq!(reply.header.ty, FrameType::Response, "{body}");
        assert_eq!(ACTIONS.load(Ordering::SeqCst), 1, "{body}");
        assert_eq!(
            WORKER_ACTIONS.load(Ordering::SeqCst),
            usize::from(worker),
            "{body}"
        );
    }
}

#[tokio::test]
async fn call_presets_refuse_unknown_names_and_reader_tools_on_every_route() {
    let _guard = EXCHANGE_LOCK.lock().await;
    for role in [RouteRole::Legacy, RouteRole::ToolProviderV1] {
        for scope in [None, Some(stamp("worker"))] {
            ACTIONS.store(0, Ordering::SeqCst);
            let label = format!("{role:?} scoped={}", scope.is_some());
            let unknown = error_body(
                &exchange_with_scope(
                    json!({"name": "write", "arguments": {}, "preset": "main"}),
                    role,
                    "session",
                    vec![],
                    scope.clone(),
                )
                .await,
            );
            assert_eq!(unknown.code, "invalid_request", "{label}");
            assert_eq!(unknown.detail.unwrap()["field"], "preset", "{label}");
            assert!(
                unknown.message.contains("\"main\""),
                "{label}: {}",
                unknown.message
            );
            let refused = error_body(
                &exchange_with_scope(
                    json!({"name": "write", "arguments": {}, "preset": "reader"}),
                    role,
                    "session",
                    vec![],
                    scope.clone(),
                )
                .await,
            );
            assert_eq!(refused.code, "unknown_tool", "{label}");
            let detail = refused.detail.unwrap();
            assert_eq!(detail["tool"], "write", "{label}");
            assert_eq!(detail["preset"], "reader", "{label}");
            assert_eq!(ACTIONS.load(Ordering::SeqCst), 0, "{label} dispatched");
            let reply = exchange_with_scope(
                json!({"name": "glob", "arguments": {"pattern": "*.none"}, "preset": "reader"}),
                role,
                "session",
                vec![],
                scope,
            )
            .await;
            assert_eq!(reply.header.ty, FrameType::Response, "{label}");
        }
    }
}

/// A legacy call with no preset reaches dispatch exactly as before presets
/// existed: the same request, with the plugins' worker flag still the only
/// thing that makes it a worker.
#[tokio::test]
async fn presetless_legacy_calls_dispatch_byte_identically() {
    let _guard = EXCHANGE_LOCK.lock().await;
    for flag in [false, true] {
        ACTIONS.store(0, Ordering::SeqCst);
        WORKER_ACTIONS.store(0, Ordering::SeqCst);
        LAST_DISPATCH.lock().unwrap().take();
        let mut body = json!({"name": "status", "arguments": {}});
        if flag {
            body["worker_session"] = json!(true);
        }
        let reply = exchange_with_scope(body, RouteRole::Legacy, "session", vec![], None).await;
        assert_eq!(reply.header.ty, FrameType::Response);
        assert_eq!(WORKER_ACTIONS.load(Ordering::SeqCst), usize::from(flag));
        let dispatched = LAST_DISPATCH.lock().unwrap().take().unwrap();
        let mut expected = json!({"command": "status", "session_id": "session", "params": {}});
        if flag {
            expected["params"]["worker_session"] = json!(true);
        }
        assert_eq!(dispatched, expected, "flag={flag}");
    }
}

#[tokio::test]
async fn legacy_provider_calls_are_unsupported_without_actions() {
    let _guard = EXCHANGE_LOCK.lock().await;
    ACTIONS.store(0, Ordering::SeqCst);
    let mut failures = Vec::new();
    for op in ["tool.call", "tool.withdraw"] {
        let reply = exchange(
            json!({"op":op, "name":"status", "arguments":{}}),
            RouteRole::Legacy,
            "session",
            vec![],
        )
        .await;
        let actions = ACTIONS.load(Ordering::SeqCst);
        if reply.header.ty != FrameType::Error {
            failures.push(format!(
                "{op}: expected Error unsupported_operation, got {:?}; actions={actions}",
                reply.header.ty
            ));
        } else {
            let error: subc_protocol::ErrorBody = serde_json::from_slice(&reply.body).unwrap();
            if error.code != "unsupported_operation" || actions != 0 {
                failures.push(format!("{op}: code={}, actions={actions}", error.code));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("; "));
}

#[tokio::test]
async fn legacy_route_keeps_ordinary_management_and_opaque_pin_behavior() {
    let _guard = EXCHANGE_LOCK.lock().await;
    ACTIONS.store(0, Ordering::SeqCst);
    for body in [
        json!({"name":"status", "arguments":{}}),
        json!({"name":"status", "arguments":{}, "call_key":"legacy-key", "schema_pin":"opaque-pin"}),
    ] {
        let reply = exchange(body, RouteRole::Legacy, "session", vec![]).await;
        assert_eq!(reply.header.ty, FrameType::Response);
        let response: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(response["isError"], false);
        assert_eq!(response["structuredContent"]["success"], true);
    }
    assert_eq!(ACTIONS.load(Ordering::SeqCst), 2);
    let reply = exchange(
        json!({"op": crate::commands::health_digest::HEALTH_DIGEST_OPERATION, "params":{}}),
        RouteRole::Legacy,
        "session",
        vec![],
    )
    .await;
    assert_eq!(reply.header.ty, FrameType::Response);
}

#[test]
fn legacy_value_decoding_collapses_duplicate_fields_unlike_base_bytes() {
    let bytes = br#"{"name":"write","name":"status","arguments":{}}"#;
    assert!(serde_json::from_slice::<RouteRequest>(bytes).is_err());
    let envelope: Value = serde_json::from_slice(bytes).unwrap();
    let RouteRequest::ToolCall(call) = decode_legacy_route_request(envelope).unwrap() else {
        panic!("expected tool call")
    };
    assert_eq!(call.name, "status");
}

#[test]
fn legacy_decoding_preserves_base_commit_identity() {
    // Legacy decoding uses op/params only after the untagged request fails.
    // A legacy schema_pin is an opaque token, not a parsed v1 schema pin.
    let health = crate::commands::health_digest::HEALTH_DIGEST_OPERATION;
    let cases = [
        (
            json!({"name":"status","arguments":{"extra":"雪"},"preview":true,"worker_session":true,"edit_slot_survives":true}),
            "status",
            json!({"extra":"雪"}),
            true,
        ),
        (
            json!({"op":health,"params":{"limit":3}}),
            health,
            json!({"limit":3}),
            false,
        ),
        (
            json!({"name":"status","arguments":{},"call_key":"legacy-key","schema_pin":"opaque-pin"}),
            "status",
            json!({}),
            false,
        ),
    ];
    for (body, name, arguments, flags) in cases {
        let decoded = decode_legacy_route_request(body.clone()).unwrap();
        let RouteRequest::ToolCall(call) = decoded else {
            panic!("expected tool call")
        };
        assert_eq!(call.name, name);
        assert_eq!(call.arguments, arguments);
        assert_eq!(call.preview, flags);
        assert_eq!(call.worker_session, flags);
        assert_eq!(call.edit_slot_survives, flags.then_some(true));
        assert_eq!(
            call.call_key.as_deref(),
            body.get("call_key").and_then(Value::as_str)
        );
        assert_eq!(
            call.schema_pin.as_deref(),
            body.get("schema_pin").and_then(Value::as_str)
        );
        if let Ok(base) =
            serde_json::from_slice::<RouteRequest>(&serde_json::to_vec(&body).unwrap())
        {
            assert_eq!(
                format!("{base:?}"),
                format!("{:?}", RouteRequest::ToolCall(call))
            );
        } else {
            assert_eq!(name, health);
        }
    }
    assert!(matches!(
        decode_legacy_route_request(json!({"op":"bg_events", "name":"status"})).unwrap(),
        RouteRequest::BgEvents(_)
    ));
}

#[tokio::test]
async fn unknown_operations_on_tool_provider_route_return_protocol_errors() {
    let _guard = EXCHANGE_LOCK.lock().await;
    let unknown = exchange(
        json!({"op":"example.not_served","params":{}}),
        RouteRole::Legacy,
        "session",
        vec![],
    )
    .await;
    assert_eq!(unknown.header.ty, FrameType::Error);
    let error = error_body(&unknown);
    assert_eq!(error.code, "unknown_op");
    assert_eq!(
        error.message,
        "aft does not serve op \"example.not_served\" on this route"
    );

    let known = exchange(
        json!({"op":"tool.catalog","params":{}}),
        RouteRole::Legacy,
        "session",
        vec![],
    )
    .await;
    assert_eq!(known.header.ty, FrameType::Response);
}

async fn assert_v1_zoom_alias_dispatch_matches_batch(target: &str, arguments: Value) {
    let _guard = EXCHANGE_LOCK.lock().await;
    ACTIONS.store(0, Ordering::SeqCst);
    let canonical = exchange(
        json!({"name":"zoom", "arguments":{
            "batch":[{"target":target,"symbols":"parse"}],
            "contextLines":2,"callgraph":true
        }}),
        RouteRole::ToolProviderV1,
        "session",
        vec![],
    )
    .await;
    assert_eq!(canonical.header.ty, FrameType::Response);
    assert_eq!(ACTIONS.load(Ordering::SeqCst), 1);
    let expected = LAST_DISPATCH.lock().unwrap().clone().unwrap();
    assert_eq!(expected["command"], "zoom");

    let reply = exchange(
        json!({"name":"zoom", "arguments":arguments}),
        RouteRole::ToolProviderV1,
        "session",
        vec![],
    )
    .await;
    assert_eq!(
        reply.header.ty,
        FrameType::Response,
        "legacy zoom arguments {arguments} were refused: {}",
        String::from_utf8_lossy(&reply.body)
    );
    assert_eq!(ACTIONS.load(Ordering::SeqCst), 2);
    assert_eq!(*LAST_DISPATCH.lock().unwrap(), Some(expected));
}

#[tokio::test]
async fn v1_zoom_path_alias_dispatch_matches_batch() {
    let target = std::env::current_dir().unwrap().join("zoom-alias.ts");
    let target = target.to_str().unwrap();
    assert_v1_zoom_alias_dispatch_matches_batch(
        target,
        json!({"path":target,"symbols":"parse","contextLines":2,"callgraph":true}),
    )
    .await;
}

#[tokio::test]
async fn v1_zoom_targets_alias_dispatch_matches_batch() {
    let target = std::env::current_dir().unwrap().join("zoom-alias.ts");
    let target = target.to_str().unwrap();
    assert_v1_zoom_alias_dispatch_matches_batch(
        target,
        json!({"targets":[{"path":target,"symbols":"parse"}],"contextLines":2,"callgraph":true}),
    )
    .await;
}

#[tokio::test]
async fn v1_zoom_mixed_batch_and_path_keeps_refusal() {
    let _guard = EXCHANGE_LOCK.lock().await;
    ACTIONS.store(0, Ordering::SeqCst);
    let reply = exchange(
        json!({"name":"zoom", "arguments":{
            "batch":[{"target":"module.ts","symbols":"parse"}],
            "path":"other.ts","symbols":"parse"
        }}),
        RouteRole::ToolProviderV1,
        "session",
        vec![],
    )
    .await;
    assert_eq!(reply.header.ty, FrameType::Error);
    let error = error_body(&reply);
    assert_eq!(error.code, errors::INVALID_REQUEST);
    assert_eq!(error.detail, Some(json!({"field":"path"})));
    assert!(error
        .message
        .starts_with("Argument \"path\" is not in the served schema."));
    assert_eq!(ACTIONS.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn v1_zoom_alias_with_unknown_field_keeps_refusal() {
    let _guard = EXCHANGE_LOCK.lock().await;
    ACTIONS.store(0, Ordering::SeqCst);
    let reply = exchange(
        json!({"name":"zoom", "arguments":{
            "bogus":true,"path":"module.ts","symbols":"parse"
        }}),
        RouteRole::ToolProviderV1,
        "session",
        vec![],
    )
    .await;
    assert_eq!(reply.header.ty, FrameType::Error);
    let error = error_body(&reply);
    assert_eq!(error.code, errors::INVALID_REQUEST);
    assert_eq!(error.detail, Some(json!({"field":"bogus"})));
    assert!(error
        .message
        .starts_with("Argument \"bogus\" is not in the served schema."));
    assert_eq!(ACTIONS.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn recognized_operations_and_v1_refusals_never_dispatch_legacy_actions() {
    let _guard = EXCHANGE_LOCK.lock().await;
    ACTIONS.store(0, Ordering::SeqCst);
    for op in [
        "role.describe",
        "tool.catalog",
        "tool.call",
        "tool.withdraw",
        "late_results",
        "late_results.ack",
    ] {
        for malformed in [false, true] {
            let body = json!({"op": op, "params": if malformed {json!(false)} else {json!({})}, "name": "write", "arguments": {"filePath": "action", "content": "mutate"}});
            let reply = exchange(body, RouteRole::Legacy, "session", vec![]).await;
            assert_eq!(
                ACTIONS.load(Ordering::SeqCst),
                0,
                "{op} fell through to legacy"
            );
            if !matches!(op, "role.describe" | "tool.catalog") {
                assert_eq!(reply.header.ty, FrameType::Error);
            }
        }
    }
    for name in ["bash_status", "bash_kill", "bash_write"] {
        for args in [
            json!({"task_id": "x"}),
            json!({"taskId": "x"}),
            json!({"task_id":"x","taskId":"x"}),
        ] {
            let reply = exchange(
                json!({"name":name,"arguments":args}),
                RouteRole::ToolProviderV1,
                "session",
                vec![name.into()],
            )
            .await;
            let error: subc_protocol::ErrorBody = serde_json::from_slice(&reply.body).unwrap();
            assert_eq!(error.code, "tool_disabled");
            assert_eq!(ACTIONS.load(Ordering::SeqCst), 0);
        }
    }
    let request = json!({"name":"write", "arguments":{"filePath":"action","content":"mutate","foreground_orchestrate":true}});
    let reply = exchange(request.clone(), RouteRole::ToolProviderV1, "", vec![]).await;
    assert_eq!(
        serde_json::from_slice::<subc_protocol::ErrorBody>(&reply.body)
            .unwrap()
            .detail
            .unwrap()["field"],
        "session"
    );
    let reply = exchange(
        request.clone(),
        RouteRole::ToolProviderV1,
        "session",
        vec![],
    )
    .await;
    assert_eq!(
        serde_json::from_slice::<subc_protocol::ErrorBody>(&reply.body)
            .unwrap()
            .detail
            .unwrap()["field"],
        "foreground_orchestrate"
    );
    assert_eq!(ACTIONS.load(Ordering::SeqCst), 0);
    // A pure legacy tool is deliberately allowed to carry extra arguments and
    // a missing session, without requiring a working database.
    let reply = exchange(
        json!({"name":"status","arguments":{"foreground_orchestrate":true}}),
        RouteRole::Legacy,
        "",
        vec![],
    )
    .await;
    assert_eq!(reply.header.ty, FrameType::Response);
    assert_eq!(ACTIONS.load(Ordering::SeqCst), 1);
}

#[cfg(test)]
use aft_engine::test_bridge::bash_remote::BgTaskRegistryTestExt as _;
#[cfg(test)]
use aft_engine::test_bridge::bash_remote::BgTaskTestExt as _;
#[cfg(test)]
#[cfg(not(windows))]
use aft_engine::test_bridge::bash_remote::ToolLaunchPolicyTestExt as _;
#[cfg(test)]
use aft_engine::test_bridge::display_data::AppContextTestExt as _;
