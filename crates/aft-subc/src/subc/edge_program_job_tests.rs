//! A build-server job from a Code Mode program, sent while an edit of the
//! program's head session is still running.

use super::*;

/// Answers a job with the file it would have copied.
fn dispatch_job_reports_file(request: RawRequest, ctx: &AppContext) -> Response {
    if request.command != "bash" {
        return dispatch_step_file(request, ctx);
    }
    let root = ctx.config().project_root.clone().unwrap();
    let copied = std::fs::read_to_string(root.join("file.txt")).unwrap();
    Response::error(request.id, "copied", copied)
}

#[tokio::test]
async fn a_programs_job_sees_the_edit_its_head_session_was_still_making() {
    let (_dir, root) = test_support::test_root("program-build-job");
    let ctx = test_support::test_ctx();
    std::fs::write(root.as_path().join("file.txt"), "before-needle\n").unwrap();
    let ack = json!({
        "negotiated_ver": PROTOCOL_VERSION, "subc_ops": ["scope.describe"], "subc_capabilities": [],
    });
    let mut daemon =
        Daemon::start_with_ack(root.as_path(), &ctx, ack, dispatch_job_reports_file, false).await;
    let head = Declares {
        scope: Some(head_scope()),
        ..Declares::default()
    };
    let (path, principal) = (root.as_path(), Principal::Direct);
    bind_route(&mut daemon, path, 1, "owner-session", principal, head).await;
    // A program's command needs the end of its run.
    let mut run = run_scope();
    run["expires_at_ms"] = json!(crate::db::call_ledger::now_ms() + 600_000);
    let program = Declares {
        scope: Some(run.clone()),
        call_mode: Some(CallMode::Codemode),
        capabilities: &[cortexkit_role_tool_provider::CALL_KEEPALIVE_CAPABILITY],
    };
    let basal = Principal::Reserved {
        module_id: "basal".into(),
    };
    bind_route(&mut daemon, path, 9, "run-session", basal, program).await;
    ctx.wait_for_database_settled(Instant::now() + Duration::from_secs(15))
        .await;
    let release = hold_lane(&daemon.executor, &root, Lane::Mutating).await;

    let edit = json!({"name":"edit", "call_key":"edit", "preset":"head", "arguments":{
        "path":"file.txt","edits":[{"oldString":"before-needle","newString":"after-needle"}]
    }});
    daemon.send(FrameType::Request, 1, 20, edit).await;
    let job = json!({"name":"bash", "call_key":"job", "preset":"head", "arguments":{
        "command":"true","runon":"linux"
    }});
    daemon.send(FrameType::Request, 9, 21, job).await;
    let scopes = [head_scope(), run];
    loop {
        let frame = daemon.recv().await;
        assert_ne!(
            (frame.header.channel, frame.header.corr),
            (9, 21),
            "the job did not wait: {}",
            String::from_utf8_lossy(&frame.body)
        );
        if answer_describe(&mut daemon, &frame, &scopes, "").await {
            break;
        }
    }

    let order = daemon.metrics.step_order.clone();
    let route = route_key(9, 1);
    tokio::time::timeout(Duration::from_secs(20), order.wait_for_waiter(route, 21))
        .await
        .expect("the job waits for the edit");
    order.make_keepalive_due(route, 21);
    let keepalive = reply_describing(&mut daemon, (9, 21), &scopes, "").await;
    assert_eq!(keepalive.header.ty, FrameType::Push);
    assert_eq!(
        keepalive.body,
        cortexkit_role_tool_provider::keepalive_body()
    );
    tokio::time::sleep(Duration::from_millis(2_500)).await;
    assert!(
        order.is_waiting(route, 21),
        "two seconds must not release it"
    );
    release.send(()).unwrap();

    let answer = reply_describing(&mut daemon, (9, 21), &scopes, "").await;
    let answer = String::from_utf8(answer.body).unwrap();
    daemon.finish().await;
    assert!(answer.contains("after-needle"), "{answer}");
}
