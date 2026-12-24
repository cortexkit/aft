use super::{terminal_watch_ack::InlineWatch, BgTask, BgTaskRegistry, RemoteRefusal};
use aft_base::{pending_notices::NoticeAcknowledgment, protocol::Response};
use serde_json::Value;
use std::sync::{Arc, Mutex};

enum ReplyState {
    Open,
    Holding(InlineWatch, LaunchKind),
    Closed,
}

#[derive(Clone, Copy)]
pub(in crate::bash_background) enum LaunchKind {
    LocalFailure,
    ExplicitRunon,
}

/// Keeps a launch's completion off the notice path while the caller can still
/// receive that same failure inline. The hold follows the selected reply, not
/// the remote worker; handing back a live task or losing the reply releases it.
pub(in crate::bash_background) struct LaunchReply(Mutex<ReplyState>);

impl Default for LaunchReply {
    fn default() -> Self {
        Self(Mutex::new(ReplyState::Open))
    }
}

impl LaunchReply {
    pub(super) fn hold(&self, registry: &BgTaskRegistry, task: Arc<BgTask>, kind: LaunchKind) {
        let mut state = self.0.lock().unwrap();
        if matches!(*state, ReplyState::Open) {
            if let Some(hold) = registry.hold_inline_result(task) {
                *state = ReplyState::Holding(hold, kind);
            }
        }
    }

    pub(in crate::bash_background) fn select(&self, response: Option<&mut Response>) {
        let state = std::mem::replace(&mut *self.0.lock().unwrap(), ReplyState::Closed);
        let (ReplyState::Holding(hold, kind), Some(response)) = (state, response) else {
            return;
        };
        if response.success
            || matches!(kind, LaunchKind::ExplicitRunon)
                && (response.data["task_id"].as_str() != Some(&hold.task.task_id)
                    || !response.data["code"]
                        .as_str()
                        .is_some_and(RemoteRefusal::is_code))
        {
            return;
        }
        if let Some(message) = response.data["message"].as_str().filter(|s| !s.is_empty()) {
            response.notices.launch_failure = Some(Arc::new(FailureReceipt {
                hold: Arc::new(hold),
                message: message.to_owned(),
            }));
        }
    }
}

#[derive(Debug)]
struct FailureReceipt {
    hold: Arc<InlineWatch>,
    message: String,
}

impl NoticeAcknowledgment for FailureReceipt {
    fn commit_written_text(&self, text: &str) {
        if text.starts_with(&self.message) {
            commit(&self.hold);
        }
    }

    fn commit_written_frame(&self, body: &[u8]) -> Option<tokio::task::JoinHandle<()>> {
        let body: Value = serde_json::from_slice(body).ok()?;
        let visible = body["structuredContent"]["message"].as_str() == Some(&self.message)
            || body["content"].as_array().is_some_and(|parts| {
                parts
                    .iter()
                    .filter_map(|part| part["text"].as_str())
                    .any(|text| text.starts_with(&self.message))
            });
        if !visible {
            return None;
        }
        let hold = Arc::clone(&self.hold);
        Some(tokio::task::spawn_blocking(move || commit(&hold)))
    }
}

fn commit(hold: &InlineWatch) {
    let task = &hold.task;
    let _identity = super::super::task_identity_scope(task.launching_identity.clone());
    hold.registry
        .ack_terminal_result_for_session(&task.task_id, &task.session_id);
}
