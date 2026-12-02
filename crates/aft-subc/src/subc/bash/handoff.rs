//! Wire reply for a shell that is still running after its held call ends.

use super::*;

/// The `detached` error for a held call the server completes, answered by the
/// module loop while AFT restarts. The task ID also goes in the message: the
/// runner shows the agent only the code and message, so a task ID carried
/// only in `detail` left the caller unable to watch, read or stop the
/// command that keeps running.
pub(super) fn build_detached_frame(
    target: &drain::BashDetachTarget,
    channel: u16,
    epoch: u32,
    corr: u64,
) -> Result<Frame, SubcError> {
    Frame::build_with_version(
        target.ver,
        FrameType::Error,
        target.flags,
        channel,
        epoch,
        corr,
        serde_json::to_vec(
            &ErrorBody::new("detached", detached_call_message(target)).with_detail(
                json!({"task_id": target.task_id, "late_results": target.late_results}),
            ),
        )
        .map_err(SubcError::Json)?,
    )
    .map_err(SubcError::FrameBuild)
}

/// The text of a `detached` error, formatted only from values the task
/// published with its metadata: the module loop must not read task state.
fn detached_call_message(target: &drain::BashDetachTarget) -> String {
    let cached = target.reply_cache.snapshot();
    format!(
        "{}{}",
        format_detached_call_message(
            &target.task_id,
            cached.remote.as_ref(),
            cached.inputs_captured == Some(false),
            target.worker_session,
            target
                .format_context
                .bash_watch_available
                .unwrap_or(target.worker_session),
        ),
        crate::commands::bash_orchestrate::kill_deadline_note_from_parts(
            cached.execution_note.as_deref(),
            cached.deadline,
            target.worker_session,
        ),
    )
}
