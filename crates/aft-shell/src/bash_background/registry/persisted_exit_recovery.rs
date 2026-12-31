use super::*;

/// A pipe launch with no durable child identity can fail before the registry
/// publishes a result. Only recover already-delivered local records here;
/// replay still owns settlement of awaited and remote launches.
pub(super) fn abandoned_delivered_launch(metadata: &PersistedTask, now_ms: u64) -> bool {
    use crate::process_identity::{probe_process, ProcessLiveness};

    metadata.status == BgTaskStatus::Starting
        && metadata.mode == BgMode::Pipes
        && metadata.remote.is_none()
        && metadata.completion_delivered
        && metadata.child_pid.is_none()
        && metadata.pgid.is_none()
        && now_ms.saturating_sub(metadata.started_at) >= PERSISTED_GC_GRACE.as_millis() as u64
        && metadata
            .launch_owner
            .as_ref()
            .is_none_or(|owner| probe_process(owner.pid).0 == ProcessLiveness::Gone)
        && !task_db_write_order_is_live(&metadata.session_id, &metadata.task_id)
}

/// Reconcile an unloaded task after the sweep has ruled out a live owner.
pub(super) fn recover(
    metadata: &PersistedTask,
    paths: &TaskPaths,
    past_modification_grace: bool,
    now_ms: u64,
) -> Option<PersistedTask> {
    #[cfg(unix)]
    let updated = {
        let mut candidate = metadata.clone();
        if !super::super::detached_output::replay_status(&mut candidate, paths) {
            return None;
        }
        candidate
    };
    #[cfg(unix)]
    let metadata = &updated;
    match read_exit_marker(paths).ok()? {
        Some(marker) => {
            let mut terminal =
                terminal_metadata_from_found_marker(metadata.clone(), paths, marker, None);
            if metadata.status == BgTaskStatus::Starting {
                terminal.completion_delivered = true;
            }
            Some(terminal)
        }
        None if metadata.status == BgTaskStatus::Starting => {
            // Replay gives the same result when a pipe launch never released
            // a child identity. Do not enqueue an already-delivered result.
            let mut terminal = metadata.clone();
            terminal.mark_terminal(BgTaskStatus::Failed, None, Some("spawn aborted".into()));
            terminal.completion_delivered = true;
            Some(terminal)
        }
        None if past_modification_grace
            && now_ms.saturating_sub(metadata.started_at)
                >= PERSISTED_GC_GRACE.as_millis() as u64
            && replay_liveness::recorded_local_task_is_gone(metadata) =>
        {
            let mut terminal = metadata.clone();
            let reason = restart_fate_unknown_reason(metadata, paths);
            terminal.mark_terminal(BgTaskStatus::FateUnknown, None, Some(reason.clone()));
            // Keep the result deliverable while leaving the unobserved exit artifact untouched.
            terminal.completion_delivered |= metadata.completion_delivered;
            terminal.exit_marker_unavailable = Some(reason);
            Some(terminal)
        }
        None => None,
    }
}
