use super::super::*;
use crate::commands::bash_watch::WatchReplyTiming;
use aft_subc::testing::route_key;
use std::cell::RefCell;
use subc_protocol::FrameType;

fn reply(name: &str, corr: u64, metrics: &DispatchPathMetrics, received: Instant) -> Frame {
    let mut frame = Frame::build_with_version(
        crate::subc::PROTOCOL_VERSION,
        FrameType::Request,
        crate::subc::control_flags(),
        15,
        2,
        corr,
        serde_json::to_vec(&serde_json::json!({"name":name})).unwrap(),
    )
    .unwrap();
    metrics.tool_received(&frame, received);
    frame.header.ty = FrameType::Response;
    frame
}

#[test]
fn shell_reply_tracking_distinguishes_queued_written_held_and_dropped() {
    let metrics = DispatchPathMetrics::new();
    let now = Instant::now();
    let route = route_key(15, 2);
    let written = reply("bash", 1, &metrics, now);
    let held = reply("powershell", 2, &metrics, now);
    let failed = reply("bash", 3, &metrics, now);
    let cancelled = reply("powershell", 4, &metrics, now);
    let _unbound = reply("bash", 5, &metrics, now);
    let lines = RefCell::new(Vec::new());
    let sink = |line: &str| lines.borrow_mut().push(line.to_owned());

    metrics.mark_shell_reply_queued(&written);
    metrics.mark_shell_reply_queued(&failed);
    metrics.tool_replied_with(&held, true, now, &sink);
    metrics.drop_shell_replies_with(
        "cancelled",
        |key, _| key == (route, cancelled.header.corr),
        &sink,
    );
    metrics.drop_shell_replies_with(
        "route_closed",
        |key, tool| key.0 == route && !tool.shell_reply_queued,
        &sink,
    );
    metrics.tool_replied_with(&written, false, now, &sink);
    metrics.drop_shell_replies_with("writer_failed", |_, _| true, &sink);
    metrics.tool_replied_with(&failed, false, now, &sink);
    assert_eq!(*lines.borrow(), [
        "tool_call reply not written name=powershell channel=15 epoch=2 corr=2 reason=held",
        "tool_call reply not written name=powershell channel=15 epoch=2 corr=4 reason=cancelled",
        "tool_call reply not written name=bash channel=15 epoch=2 corr=5 reason=route_closed",
        "tool_call reply written name=bash channel=15 epoch=2 corr=1 total_ms=0 destination=subc_daemon",
        "tool_call reply not written name=bash channel=15 epoch=2 corr=3 reason=writer_failed",
    ]);
    assert!(metrics.unanswered_tools.lock().unwrap().is_empty());
}

#[test]
fn shell_reply_tracking_logs_bash_watch_phase_times_only_on_reply_write() {
    let metrics = DispatchPathMetrics::new();
    let received = Instant::now();
    let frame = reply("bash_watch", 4, &metrics, received);
    let timing = metrics.watch_reply_timing(route_key(15, 2), 4).unwrap();
    assert!(timing.set(WatchReplyTiming::default()).is_ok());
    let lines = RefCell::new(Vec::new());
    let sink = |line: &str| lines.borrow_mut().push(line.to_owned());
    let now = received + Duration::from_millis(6_423);
    metrics.tool_replied_with(&frame, false, now, &sink);
    metrics.tool_replied_with(&frame, false, now, &sink);
    assert_eq!(*lines.borrow(), [
        "tool_call reply written name=bash_watch channel=15 epoch=2 corr=4 total_ms=6423 destination=subc_daemon recovery_ms=0 scan_ms=0 status_ms=0 preview_ms=0 format_ms=0",
    ]);
}

#[test]
fn shell_reply_tracking_includes_git_policy_on_slow_bash_reply() {
    use crate::bash_background::{
        BashStartupStep::{GitPolicy, Profile},
        SpawnReceipt,
    };

    let metrics = DispatchPathMetrics::new();
    let received = Instant::now();
    let receipt = Arc::new(SpawnReceipt::new_with_start_time(
        received + Duration::from_secs(10),
        received,
    ));
    receipt.enter_startup_step(GitPolicy);
    receipt.enter_startup_step(Profile);
    let lines = RefCell::new(Vec::new());
    let sink = |line: &str| lines.borrow_mut().push(line.to_owned());
    for (corr, elapsed) in [(1, 200), (2, 300)] {
        let frame = reply("bash", corr, &metrics, received);
        metrics.record_bash_startup_timing(route_key(15, 2), corr, &receipt);
        metrics.tool_replied_with(
            &frame,
            false,
            received + Duration::from_millis(elapsed),
            &sink,
        );
    }
    let lines = lines.into_inner();
    assert!(!lines[0].contains("git_policy_ms="), "{lines:?}");
    assert!(lines[1].contains("git_policy_ms="), "{lines:?}");
}
