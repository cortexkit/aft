//! A build-server job sent in the same model step as a slow edit.

use super::*;
use cortexkit_role_tool_provider::call::{step_body, CallStep};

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
async fn a_job_sees_the_edit_that_an_earlier_call_of_its_step_finishes_after_two_seconds() {
    let (_dir, root) = test_support::test_root("step-order-build-job");
    let ctx = test_support::test_ctx();
    std::fs::write(root.as_path().join("file.txt"), "before-needle\n").unwrap();
    let mut daemon = Daemon::start(root.as_path(), &ctx, &[], dispatch_job_reports_file).await;
    daemon.consumer_capabilities = Some(vec![
        cortexkit_role_tool_provider::CALL_KEEPALIVE_CAPABILITY.to_owned(),
    ]);
    daemon.bind(root.as_path(), 1).await;
    ctx.wait_for_database_settled(Instant::now() + Duration::from_secs(15))
        .await;
    let release = hold_lane(&daemon.executor, &root, Lane::Mutating).await;

    let edit = json!({"name":"edit", "arguments":{"path":"file.txt","edits":[{"oldString":"before-needle","newString":"after-needle"}]},"call_key":"edit"});
    let edit = step_body(edit, &CallStep::new("msg", 0, vec![], vec![])).unwrap();
    daemon.send(FrameType::Request, 1, 20, edit).await;
    let job =
        json!({"name":"bash", "arguments":{"command":"true","runon":"linux"},"call_key":"job"});
    let job = step_body(job, &CallStep::new("msg", 1, vec![0], vec![])).unwrap();
    daemon.send(FrameType::Request, 1, 21, job).await;

    let order = daemon.metrics.step_order.clone();
    let route = route_key(1, 1);
    tokio::time::timeout(Duration::from_secs(20), order.wait_for_waiter(route, 21))
        .await
        .expect("the job waits for the edit");
    // The real waiter reaches the frame loop's keepalive turn.
    order.make_keepalive_due(route, 21);
    let keepalive = daemon.reply(1, 21).await;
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

    let answer = daemon.reply(1, 21).await;
    let answer = String::from_utf8(answer.body).unwrap();
    daemon.finish().await;
    assert!(answer.contains("after-needle"), "{answer}");
}
