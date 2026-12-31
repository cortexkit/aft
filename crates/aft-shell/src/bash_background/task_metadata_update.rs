//! Task metadata updates that preserve terminal execution facts.

use super::*;

impl PersistedTask {
    #[doc(hidden)]
    pub fn lifecycle_scope(&self) -> Option<&subc_protocol::scope::ScopeStamp> {
        self.lifecycle_scope.as_ref().or(self.scope.as_ref())
    }
}

pub fn update_task_at<F>(task: &ResolvedTask, update: F) -> io::Result<PersistedTask>
where
    F: FnOnce(&mut PersistedTask),
{
    let saved = read_task_at(task)?;
    update_task_from(task, saved, update)
}

/// [`update_task_at`], starting from `metadata` instead of the saved record.
/// It is for a finished task whose newest results are only in memory: what
/// they say about the execution is as immutable as what the record says.
pub(in crate::bash_background) fn update_task_from<F>(
    task: &ResolvedTask,
    mut metadata: PersistedTask,
    update: F,
) -> io::Result<PersistedTask>
where
    F: FnOnce(&mut PersistedTask),
{
    let original_terminal = metadata.is_terminal();
    let original = metadata.clone();
    update(&mut metadata);
    metadata.schema_version = SCHEMA_VERSION;
    if original_terminal {
        // Terminal execution facts are immutable; delivery bookkeeping can
        // still advance as a consumer receives or acknowledges the result.
        // Live descendants may also follow a confirmed module rename without
        // changing the terminal command's original spawn identity.
        let lifecycle_scope = metadata.lifecycle_scope.clone();
        let completion_delivered = metadata.completion_delivered;
        let awaited_work = metadata.awaited_work;
        let runner_completion_offers = metadata
            .runner_completion_offers
            .max(original.runner_completion_offers);
        let runner_completion_delivery = metadata.runner_completion_delivery.clone();
        let runner_completion_notice = original
            .runner_completion_notice
            .clone()
            .or(metadata.runner_completion_notice);
        let runner_notice_policy = original
            .runner_notice_policy
            .or(metadata.runner_notice_policy);
        let runner_reminder_elapsed_ms = original
            .runner_reminder_elapsed_ms
            .max(metadata.runner_reminder_elapsed_ms);
        let runner_reminder_sends = std::mem::take(&mut metadata.runner_reminder_sends);
        metadata = original;
        metadata.lifecycle_scope = lifecycle_scope;
        metadata.completion_delivered = completion_delivered;
        metadata.awaited_work = awaited_work;
        metadata.runner_completion_offers = runner_completion_offers;
        metadata.runner_completion_notice = runner_completion_notice;
        metadata.runner_completion_delivery = runner_completion_delivery;
        metadata.runner_notice_policy = runner_notice_policy;
        metadata.runner_reminder_elapsed_ms = runner_reminder_elapsed_ms;
        metadata.runner_reminder_sends = runner_reminder_sends;
        metadata.schema_version = SCHEMA_VERSION;
    }
    write_task_at(task, &metadata)?;
    Ok(metadata)
}

impl PersistedTask {
    pub(in crate::bash_background) fn program_door_blocks_restart_preview(&self) -> bool {
        #[cfg(unix)]
        return self
            .program_door_may_have_password
            .unwrap_or(self.program_door_results.is_some());
        #[cfg(not(unix))]
        false
    }

    pub(crate) fn has_safe_completion_redaction_after_restart(&self) -> bool {
        if self.completion_has_secret_placeholders != Some(false) {
            return false;
        }
        if self.completion_has_non_ticket_env_secrets != Some(false) {
            return false;
        }
        match self.completion_has_env_secrets {
            Some(false) => true,
            Some(true) => self
                .completion_ticket_digest
                .as_deref()
                .is_some_and(|digest| {
                    digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
                }),
            None => false,
        }
    }
}
