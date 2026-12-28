use crate::backup::boundary::{
    current_history_admission, with_history_admission, HistoryAdmission,
};
use crate::context::AppContext;
use crate::protocol::{RawRequest, Response};

fn needs_generation(command: &str, params: &serde_json::Value) -> Option<bool> {
    let command = command.strip_prefix("aft_").unwrap_or(command);
    let explicit_files = |include_path| {
        (include_path
            && params["path"]
                .as_str()
                .is_some_and(|path| !path.trim().is_empty()))
            || params["files"].as_array().is_some_and(|files| {
                files.iter().any(|file| {
                    file.as_str()
                        .is_some_and(|path| !include_path || !path.trim().is_empty())
                })
            })
    };
    Some(match command {
        "undo" | "undo_preview" | "edit_history" => true,
        "checkpoint" => !explicit_files(false),
        "checkpoint_paths" | "list_checkpoints" | "restore_checkpoint" => false,
        "safety" => match params["op"].as_str()? {
            "undo" | "history" => true,
            "checkpoint" => !explicit_files(true),
            "list" | "restore" => false,
            _ => return None,
        },
        _ => return None,
    })
}

pub fn uses_history(command: &str, params: &serde_json::Value) -> bool {
    let command = command.strip_prefix("aft_").unwrap_or(command);
    needs_generation(command, params).is_some()
        || matches!(command, "status" | "safety_purge_paths" | "safety")
        || (!matches!(command, "configure" | "tool_call")
            && !crate::command_lane_policy::is_read_only_command(command))
}

/// Route history refusals precede permission checks and agent history leases.
pub fn refusal(
    admission: HistoryAdmission,
    command: &str,
    params: &serde_json::Value,
    id: &str,
) -> Option<Response> {
    let access = if needs_generation(command, params)? {
        admission.require_generation().map(drop)
    } else {
        admission.require_named()
    };
    access
        .err()
        .map(|error| Response::error(id, error.code(), error.to_string()))
}

/// A pre-queue refusal is limited to known off. A transient record failure
/// must reach the executor, where its unfinished commit can be retried.
pub fn off_refusal(
    ctx: &AppContext,
    harness: &crate::harness::Harness,
    command: &str,
    params: &serde_json::Value,
    id: &str,
) -> Option<Response> {
    needs_generation(command, params)?;
    let admission = ctx.peek_local_history(harness)?;
    refusal(admission, command, params, id)
        .filter(|response| response.data["code"] == "backups_disabled")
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
