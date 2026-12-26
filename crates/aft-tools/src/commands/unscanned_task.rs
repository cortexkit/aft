//! A session's own background command that the scan of saved folders has not
//! reached yet.

use crate::context::AppContext;

/// Restore `task_id` for `session` if that scan still runs. Returns whether it
/// is worth asking the registry for the task again.
pub(super) fn recover(ctx: &AppContext, session: &str, task_id: &str) -> bool {
    let config = ctx.config();
    let Some(project_root) = config.project_root.as_deref() else {
        return false;
    };
    let harness = crate::bash_background::route_harness()
        .or_else(|| config.harness.clone())
        .map(|harness| harness.storage_segment());
    ctx.bash_background().recover_task_ahead_of_scan(
        &crate::bash_background::task_storage_dir(ctx),
        session,
        task_id,
        project_root,
        harness.as_deref(),
    )
}
