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
    ExplicitRunon,
}

/// Keeps a launch's completion off the notice path while the caller can still
/// receive that same failure inline. The hold follows the selected reply, not
/// the remote worker; handing back a live task or losing the reply releases it.
pub(in crate::bash_background) struct LaunchReply {
    state: Mutex<ReplyState>,
    track_explicit_runon: bool,
}

impl LaunchReply {
    pub(in crate::bash_background) fn new(track_explicit_runon: bool) -> Self {
        Self {
            state: Mutex::new(ReplyState::Open),
            track_explicit_runon,
        }
    }

    pub(super) fn hold(&self, registry: &BgTaskRegistry, task: Arc<BgTask>, kind: LaunchKind) {
        if matches!(kind, LaunchKind::ExplicitRunon) && !self.track_explicit_runon {
            return;
        }
        let mut state = self.state.lock().unwrap();
        if matches!(*state, ReplyState::Open) {
            if let Some(hold) = registry.hold_inline_result(task) {
                *state = ReplyState::Holding(hold, kind);
            }
        }
    }

    pub(in crate::bash_background) fn select(&self, response: Option<&mut Response>) {
        let state = std::mem::replace(&mut *self.state.lock().unwrap(), ReplyState::Closed);
        let (ReplyState::Holding(hold, kind), Some(response)) = (state, response) else {
            return;
        };
        let code = response.data["code"].as_str().unwrap_or_default();
        let Some(message) = response.data["message"].as_str().filter(|s| !s.is_empty()) else {
            return;
        };
        let is_failure = match kind {
            LaunchKind::ExplicitRunon => {
                super::RemoteRefusal::is_code(code)
                    && response.data["task_id"].as_str() == Some(hold.task.task_id.as_str())
            }
            LaunchKind::LocalFailure => {
                matches!(
                    code,
                    "execution_failed"
                        | "sandbox_unavailable"
                        | "internal_error"
                        | crate::process_spawn::NO_FILE_HANDLES_CODE
                ) || hold.task.lock_state().is_ok_and(|state| {
                    // The sudo handler unwraps a refusal into its original
                    // code and message. A handoff error is not that refusal.
                    state
                        .metadata
                        .status_reason
                        .as_deref()
                        .and_then(|reason| reason.split_once(": "))
                        == Some((code, message))
                })
            }
        };
        if response.success || !is_failure {
            return;
        }
        response.notices.launch_failure = Some(Arc::new(FailureReceipt {
            hold: Arc::new(hold),
            message: message.to_owned(),
        }));
    }
}

impl BgTaskRegistry {
    pub(super) fn finish_local_launch_failure(
        &self,
        metadata: &mut PersistedTask,
        paths: &TaskPaths,
        canonical_project_root: std::path::PathBuf,
        reason: &str,
        secrets: &crate::log_redact::SecretValues,
    ) -> String {
        let secrets = self.with_chat_output_masks(&metadata.session_id, secrets.clone());
        let reason = crate::log_redact::aft_redactor(&secrets.redact(reason)).into_owned();
        if super::super::spawn_receipt_committed() {
            metadata.notify_on_completion = true;
            metadata.mark_terminal(super::BgTaskStatus::Failed, None, Some(reason.clone()));
            let _ = self.persist_task(paths, metadata);
            self.register_failed_local_launch(metadata, paths, canonical_project_root);
        } else {
            let _ = super::delete_task_bundle(paths);
        }
        reason
    }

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
