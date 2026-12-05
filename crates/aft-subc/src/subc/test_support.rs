//! Fixtures shared by daemon-edge unit tests.

/// Write user configuration with indexes and views disabled for transport tests.
/// Default configure can start index builds that these tests do not exercise.
pub(super) fn bind_config_without_indexes(root: &std::path::Path) -> std::path::PathBuf {
    let path = root.join("protocol-user-config.json");
    std::fs::write(
        &path,
        r#"{"indexes":{"trigram":false,"semantic":false,"callgraph":false}}"#,
    )
    .unwrap();
    path
}
use super::*;
use crate::protocol::BgTaskStatus;
use crate::protocol::{
    BashCompletedFrame, BashLongRunningFrame, BashPatternMatchFrame, ConfigureWarningsFrame,
    ProgressFrame, StatusChangedFrame,
};
use serde_json::json;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

pub(super) struct GateWrite<W> {
    pub(super) inner: W,
    pub(super) armed: Arc<AtomicBool>,
    pub(super) entered: Option<oneshot::Sender<()>>,
    pub(super) release: oneshot::Receiver<()>,
    pub(super) passed: bool,
}

impl<W: AsyncWrite + Unpin> AsyncWrite for GateWrite<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.armed.load(Ordering::Acquire) && !self.passed {
            if let Some(entered) = self.entered.take() {
                let _ = entered.send(());
            }
            match Pin::new(&mut self.release).poll(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(_) => self.passed = true,
            }
        }
        Pin::new(&mut self.inner).poll_write(cx, bytes)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Frame metadata for a tracked request in tests that never write its frame.
pub(super) fn test_request_meta() -> RequestFrameMeta {
    RequestFrameMeta {
        ver: PROTOCOL_VERSION,
        flags: Flags::new(false, Priority::Interactive, false),
        deadline: None,
    }
}

pub(super) use super::consent_fixtures::test_root;

pub(super) fn test_ctx() -> Arc<AppContext> {
    Arc::new(crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        crate::config::Config::default(),
    ))
}

pub(super) fn status_frame(seq: u64) -> PushFrame {
    status_frame_with_session(seq, None)
}

pub(super) fn status_frame_with_session(seq: u64, session_id: Option<&str>) -> PushFrame {
    PushFrame::StatusChanged(StatusChangedFrame {
        frame_type: "status_changed",
        session_id: session_id.map(str::to_string),
        snapshot: json!({ "seq": seq }),
    })
}

pub(super) fn completion_frame(task_id: &str) -> PushFrame {
    completion_frame_with_session(task_id, "session-1")
}

pub(super) fn completion_frame_with_session(task_id: &str, session_id: &str) -> PushFrame {
    PushFrame::BashCompleted(BashCompletedFrame {
        ingress_missed: None,
        launching_identity: None,
        changed_files: None,
        frame_type: "bash_completed",
        task_id: task_id.to_string(),
        session_id: session_id.to_string(),
        status: BgTaskStatus::Completed,
        exit_code: Some(0),
        command: format!("echo {task_id}"),
        output_preview: String::new(),
        bash_output_list_envelope: None,
        output_truncated: false,
        original_tokens: None,
        compressed_tokens: None,
        tokens_skipped: false,
        status_reason: None,
        remote_oom_kill: None,
        output_incomplete: false,
        live_descendants: Some(Vec::new()),
        live_descendants_omitted: 0,
        live_descendants_unavailable: None,
        live_descendants_summary: None,
    })
}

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

pub(super) fn route_identity(root: &ProjectRootId, session_id: &str) -> RouteIdentity {
    route_identity_with_trust(root, session_id, BindTrust::FirstParty)
}

pub(super) fn route_identity_with_trust(
    root: &ProjectRootId,
    session_id: &str,
    trust: BindTrust,
) -> RouteIdentity {
    route_identity_with_harness(root, session_id, trust, "opencode")
}

pub(super) fn route_identity_with_harness(
    root: &ProjectRootId,
    session_id: &str,
    trust: BindTrust,
    harness: &str,
) -> RouteIdentity {
    RouteIdentity::new(Arc::new(RouteIdentityData {
        output_scope: Default::default(),
        root: root.clone(),
        project_root: root.as_path().to_path_buf(),
        harness: harness.to_string(),
        session: session_id.to_string(),
        role: tool_provider::RouteRole::Legacy,
        trust,
        spawn_principal: AuthenticatedPrincipal::RouteBind {
            trust: bind_trust_sandbox_trust(trust),
            route_channel: 0,
            route_epoch: 0,
            project_root: root.as_path().to_path_buf(),
            harness: "opencode".to_string(),
            session_id: session_id.to_string(),
            principal_id: Some(match trust {
                BindTrust::FirstParty => "direct".to_string(),
                BindTrust::Untrusted => "unverified".to_string(),
            }),
        },
        consumer_elicitation_capable: false,
        held_reply: false,
        held_update: false,
        call_keepalive: false,
        call_yield: false,
        held_release: false,
        tool_result_body: false,
        disabled_tools: Arc::default(),
        run_scope: OnceLock::new(),
        call_mode: subc_protocol::call_mode::CallMode::Classic,
        scope: None,
        made_tool_call: AtomicBool::new(false),
        run_owner: None,
    }))
}

pub(super) fn progress_frame(request_id: &str, kind: ProgressKind, chunk: &str) -> PushFrame {
    PushFrame::Progress(ProgressFrame::new(request_id, kind, chunk))
}

pub(super) fn status_seq(frame: &PushFrame) -> Option<u64> {
    match frame {
        PushFrame::StatusChanged(status) => status.snapshot.get("seq").and_then(|v| v.as_u64()),
        _ => None,
    }
}

pub(super) fn completion_task(frame: &PushFrame) -> Option<&str> {
    match frame {
        PushFrame::BashCompleted(completion) => Some(completion.task_id.as_str()),
        _ => None,
    }
}

pub(super) fn push_frame_task_id(frame: &Frame) -> Option<String> {
    let body: serde_json::Value = serde_json::from_slice(&frame.body).expect("push body");
    body.get("task_id")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}
