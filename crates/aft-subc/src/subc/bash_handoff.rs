//! The terminal reply of a held bash call whose command now runs in the
//! background, shared by the live handoff and a release after a restart.

use super::*;

/// The terminal reply of a held bash call whose command now runs in the
/// background: `message`, then the task's kill deadline.
pub(super) fn background_handoff_frame(
    target: &drain::BashDetachTarget,
    identity: &RouteIdentity,
    route: RouteChannel,
    corr: u64,
    message: String,
) -> Result<WriterFrame, SubcError> {
    let result = background_handoff_result(target, message);
    build_tool_response_frame(
        target.ver,
        route,
        corr,
        target.flags,
        &result,
        identity.reply_policy(),
    )
}

/// The tool result [`background_handoff_frame`] sends. A held call released
/// after a runner restart records this same result as its late entry.
pub(in crate::subc) fn background_handoff_result(
    target: &drain::BashDetachTarget,
    message: String,
) -> ToolCallResult {
    let cached = target.reply_cache.snapshot();
    let response = Response::success(
        &target.request_id,
        json!({
            "output": format!(
                "{message}{}",
                crate::commands::bash_orchestrate::kill_deadline_note_from_parts(
                    cached.execution_note.as_deref(),
                    cached.deadline,
                    target.worker_session,
                ),
            ),
            "task_id": target.task_id,
            "status": "running",
        }),
    );
    // The module loop awaits this reply itself, not a separate wait task.
    // Even awaiting a blocking-pool read here would stop it serving other
    // routes. Metadata writers publish the note and capture inputs before
    // releasing task state; only pure response formatting happens here.
    let response = if cached.inputs_captured == Some(false) {
        if let Some(terminal) = cached
            .uncaptured_terminal
            .or(cached.uncaptured_terminal_facts)
        {
            crate::commands::bash_orchestrate::foreground_result_response(
                &target.request_id,
                (*terminal).clone(),
            )
        } else {
            with_capture_warning(&response)
        }
    } else {
        response
    };
    bash_result_from_response(response, &target.format_context)
}

/// The detach text a person's message gets for the held call `target`.
pub(in crate::subc) fn person_detach_message(target: &drain::BashDetachTarget) -> String {
    crate::commands::bash_orchestrate::format_wait_detach_message(
        &target.task_id,
        target.worker_session,
        target
            .format_context
            .bash_watch_available
            .unwrap_or(target.worker_session),
    )
}
