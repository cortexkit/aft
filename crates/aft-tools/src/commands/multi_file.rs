//! What the commands share that change several files in one call.

use std::path::{Path, PathBuf};

use crate::context::AppContext;

/// Discard the undo steps that the failed operation `op_id` saved for `files`,
/// except for the ones in `left`, which a rollback could not put back. Undo
/// still offers their old text. A step for any other file would restore
/// something that did not change, in the place of the last real change.
pub(super) fn discard_undo_steps_except<'a>(
    ctx: &AppContext,
    session: &str,
    op_id: &str,
    files: impl IntoIterator<Item = &'a Path>,
    left: &[(PathBuf, String)],
) {
    let mut backup = ctx.backup().lock();
    if left.is_empty() {
        backup.discard_operation_entries(session, op_id);
        return;
    }
    for path in files {
        if left.iter().all(|(kept, _)| kept != path) {
            backup.discard_latest_operation_entry_for_path(session, op_id, path);
        }
    }
}

/// The files that a rollback could not put back, each with the reason.
pub(super) fn describe_left(left: &[(PathBuf, String)]) -> Option<String> {
    let files: Vec<_> = left
        .iter()
        .map(|(path, reason)| format!("{}: {reason}", path.display()))
        .collect();
    (!files.is_empty()).then(|| files.join("; "))
}
