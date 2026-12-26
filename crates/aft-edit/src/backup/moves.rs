//! Undo steps that delete a file the operation created, and what they need to
//! know when that file was moved there: until undo has put the source back, the
//! file at the destination can be the only copy.

use super::*;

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

    fn snapshot_tombstone(
        &mut self,
        session: &str,
        op_id: &str,
        path: &Path,
        moved_from: Option<&Path>,
        description: &str,
    ) -> Result<Option<String>, AftError> {
        let session = &*request_session(session)?;
        if !self.prepare_snapshot(session, path, Some(op_id), true)? {
            return Ok(None);
        }
        let key = canonicalize_key(path);
        let _disk_lock = self.begin_snapshot(session, &key)?;
        let created_dirs = path.parent().map(missing_parent_dirs).unwrap_or_default();
        let (id, order) = self.next_id_and_order();
        let mut entry = metadata_only_entry(id.clone(), order, description, op_id);
        entry.kind = BackupEntryKind::Tombstone;
        entry.created_dirs = created_dirs;
        entry.link_to = moved_from.map(canonicalize_key);

        self.persist_new_entry_locked(session, &key, entry)?;
        self.touch_session(session);

        Ok(Some(id))
    }

    /// True when undoing `top` would delete moved content, `live`, that is
    /// neither in the undo history of the file it came from nor back in that
    /// file. The source's backup can be gone while this step is still there,
    /// for example when later edits of the source filled its history.
    pub(super) fn deletes_the_only_copy(
        &self,
        session: &str,
        top: &BackupEntry,
        live: &PathFingerprint,
    ) -> bool {
        let Some(source) = moved_from(top) else {
            return false;
        };
        let resident = self
            .entries
            .get(session)
            .and_then(|files| files.get(source))
            .is_some_and(|stack| stack.iter().any(|entry| entry.op_id == top.op_id));
        // An operation undo already holds the source's stack lock, so read
        // without taking it. The history's index file is replaced atomically.
        let saved = || {
            self.read_stack_heads_from_disk_unlocked(session, source)
                .ok()
                .flatten()
                .is_some_and(|heads| heads.iter().any(|head| head.op_id == top.op_id))
        };
        !resident && !saved() && PathFingerprint::of_path(source) != *live
    }
}

/// Where the operation moved the file from that undoing `entry` deletes.
pub(super) fn moved_from(entry: &BackupEntry) -> Option<&PathBuf> {
    (entry.kind == BackupEntryKind::Tombstone)
        .then_some(entry.link_to.as_ref())
        .flatten()
}
