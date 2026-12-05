//! Writer allocation, shutdown wakeup, and ingress accounting tests.

use super::*;

#[tokio::test]
async fn large_frame_does_not_pin_writer_scratch_capacity() {
    let body = vec![b'x'; 128 * 1024];
    let frame = Frame::build(FrameType::Response, control_flags(), 42, 1, 7, body.clone()).unwrap();
    let mut buffer = Vec::new();
    let timing = write_frame_contiguous(&mut tokio::io::sink(), &frame, &body, &mut buffer, true)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(timing.frame_bytes, frame.header.encode().len() + body.len());
    assert!(buffer.capacity() <= 64 * 1024);
}

#[tokio::test]
async fn deferred_setup_completion_notifies_shutdown_even_before_await() {
    let setups = Arc::new(PendingDeferredSetups::default());
    let guard = PendingDeferredSetupGuard::new(setups.clone());
    assert_eq!(setups.count.load(Ordering::SeqCst), 1);
    drop(guard);
    tokio::time::timeout(Duration::from_secs(30), setups.changed.notified())
        .await
        .unwrap();
    assert_eq!(setups.count.load(Ordering::SeqCst), 0);
}

#[test]
fn unanswered_metrics_only_track_ingress_admitted_requests() {
    let source = include_str!("../../../src/subc/frame_loop.rs");
    let reader = include_str!("../../../src/subc/reader.rs");
    assert!(!reader.contains("tool_received"));
    let loop_source = source
        .split("async fn run_module_loop_with_task_scopes<")
        .nth(1)
        .unwrap()
        .split("fn classify_connection_end")
        .next()
        .unwrap();
    assert!(
        loop_source
            .find("ingress_route_should_be_processed")
            .unwrap()
            < loop_source.find("tool_received").unwrap()
    );
    assert!(loop_source.contains("step_resume.is_none() && !database_waited && !ledger_waited"));
}
