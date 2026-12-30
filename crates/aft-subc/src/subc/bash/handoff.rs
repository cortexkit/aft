//! Wire reply for a shell that is still running after its held call ends.

use super::*;
use crate::bash_background::registry::BashDrainReplyState;

/// A tool-provider call ends successfully when AFT takes over delivery of
/// the running command's completion. Bridge clients still read `detached`.
pub(in crate::subc) fn build_drain_detach_reply(
    target: &drain::BashDetachTarget,
    identity: &RouteIdentity,
    route: RouteChannel,
    corr: u64,
) -> Result<WriterFrame, SubcError> {
    let mut reply = if identity.role == tool_provider::RouteRole::ToolProviderV1 {
        let cached = target.reply_cache.snapshot();
        let text = detached_call_message(target, &cached);
        let mut result = ToolCallResult {
            response: Response::success(
                &target.request_id,
                json!({"task_id": target.task_id, "status": "running", "output": text, "mode": cached.mode}),
            ),
            text,
        };
        super::super::tool_dispatch::harness_display::attach_running_bash(identity, &mut result);
        build_tool_response_frame(
            target.ver,
            route,
            corr,
            target.flags,
            &result,
            identity.reply_policy(),
        )?
    } else {
        build_detached_frame(target, route.channel, route.epoch, corr)?.into()
    };
    reply.bash_drain_detach = true;
    reply.bash_drain_notice_session = (!target.run_scoped).then(|| target.session_id.clone());
    Ok(reply)
}

/// The legacy bridge's transport reply to a restart handoff.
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
            &ErrorBody::new(
                "detached",
                detached_call_message(target, &target.reply_cache.snapshot()),
            )
            .with_detail(json!({"task_id": target.task_id, "late_results": target.late_results})),
        )
        .map_err(SubcError::Json)?,
    )
    .map_err(SubcError::FrameBuild)
}

/// The text of a restart handoff, formatted only from values the task
/// published with its metadata: the module loop must not read task state.
fn detached_call_message(target: &drain::BashDetachTarget, cached: &BashDrainReplyState) -> String {
    format!(
        "{}{}",
        format_detached_call_message(
            &target.task_id,
            cached.remote.as_ref(),
            (cached.inputs_captured == Some(false)).then(|| {
                crate::commands::bash_orchestrate::remote_input_advice(cached.inputs_copied)
            }),
            target.worker_session,
            target
                .format_context
                .bash_watch_available
                .unwrap_or(target.worker_session),
            target.format_context.bash_hint_names,
        ),
        crate::commands::bash_orchestrate::kill_deadline_note_from_parts(
            cached.execution_note.as_deref(),
            cached.deadline,
            target.worker_session,
        ),
    )
}
