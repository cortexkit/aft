use super::*;
#[cfg(not(target_os = "linux"))]
use aft_engine::test_bridge::bash_remote::BgTaskRegistryTestExt as _;

#[tokio::test(start_paused = true)]
async fn step_order_held_bash_cancel_does_not_finish_a_detached_task() {
    use cortexkit_role_tool_provider::call::{step_body, CallStep};
    use std::{
        future::Future,
        pin::pin,
        task::{Context, Poll, Waker},
    };

    let (dir, registry, task) = aft_engine::test_bridge::bash_remote::remote_support::captured_task_after_losing_replay_for_test();
    let root = ProjectRootId::from_path(dir.path()).unwrap();
    let metrics = Arc::new(DispatchPathMetrics::new());
    let route = RouteChannel {
        channel: 1,
        epoch: 1,
    };
    let mut owner = super::super::test_support::route_identity(&root, &task.session_id());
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
    metrics.held_bash_calls.insert(route, 1);
    metrics
        .held_bash_calls
        .set_phase(route, 1, drain::BashHoldPhase::Wait);
    metrics.held_bash_calls.set_detach_target(
        route,
        1,
        drain::BashDetachTarget {
            reply_cache: registry.drain_reply_cache(&task.task_id(), &task.session_id()),
            run_scoped: true,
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
    assert!(metrics.held_bash_calls.request_cancel(route, 1));
    let (edge, _ready) = tool_provider::LedgerEdge::new();
    let (out, mut replies) = mpsc::channel(4);
    let (writer, proxy) = edge.proxy(out, Arc::new(Executor::new()), metrics.clone());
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
    assert_eq!(
        poll(),
        Poll::Pending,
        "a cancellation reply is not proof the shell stopped"
    );
    tokio::time::advance(Duration::from_secs(2)).await;
    assert_eq!(poll(), Poll::Ready(2));
    drop(writer);
    proxy.await.unwrap();
}
