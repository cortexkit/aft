//! The terminal reply of a held bash call whose command now runs in the
//! background, shared by the live handoff and a release after a restart.

use super::*;

pub(in crate::subc) struct DisplayHandoff {
    registry: crate::bash_background::BgTaskRegistry,
    task_id: String,
    status: Option<String>,
}

impl DisplayHandoff {
    pub(super) fn running(
        registry: &crate::bash_background::BgTaskRegistry,
        task_id: &str,
    ) -> Self {
        Self {
            registry: registry.clone(),
            task_id: task_id.to_owned(),
            status: Some("running".to_owned()),
        }
    }

    pub(super) fn for_reply(
        registry: &crate::bash_background::BgTaskRegistry,
        response: &Response,
    ) -> Option<Self> {
        Some(Self {
            registry: registry.clone(),
            task_id: response.data["task_id"].as_str()?.to_owned(),
            status: response.data["status"].as_str().map(str::to_owned),
        })
    }

    pub(super) fn matches_reply(&self, response: &Response) -> bool {
        response.data["task_id"].as_str() == Some(self.task_id.as_str())
    }

    pub(in crate::subc) fn publish(
        self,
        key: crate::db::call_ledger::Key,
        held: bool,
        error: bool,
        reason: Option<String>,
    ) {
        // A deadline can end the foreground wait while task state or output is
        // still slow to read. Work off the route writer, and publish display
        // only after capture attaches the task facts to the original call.
        tokio::task::spawn_blocking(move || {
            self.registry
                .capture_display_reply_for_task(&self.task_id, self.status.as_deref());
            super::super::rich_ui::display::reply(&key, held, error, reason.as_deref());
        });
    }
}

/// The terminal reply of a held bash call whose command now runs in the
/// background: `message`, then the task's kill deadline.
pub(super) fn background_handoff_frame(
    target: &drain::BashDetachTarget,
    identity: &RouteIdentity,
    route: RouteChannel,
    corr: u64,
    message: String,
) -> Result<WriterFrame, SubcError> {
    let mut result = background_handoff_result(target, message);
    tool_dispatch::harness_display::attach_running_bash(identity, &mut result);
    let mut frame = build_tool_response_frame(
        target.ver,
        route,
        corr,
        target.flags,
        &result,
        identity.reply_policy(),
    )?;
    frame.bash_display_handoff = DisplayHandoff::for_reply(&target.registry, &result.response);
    Ok(frame)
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
            crate::commands::bash_orchestrate::with_input_advice(&response, cached.inputs_copied)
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
        target.format_context.bash_hint_names,
    )
}
