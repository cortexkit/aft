use super::{terminal_watch_ack::InlineWatch, BgTask, BgTaskRegistry, PersistedTask, TaskPaths};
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
    #[cfg(unix)]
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
        let code = response.data["code"].as_str().unwrap_or_default();
        let is_failure = match kind {
            #[cfg(unix)]
            LaunchKind::ExplicitRunon => {
                super::RemoteRefusal::is_code(code)
                    && response.data["task_id"].as_str() == Some(hold.task.task_id.as_str())
            }
            LaunchKind::LocalFailure => matches!(
                code,
                "execution_failed"
                    | "sandbox_unavailable"
                    | "internal_error"
                    | crate::process_spawn::NO_FILE_HANDLES_CODE
            ),
        };
        if response.success || !is_failure {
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

impl BgTaskRegistry {
    pub(super) fn register_failed_local_launch(
        &self,
        metadata: &PersistedTask,
        paths: &TaskPaths,
        canonical_project_root: std::path::PathBuf,
    ) {
        let _ = self.insert_registered_task(
            metadata.clone(),
            paths.clone(),
            true,
            None,
            canonical_project_root,
            Some(LaunchKind::LocalFailure),
        );
        self.record_live_delivery_session(&metadata.session_id);
        self.enqueue_completion_if_needed(metadata, Some(paths), true);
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
    // The call that got this reply also hands its task to the background, on
    // another thread. Set the mark before acknowledging: a promotion that runs
    // later then keeps the result delivered, and one that ran earlier reopened
    // the notice, which the acknowledgement below closes.
    if let Ok(mut state) = task.lock_state() {
        state.launch_failure_written = state.metadata.is_terminal();
    }
    hold.registry
        .ack_terminal_result_for_session(&task.task_id, &task.session_id);
}
