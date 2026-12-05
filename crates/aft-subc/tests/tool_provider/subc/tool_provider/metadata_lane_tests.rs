
use super::super::*;

#[tokio::test]
async fn cold_catalog_does_not_wait_for_admission_validator_preparation() {
    const CHILD: &str = "AFT_TEST_COLD_CATALOG_VALIDATORS";
    const NAME: &str = "subc::tool_provider::metadata_lane_tests::cold_catalog_does_not_wait_for_admission_validator_preparation";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "cold catalog child failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let (entered, preparing) = std::sync::mpsc::channel();
    let (release, held) = std::sync::mpsc::channel();
    *super::VALIDATOR_BUILD_GATE.lock().unwrap() = Some((entered, held));
    let preparation = std::thread::spawn(super::prepare_admission);
    preparing
        .recv_timeout(Duration::from_secs(30))
        .expect("validator builder held before compiling");
    let (_dir, root) = test_support::test_root("cold-catalog-validators");
    let ctx = test_support::test_ctx();
    ctx.mark_database_runtime_initializing_for_test();
    let executor = Arc::new(Executor::new());
    executor.register_actor(root.clone(), ctx);
    let mut replies_while_held = Vec::new();
    for (corr, preset) in [(7, "head"), (8, "worker"), (9, "reader")] {
        let (writer, mut replies) = mpsc::channel(8);
        let frame = Frame::build(FrameType::Request, control_flags(), 41, 1, corr, vec![]).unwrap();
        let requested_at = Instant::now();
        submit_provider_read(
            &writer,
            &frame,
            test_support::route_identity(&root, "cold-preflight"),
            &executor,
            &Arc::default(),
            &Arc::new(DispatchPathMetrics::new()),
            "tool.catalog",
            json!({"preset":preset}),
            PhaseTrace::new(requested_at),
            test_support::test_request_meta(),
        )
        .await
        .unwrap();
        let reply = tokio::time::timeout(Duration::from_millis(500), replies.recv()).await;
        replies_while_held.push((preset, requested_at.elapsed(), reply));
    }
    let compiled = super::VALIDATORS_COMPILED.load(Ordering::SeqCst);
    let preparation_started = Instant::now();
    release.send(()).unwrap();
    preparation
        .join()
        .expect("admission preparation completes after release");
    let preparation_elapsed = preparation_started.elapsed();
    for (preset, elapsed, reply) in replies_while_held {
        let reply = reply
            .expect("a cold catalog cannot depend on the held validator builder")
            .unwrap();
        assert_eq!(reply.header.ty, FrameType::Response, "{preset}");
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        assert!(!body["tools"].as_array().unwrap().is_empty(), "{preset}");
        eprintln!(
            "cold catalog while validator preparation held: preset={preset} reply_ms={}",
            elapsed.as_millis()
        );
    }
    assert_eq!(
        compiled, 0,
        "metadata must not compile call-admission validators"
    );
    assert!(super::VALIDATORS_COMPILED.load(Ordering::SeqCst) > 0);
    let invalid = serde_json::from_value(json!({"name":"read", "arguments":{"path":42}})).unwrap();
    let error = super::admit(&invalid, false, &[], false, "cold-preflight", true).unwrap_err();
    assert_eq!(error.code, "invalid_request");
    assert_eq!(
        cortexkit_role_tool_provider::errors::invalid_request_field(&error),
        Some("path")
    );
    eprintln!(
        "admission_prepare_after_release_ms={} validators={}",
        preparation_elapsed.as_millis(),
        super::VALIDATORS_COMPILED.load(Ordering::SeqCst)
    );
}

#[tokio::test]
async fn provider_admission_errors_keep_their_code_and_send_a_terminal() {
    for missing_actor in [true, false] {
        let (_dir, root) = test_support::test_root("provider-admission-error");
        let executor = Arc::new(Executor::new());
        if !missing_actor {
            executor.register_actor(root.clone(), test_support::test_ctx());
        }
        let (writer, mut replies) = mpsc::channel(8);
        let active = Arc::default();
        let frame = Frame::build(FrameType::Request, control_flags(), 41, 1, 7, vec![]).unwrap();
        let mut meta = test_support::test_request_meta();
        if !missing_actor {
            meta.deadline =
                queued_call::Deadline::from_envelope(Instant::now(), &json!({"deadline_ms":1}));
        }
        submit_provider_read(
            &writer,
            &frame,
            test_support::route_identity(&root, "preflight"),
            &executor,
            &active,
            &Arc::new(DispatchPathMetrics::new()),
            "tool.catalog",
            json!({}),
            PhaseTrace::new(Instant::now()),
            meta,
        )
        .await
        .unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(30), replies.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reply.header.ty, FrameType::Error);
        assert_eq!(reply.header.corr, 7);
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(
            body["code"],
            if missing_actor {
                "actor_not_registered"
            } else {
                "deadline_exceeded"
            },
            "{body}"
        );
        tokio::task::yield_now().await;
        assert!(active.lock().unwrap().is_empty());
        assert!(replies.try_recv().is_err());
    }
}

#[tokio::test]
async fn started_metadata_keeps_reply_ownership_when_route_is_released() {
    let (_dir, root) = test_support::test_root("started-metadata");
    let executor = Executor::new();
    executor.register_actor(root.clone(), test_support::test_ctx());
    let active = Arc::default();
    let route = route_key(41, 1);
    let (entered, running) = oneshot::channel();
    let (release, held) = std::sync::mpsc::channel();
    let response = submit_active_tool_call(
        &executor,
        &active,
        route,
        7,
        None,
        root,
        Lane::ProviderMetadata,
        "metadata".into(),
        RouteDetachPolicy::RetainForReplay,
        "tool.catalog",
        test_support::test_request_meta(),
        Box::new(move |_| {
            let _ = entered.send(());
            let _ = held.recv_timeout(Duration::from_secs(5));
            assert!(!crate::executor::current_job_cancelled());
            Response::success("metadata", json!({"answer":{}}))
        }),
    );
    running.await.unwrap();
    assert!(queued_call::release_route(
        &active,
        &executor,
        route,
        &PendingSubcResponses::default()
    )
    .is_empty());
    assert_eq!(
        apply_route_work_disposition(
            &active,
            &executor,
            route,
            RouteWorkDisposition::RetainStartedForReplay,
            "Goodbye"
        ),
        1
    );
    release.send(()).unwrap();
    assert!(response.await.unwrap().success);
    assert!(claim_active_tool_call(&active, route, 7));
    assert!(finish_active_tool_call(&active, route, 7));
}

#[tokio::test]
async fn queued_metadata_admission_budget_sends_a_terminal_without_waiting_for_the_lane() {
    let (_dir, root) = test_support::test_root("metadata-admission-timeout");
    let executor = Arc::new(Executor::new());
    executor.register_actor(root.clone(), test_support::test_ctx());
    let (entered, running) = oneshot::channel();
    let (release, held) = std::sync::mpsc::channel();
    let blocker = executor.submit_async(
        root.clone(),
        Lane::ProviderMetadata,
        "held-metadata".into(),
        Box::new(move |_| {
            let _ = entered.send(());
            let _ = held.recv_timeout(Duration::from_secs(5));
            Response::success("held", json!({}))
        }),
    );
    running.await.unwrap();
    let (writer, mut replies) = mpsc::channel(8);
    let frame = Frame::build(FrameType::Request, control_flags(), 41, 1, 7, vec![]).unwrap();
    let active = Arc::default();
    submit_provider_read(
        &writer,
        &frame,
        test_support::route_identity(&root, "preflight"),
        &executor,
        &active,
        &Arc::new(DispatchPathMetrics::new()),
        "tool.catalog",
        json!({}),
        PhaseTrace::new(Instant::now() - Duration::from_secs(2)),
        test_support::test_request_meta(),
    )
    .await
    .unwrap();
    let reply = tokio::time::timeout(Duration::from_secs(30), replies.recv()).await;
    release.send(()).unwrap();
    assert!(blocker.await.unwrap().success);
    let reply = reply
        .expect("queued metadata must refuse before the held operation finishes")
        .unwrap();
    assert_eq!(reply.header.ty, FrameType::Error);
    let body: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(body["code"], "provider_busy", "{body}");
    tokio::task::yield_now().await;
    assert!(active.lock().unwrap().is_empty());
    assert!(replies.try_recv().is_err());
}

#[cfg(test)]
use aft_engine::test_bridge::display_data::AppContextTestExt as _;
