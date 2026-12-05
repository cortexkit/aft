//! Fixtures shared by daemon-edge unit tests.

pub(super) use super::consent_fixtures::test_root;
pub(super) use super::provider_fixtures::{
    bind_config_without_indexes, test_ctx, test_request_meta,
};
use super::*;
use crate::protocol::{
    BashLongRunningFrame, BashPatternMatchFrame, ConfigureWarningsFrame, ProgressFrame,
};

pub(super) use super::route_test_fixtures::{
    completion_frame, completion_frame_with_session, status_frame, status_frame_with_session,
    GateWrite,
};

pub(super) fn long_running_frame(task_id: &str, elapsed_ms: u64) -> PushFrame {
    long_running_frame_with_session(task_id, "session-1", elapsed_ms)
}

pub(super) fn long_running_frame_with_session(
    task_id: &str,
    session_id: &str,
    elapsed_ms: u64,
) -> PushFrame {
    PushFrame::BashLongRunning(BashLongRunningFrame {
        launching_identity: None,
        frame_type: "bash_long_running",
        task_id: task_id.to_string(),
        session_id: session_id.to_string(),
        command: format!("sleep {elapsed_ms}"),
        elapsed_ms,
    })
}

pub(super) fn pattern_match_frame(session_id: &str) -> PushFrame {
    PushFrame::BashPatternMatch(BashPatternMatchFrame {
        durable_pending: false,
        launching_identity: None,
        batch: None,
        frame_type: "bash_pattern_match",
        task_id: "task-pattern".to_string(),
        session_id: session_id.to_string(),
        watch_id: "watch-1".to_string(),
        match_text: "needle".to_string(),
        match_offset: 7,
        context: "haystack needle".to_string(),
        once: true,
        reason: "pattern_match",
    })
}

pub(super) fn configure_warnings_frame(session_id: Option<&str>) -> PushFrame {
    PushFrame::ConfigureWarnings(ConfigureWarningsFrame {
        frame_type: "configure_warnings",
        session_id: session_id.map(str::to_string),
        project_root: "/tmp/subc-test".to_string(),
        warnings: Vec::new(),
    })
}

pub(super) use super::route_test_fixtures::{
    route_identity, route_identity_with_harness, route_identity_with_trust,
};

pub(super) fn progress_frame(request_id: &str, kind: ProgressKind, chunk: &str) -> PushFrame {
    PushFrame::Progress(ProgressFrame::new(request_id, kind, chunk))
}

pub(super) fn status_seq(frame: &PushFrame) -> Option<u64> {
    match frame {
        PushFrame::StatusChanged(status) => status.snapshot.get("seq").and_then(|v| v.as_u64()),
        _ => None,
    }
}

pub(super) use super::route_test_fixtures::{completion_task, push_frame_task_id};
