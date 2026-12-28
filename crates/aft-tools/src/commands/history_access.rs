use crate::backup::boundary::{
    current_history_admission, with_history_admission, HistoryAdmission,
};
use crate::context::AppContext;
use crate::protocol::{RawRequest, Response};

/// Route history refusals precede permission checks and agent history leases.
pub fn refusal(
    admission: HistoryAdmission,
    command: &str,
    params: &serde_json::Value,
    id: &str,
) -> Option<Response> {
    let command = command.strip_prefix("aft_").unwrap_or(command);
    let access = match command {
        "undo" | "undo_preview" | "edit_history" => admission.require_generation().map(drop),
        "checkpoint"
            if !params["files"]
                .as_array()
                .is_some_and(|files| files.iter().any(serde_json::Value::is_string)) =>
        {
            admission.require_generation().map(drop)
        }
        "checkpoint" | "checkpoint_paths" | "list_checkpoints" | "restore_checkpoint" => {
            admission.require_named()
        }
        _ => return None,
    };
    access
        .err()
        .map(|error| Response::error(id, error.code(), error.to_string()))
}

pub(super) fn with_access(
    req: &RawRequest,
    ctx: &AppContext,
    command: &str,
    run: impl FnOnce() -> Response,
) -> Response {
    let run = |admission| refusal(admission, command, &req.params, &req.id).unwrap_or_else(run);
    if let Some(admission) = current_history_admission() {
        return run(admission);
    }
    let admission = ctx.admit_local_history(ctx.config().harness.as_ref());
    with_history_admission(admission, || run(admission))
}
