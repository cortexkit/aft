//! Ledger requests served beside a long read on the same project.

use super::*;

fn dispatch_read(request: RawRequest, ctx: &AppContext) -> Response {
    match request.command.as_str() {
        "read" => Response::success(request.id, json!({"content": "served"})),
        _ => dispatch(request, ctx),
    }
}

#[tokio::test]
async fn late_results_requests_are_answered_beside_a_long_read_and_hold_no_reads_back() {
    let (_dir, root) = test_support::test_root("late-results-lane");
    let ctx = test_support::test_ctx();
    let mut daemon = Daemon::start(root.as_path(), &ctx, &[], dispatch_read).await;
    for (channel, session) in [(1, "polling"), (2, "reading")] {
        daemon
            .bind_session(root.as_path(), channel, true, session)
            .await;
    }
    ctx.wait_for_database_settled(Instant::now() + Duration::from_secs(15))
        .await;
    let read = json!({"name":"read", "arguments":{"path":"README.md"}});
    daemon.send(FrameType::Request, 2, 19, read.clone()).await;
    daemon.reply(2, 19).await;

    let release = hold_lane(&daemon.executor, &root, Lane::PureRead).await;
    daemon
        .send(
            FrameType::Request,
            1,
            11,
            json!({"name":"late_results", "arguments":{"since": null}}),
        )
        .await;
    let page = tokio::time::timeout(Duration::from_secs(20), daemon.reply(1, 11))
        .await
        .expect("a poll does not wait for the read");
    assert_eq!(page.header.ty, FrameType::Response);
    let page: Value = serde_json::from_slice(&page.body).unwrap();
    daemon
        .send(
            FrameType::Request,
            1,
            12,
            json!({"name":"late_results.ack", "arguments":{"through": page["cursor"]}}),
        )
        .await;
    let ack = tokio::time::timeout(Duration::from_secs(20), daemon.reply(1, 12))
        .await
        .expect("an acknowledgement does not wait for the read");
    assert_eq!(ack.body, b"{}");

    // A job queued on the mutating lane would hold back new reads from here on.
    tokio::time::sleep(Duration::from_secs(7)).await;
    daemon.send(FrameType::Request, 2, 20, read).await;
    let late = tokio::time::timeout(Duration::from_secs(20), daemon.reply(2, 20))
        .await
        .is_err();
    // Once on a Mac with three cores this read waited until the long one ended.
    // Name what held it, so that the next time explains itself.
    assert!(
        !late,
        "another session reads beside the long read; running: {:?}; writers: {:?}; workers: {:?}",
        daemon.executor.try_root_job_snapshots(&root, None),
        daemon.executor.try_mutating_lane_snapshots(),
        daemon.executor.try_dispatch_liveness_snapshot(),
    );
    release.send(()).unwrap();
    daemon.finish().await;
}
