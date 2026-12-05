//! Route fixtures shared by the library and integration harnesses.

use super::*;
use crate::protocol::{BashCompletedFrame, BgTaskStatus, StatusChangedFrame};
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

pub struct GateWrite<W> {
    pub inner: W,
    pub armed: Arc<AtomicBool>,
    pub entered: Option<oneshot::Sender<()>>,
    pub release: oneshot::Receiver<()>,
    pub passed: bool,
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

pub fn status_frame(seq: u64) -> PushFrame {
    status_frame_with_session(seq, None)
}

pub fn status_frame_with_session(seq: u64, session_id: Option<&str>) -> PushFrame {
    PushFrame::StatusChanged(StatusChangedFrame {
        frame_type: "status_changed",
        session_id: session_id.map(str::to_string),
        snapshot: json!({ "seq": seq }),
    })
}

pub fn completion_frame(task_id: &str) -> PushFrame {
    completion_frame_with_session(task_id, "session-1")
}

pub fn completion_frame_with_session(task_id: &str, session_id: &str) -> PushFrame {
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

pub fn progress_routes(
    root: &ProjectRootId,
    count: u16,
) -> (
    HashMap<RouteChannel, RouteIdentity>,
    HashMap<ProjectRootId, HashSet<RouteChannel>>,
) {
    // Even routes sharing a session must not receive each other's output.
    let routes: HashMap<_, _> = (1..=count)
        .map(|channel| (route_key(channel, 7), route_identity(root, "same-session")))
        .collect();
    let roots = HashMap::from([(root.clone(), routes.keys().copied().collect())]);
    (routes, roots)
}

pub fn route_identity(root: &ProjectRootId, session_id: &str) -> RouteIdentity {
    route_identity_with_trust(root, session_id, BindTrust::FirstParty)
}

pub fn completion_task(frame: &PushFrame) -> Option<&str> {
    match frame {
        PushFrame::BashCompleted(completion) => Some(completion.task_id.as_str()),
        _ => None,
    }
}

pub fn push_frame_task_id(frame: &Frame) -> Option<String> {
    let body: serde_json::Value = serde_json::from_slice(&frame.body).expect("push body");
    body.get("task_id")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

pub fn route_identity_with_trust(
    root: &ProjectRootId,
    session_id: &str,
    trust: BindTrust,
) -> RouteIdentity {
    route_identity_with_harness(root, session_id, trust, "opencode")
}

pub fn route_identity_with_harness(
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
            trust: trust.sandbox_trust(),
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
