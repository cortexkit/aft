//! Undo steps of the path that an operation moves a file to, or creates. What
//! they need to know about a moved file: until undo has put the source back,
//! the file at the destination can be the only copy.

use super::*;

#[cfg(test)]
#[path = "moves_tests.rs"]
mod tests;

/// How the steps that delete a moved file describe themselves. AFT 0.75.0 and
/// older didn't record in them where the file came from.
const MOVED_FILE_DESCRIPTIONS: [&str; 4] = [
    "move_file: destination created during move",
    ": move destination backup",
    "hashline: MV created destination",
    "move_symbol: destination file created during move",
];

impl BackupStore {
    /// Record that `path` was created by the operation and should be removed
    /// if that operation is undone. No file content is captured.
    pub fn snapshot_op_tombstone(
        &mut self,
        session: &str,
        op_id: &str,
        path: &Path,
        description: &str,
    ) -> Result<Option<String>, AftError> {
        self.snapshot_tombstone(session, op_id, path, None, description)
    }

    /// Like [`Self::snapshot_op_tombstone`], for a file whose content the
    /// operation moves here from `source`, which it backs up too. Without that
    /// backup, undo doesn't simply delete the moved content.
    pub fn snapshot_move_destination(
        &mut self,
        session: &str,
        op_id: &str,
        path: &Path,
        source: &Path,
        description: &str,
    ) -> Result<Option<String>, AftError> {
        self.snapshot_tombstone(session, op_id, path, Some(source), description)
    }

    /// The operation is about to put the content of `source` at `path`, for
    /// which it already saved a step, for example because it removed another
    /// file there. Call it before the write. Undo of that step then keeps the
    /// moved content if it is the only copy. Without a step for `path`, because
    /// the backup policy skipped it, there is nothing to record.
    pub fn mark_move_destination(
        &mut self,
        session: &str,
        op_id: &str,
        path: &Path,
        source: &Path,
    ) -> Result<(), AftError> {
        refuse_storage_path(path)?;
        if matches!(
            self.history_admission().require_generation(),
            Err(AftError::BackupsDisabled)
        ) {
            return Ok(());
        }
        let source = canonicalize_key(source);
        self.update_step(session, op_id, &canonicalize_key(path), |step| {
            step.link_to = Some(source);
        })
        .map(|_| ())
    }

    /// Change what the operation's newest step for `key` records, on disk too.
    /// Returns false, having changed nothing, if there is no such step.
    pub(super) fn update_step(
        &mut self,
        session: &str,
        op_id: &str,
        key: &Path,
        change: impl FnOnce(&mut BackupEntry),
    ) -> Result<bool, AftError> {
        let admission = self.history_admission();
        let generation = match admission.require_generation() {
            Ok(generation) => generation,
            Err(AftError::BackupsDisabled) => return Ok(false),
            Err(error) => return Err(error),
        };
        if !self.append_allowed(admission) {
            return Ok(false);
        }
        let session = &*request_session(session)?;
        self.select_resident_namespace();
        let _disk_lock = self.acquire_stack_disk_lock(session, key)?;
        if !self.append_allowed(admission) {
            return Ok(false);
        }
        if !self.memory_stack_matches_disk(session, key) {
            self.ensure_stack_hydrated_locked(session, key)?;
        }
        let Some(mut stack) = self
            .entries
            .get_mut(session)
            .and_then(|files| files.remove(key))
        else {
            return Ok(false);
        };
        let step = stack.iter().rposition(|entry| {
            entry.history_generation == generation && entry.op_id.as_deref() == Some(op_id)
        });
        let mut result = Ok(());
        if let Some(step) = step {
            let before = stack[step].clone();
            change(&mut stack[step]);
            result = self.write_appended_snapshot_to_disk_locked(
                session,
                key,
                &stack,
                &[],
                None,
                stack.get(step),
            );
            if result.is_err() {
                stack[step] = before;
            }
        }
        self.restore_in_memory_stack(session, key, Some(stack));
        result.map(|()| step.is_some())
    }

    fn snapshot_tombstone(
        &mut self,
        session: &str,
        op_id: &str,
        path: &Path,
        moved_from: Option<&Path>,
        description: &str,
    ) -> Result<Option<String>, AftError> {
        let session = &*request_session(session)?;
        let Some(admitted) = self.prepare_snapshot(session, path, Some(op_id), true)? else {
            return Ok(None);
        };
        let key = canonicalize_key(path);
        let _disk_lock = self.begin_snapshot(session, &key)?;
        let created_dirs = path.parent().map(missing_parent_dirs).unwrap_or_default();
        let (id, order) = self.next_id_and_order();
        let mut entry = metadata_only_entry(id.clone(), order, description, Some(op_id));
        entry.kind = BackupEntryKind::Tombstone;
        entry.created_dirs = created_dirs;
        entry.link_to = moved_from.map(canonicalize_key);

        if !self.persist_new_entry_locked(session, &key, entry, admitted)? {
            return Ok(None);
        }
        self.touch_session(session);

        Ok(Some(id))
    }

    /// True when undoing `top` would delete or overwrite moved content, `live`,
    /// that is neither in the undo history of the file it came from nor back in
    /// that file. The source's backup can be gone while this step is still
    /// there, for example when later edits of the source filled its history.
    /// `restoring` lists the paths that this undo restores together.
    pub(super) fn deletes_the_only_copy(
        &self,
        session: &str,
        top: &BackupEntry,
        live: &PathFingerprint,
        restoring: &[PathBuf],
    ) -> bool {
        let Some(source) = moved_from(top) else {
            // Without a recorded source, only a file that this same undo puts
            // back with this content proves that there is another copy.
            return moved_from_unknown(top)
                && !restoring.iter().any(|path| {
                    self.entries
                        .get(session)
                        .and_then(|files| self.eligible_top(files.get(path)?))
                        .is_some_and(|entry| PathFingerprint::of_entry(entry) == *live)
                });
        };
        let resident = self
            .entries
            .get(session)
            .and_then(|files| files.get(source))
            .is_some_and(|stack| {
                stack.iter().any(|entry| {
                    entry.history_generation == top.history_generation && entry.op_id == top.op_id
                })
            });
        // An operation undo already holds the source's stack lock, so read
        // without taking it. The history's index file is replaced atomically.
        let saved = || {
            self.read_stack_heads_from_disk_unlocked(session, source)
                .ok()
                .flatten()
                .is_some_and(|heads| {
                    heads.iter().any(|head| {
                        head.history_generation == top.history_generation && head.op_id == top.op_id
                    })
                })
        };
        !resident && !saved() && PathFingerprint::of_path(source) != *live
    }
}

/// Where the operation moved the file from that undoing `entry` deletes or
/// overwrites.
pub(super) fn moved_from(entry: &BackupEntry) -> Option<&PathBuf> {
    entry
        .link_to
        .as_ref()
        .filter(|_| entry.kind != BackupEntryKind::HardLink)
}

/// Whether undoing `entry` deletes a moved file whose source an older AFT
/// didn't record. The patch tool puts its own name before the description, and
/// a run adds its tag after it.
fn moved_from_unknown(entry: &BackupEntry) -> bool {
    entry.kind == BackupEntryKind::Tombstone
        && entry.link_to.is_none()
        && MOVED_FILE_DESCRIPTIONS
            .iter()
            .any(|description| entry.description.contains(description))
}
