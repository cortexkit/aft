//! What the commands share that change several files in one call.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::backup::{boundary::current_history_admission, CapturedRegularFile};
use crate::context::AppContext;
use crate::error::AftError;

pub(super) fn history_is_off(ctx: &AppContext) -> bool {
    let admission =
        current_history_admission().unwrap_or_else(|| ctx.backup().lock().history_admission());
    matches!(
        admission.require_generation(),
        Err(AftError::BackupsDisabled)
    )
}

/// A saved checkpoint is a recovery aid; rollback itself uses the preimages
/// held by the edit. Do not open the checkpoint store for an off request.
pub(super) fn save_rollback_checkpoint(
    ctx: &AppContext,
    session: &str,
    name: String,
    files: Vec<PathBuf>,
    captures: &mut HashMap<PathBuf, CapturedRegularFile>,
) -> Result<Option<String>, AftError> {
    let backup = ctx.backup().lock();
    match backup.history_admission().require_generation() {
        Ok(_) => {}
        Err(AftError::BackupsDisabled) => return Ok(None),
        Err(error) => return Err(error),
    }
    ctx.checkpoint()
        .lock()
        .create_from_captures(session, &name, files, &backup, captures)?;
    Ok(Some(name))
}

pub(super) fn delete_rollback_checkpoint(ctx: &AppContext, session: &str, name: Option<&str>) {
    if let Some(name) = name {
        ctx.checkpoint().lock().delete(session, name);
    }
}

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum SkipReason {
    DeniedFloor,
    /// The file isn't valid UTF-8, so it can't be edited as text.
    NotUtf8,
    /// The file couldn't be read, so whether it had to be edited is unknown.
    Unreadable,
}

/// A file that the call left out, for the reply's `skipped_files`.
#[derive(serde::Serialize)]
pub(super) struct SkippedFile {
    file: String,
    reason: SkipReason,
}

impl SkippedFile {
    pub(super) fn new(path: &Path, reason: SkipReason) -> Self {
        Self {
            file: path.display().to_string(),
            reason,
        }
    }

    pub(super) fn path(&self) -> &str {
        &self.file
    }
}

/// Name the skipped files in the reply, which then isn't complete.
pub(super) fn report_skipped_files(data: &mut serde_json::Value, skipped: &[SkippedFile]) {
    if !skipped.is_empty() {
        data["skipped_files"] = serde_json::json!(skipped);
        data["complete"] = serde_json::json!(false);
    }
}

/// Whether the change to `path` broke its syntax, given the verdict on the new
/// text. A file that already failed to parse, for example because the grammar
/// doesn't know its syntax, is not the change's fault.
pub(super) fn broke_syntax(valid: Option<bool>, path: &Path, original: &str) -> bool {
    valid == Some(false)
        && crate::edit::check_edited_source_syntax(path, original).valid != Some(false)
}

/// The undo steps of an operation that saves one for each file before it writes
/// the first. If it stops before that, for example because saving the next one
/// failed, dropping this discards them: the next undo would otherwise restore
/// files that never changed, and not the last real change.
#[must_use]
pub(super) struct UnwrittenSteps<'a> {
    ctx: &'a AppContext,
    session: &'a str,
    op_id: &'a str,
}

impl<'a> UnwrittenSteps<'a> {
    pub(super) fn new(ctx: &'a AppContext, session: &'a str, op_id: &'a str) -> Self {
        Self {
            ctx,
            session,
            op_id,
        }
    }

    /// Keep the steps, because the files are written from here on.
    pub(super) fn keep(self) {
        std::mem::forget(self);
    }
}

impl Drop for UnwrittenSteps<'_> {
    fn drop(&mut self) {
        self.ctx
            .backup()
            .lock()
            .discard_operation_entries(self.session, self.op_id);
    }
}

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
