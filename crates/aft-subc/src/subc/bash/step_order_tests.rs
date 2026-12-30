use super::*;
#[cfg(not(target_os = "linux"))]
use aft_engine::test_bridge::bash_remote::BgTaskRegistryTestExt as _;
use std::{
    future::Future,
    pin::pin,
    task::{Context, Poll, Waker},
};

fn track_foreground(
    metrics: &DispatchPathMetrics,
    root: &ProjectRootId,
    session: &str,
) -> RouteIdentity {
    use cortexkit_role_tool_provider::call::{step_body, CallStep};
    let mut owner = super::super::test_support::route_identity(root, session);
    Arc::get_mut(&mut owner.0).unwrap().role = tool_provider::RouteRole::ToolProviderV1;
    let request = |corr, name, earlier| {
        let body = step_body(
            json!({"name":name,"arguments":{}}),
            &CallStep::new("msg", corr as u32 - 1, earlier, vec![]),
        )
        .unwrap();
        DecodedFrame {
            frame: Frame::build(
                FrameType::Request,
                control_flags(),
                1,
                1,
                corr,
                serde_json::to_vec(&body).unwrap(),
            )
            .unwrap(),
            phase_trace: PhaseTrace::new(tokio::time::Instant::now().into_std()),
            parsed_body: Default::default(),
            confinement: None,
            launch_restore: None,
            codemode_policies: None,
        }
    };
    assert!(matches!(
        metrics
            .step_order
            .admit(request(1, "bash", vec![]), Some(&owner)),
        step_order::Admission::Ready(_)
    ));
    assert!(matches!(
        metrics
            .step_order
            .admit(request(2, "read", vec![0]), Some(&owner)),
        step_order::Admission::Wait
    ));
    owner
}

#[tokio::test(start_paused = true)]
async fn step_order_held_bash_cancel_does_not_finish_a_detached_task() {
    check_held_bash_handback(false).await;
}

#[tokio::test(start_paused = true)]
async fn step_order_person_message_yield_releases_the_read_not_the_command() {
    check_held_bash_handback(true).await;
}

async fn check_held_bash_handback(yielded: bool) {
    let (dir, registry, task) = aft_engine::test_bridge::bash_remote::remote_support::captured_task_after_losing_replay_for_test();
    let root = ProjectRootId::from_path(dir.path()).unwrap();
    let metrics = Arc::new(DispatchPathMetrics::new());
    let route = route_key(1, 1);
    let owner = track_foreground(&metrics, &root, &task.session_id());
    metrics.held_bash_calls.insert(route, 1);
    metrics
        .held_bash_calls
        .set_phase(route, 1, drain::BashHoldPhase::Wait);
    metrics.held_bash_calls.set_detach_target(
        route,
        1,
        drain::BashDetachTarget {
            reply_cache: registry.drain_reply_cache(&task.task_id(), &task.session_id()),
            run_scoped: !yielded,
            task_id: task.task_id().to_owned(),
            session_id: task.session_id().to_owned(),
            wait_mode: false,
            worker_session: false,
            server_completion: false,
            late_results: false,
            registry: registry.clone(),
            request_id: "detached".into(),
            ver: PROTOCOL_VERSION,
            flags: control_flags(),
            format_context: Default::default(),
        },
    );
    let (edge, _ready) = tool_provider::LedgerEdge::new();
    let (out, mut replies) = mpsc::channel(4);
    let (writer, proxy) = edge.proxy(out, Arc::new(Executor::new()), metrics.clone());
    tokio::time::advance(Duration::from_secs(1)).await;
    if yielded {
        let target = metrics
            .held_bash_calls
            .claim_for_yield(route, 1, false)
            .unwrap();
        answer_yielded_bash_call(&writer, &owner, &metrics, route, 1, target, false)
            .await
            .unwrap();
        assert_eq!(replies.recv().await.unwrap().header.ty, FrameType::Response);
    } else {
        assert!(metrics.held_bash_calls.request_cancel(route, 1));
        assert_eq!(
            answer_held_bash_calls_from_module_loop(
                &writer,
                &HashMap::from([(route, owner)]),
                &metrics,
                false
            )
            .await
            .unwrap(),
            1
        );
        let terminal = replies.recv().await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&terminal.frame.body).unwrap()["code"],
            "cancelled"
        );
    }
    assert!(!task
        .test_state()
        .lock()
        .unwrap()
        .metadata()
        .status
        .is_terminal());
    let poll = || {
        pin!(metrics.step_order.next_ready())
            .poll(&mut Context::from_waker(Waker::noop()))
            .map(|decoded| decoded.frame.header.corr)
    };
    assert_eq!(poll(), Poll::Ready(2));
    drop(writer);
    proxy.await.unwrap();
}

#[tokio::test]
async fn step_order_normal_foreground_promotion_releases_the_reader_on_reply() {
    use aft_engine::test_bridge::bash_remote::remote_support::accepted_task_past_runner_timeout_for_test;

    let (_root_dir, root) = super::super::test_support::test_root("step-order-promote");
    let ctx = super::super::test_support::test_ctx();
    let (_task_dir, task) =
        accepted_task_past_runner_timeout_for_test(ctx.bash_background(), "deadline-session");
    let storage_dir = ctx.storage_dir();
    let executor = Arc::new(Executor::new());
    executor.register_actor(root.clone(), ctx);
    let metrics = Arc::new(DispatchPathMetrics::new());
    let route = route_key(1, 1);
    let _owner = track_foreground(&metrics, &root, "deadline-session");
    let claim = metrics.held_bash_calls.insert(route, 1);
    let (tx, mut replies) = mpsc::channel(4);
    let (touch, _touches) = mpsc::channel(8);
    let received_at = Instant::now();
    // Call the normal polling loop directly, without its outer reply watchdog.
    tokio::time::timeout(
        Duration::from_secs(2),
        run_deferred_bash_wait(
            executor,
            tx,
            touch,
            metrics.clone(),
            route,
            1,
            control_flags(),
            PROTOCOL_VERSION,
            root.clone(),
            "promotion".into(),
            task.task_id().to_owned(),
            "deadline-session".into(),
            None,
            Some(root.as_path().into()),
            storage_dir,
            received_at - Duration::from_secs(1),
            false,
            false,
            false,
            None,
            1000,
            false,
            WaitLimitCaller::Primary,
            Some(1000),
            None,
            Default::default(),
            BashWaitCancel {
                keepalive: None,
                speech_seed: None,
                run_scope: None,
                scope: None,
                late_results: false,
                ledger_carrier: None,
                connection: PersistentCancelSignal::new(),
                route: PersistentCancelSignal::new(),
                drain: Default::default(),
            },
            claim,
            None,
            true,
            false,
            received_at.into(),
            None,
        ),
    )
    .await
    .expect("the elapsed foreground poll must promote");
    let reply = replies.recv().await.unwrap();
    assert_eq!(reply.response_for_test().data["task_id"], task.task_id());
    assert_eq!(reply.response_for_test().data["status"], "running");
    metrics.step_order.terminal_reply(route, 1);
    let poll = || {
        pin!(metrics.step_order.next_ready())
            .poll(&mut Context::from_waker(Waker::noop()))
            .map(|decoded| decoded.frame.header.corr)
    };
    assert_eq!(poll(), Poll::Ready(2));
}
