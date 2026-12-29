//! Undo steps that hold only a link, not the text that undo would have to put
//! back.
//!
//! An edit through a link changes the file that the link leads to, and its step
//! is saved for that file. Up to AFT 0.75 it was saved for the link, and then
//! it holds only the link. Restoring that changes nothing, so an undo that
//! meets such a step must not count it as restored. It drops the step, so that
//! the next undo reaches the one below.

use super::{
    canonicalize_key, request_session, BackupEntry, BackupEntryKind, BackupStore, OperationPlan,
    PathFingerprint,
};
use crate::error::AftError;
use std::path::{Path, PathBuf};

/// Whether `entry`, a step of `path`, belongs to an edit through a link and
/// holds only the link.
fn holds_only_the_link(entry: &BackupEntry, path: &Path) -> bool {
    if entry.kind != BackupEntryKind::Symlink {
        return false;
    }
    let link = PathFingerprint::of_entry(entry);
    match &entry.post_state {
        // Deleting or moving the link itself leaves nothing at the path. Such
        // a step may also have been cut short before it was noted.
        None | Some(PathFingerprint::Absent) => false,
        // An edit left the link in place. If AFT stopped before the edit was
        // finished, the step names the text that was to be written instead.
        Some(left) => *left == link || PathFingerprint::of_path(path) == link,
    }
}

impl BackupStore {
    /// The path under which the newest step is saved that a caller means with
    /// `path`. If a link stands there, that can be the file it leads to, or the
    /// link itself, for example if it was deleted once.
    pub fn newest_step_path(&self, session: &str, path: &Path) -> Result<PathBuf, AftError> {
        self.history_admission().require_generation()?;
        let named = path.to_path_buf();
        let session = request_session(session)?;
        // The steps are found by name. Only a link needs a look at the disk,
        // and a network folder gets none without a permission.
        if aft_base::network_share::withheld(path) || !path.is_symlink() {
            return Ok(named);
        }
        // Also finds the place of a target that is missing by now.
        let target = aft_base::policy_path::policy_path(path);
        if self.newest_step_order(&session, &target) > self.newest_step_order(&session, path) {
            Ok(target)
        } else {
            Ok(named)
        }
    }

    fn newest_step_order(&self, session: &str, path: &Path) -> Option<u128> {
        let key = canonicalize_key(path);
        // If the last change was one of only the case of the name, the step is
        // still kept under the old name.
        let saved = self
            .latest_head_for_key(session, &self.undo_key(session, path))
            .map(|head| head.order);
        let skipped = self
            .skips(session)
            .into_iter()
            .filter(|skip| skip.path == key)
            .map(|skip| skip.order)
            .max();
        saved.max(skipped)
    }

    /// Whether the newest step of `path` holds only a link, not the text that
    /// an edit through it replaced.
    pub fn newest_step_is_only_a_link(&self, session: &str, path: &Path) -> Result<bool, AftError> {
        Ok(self
            .try_history(session, path)?
            .last()
            .is_some_and(|entry| holds_only_the_link(entry, path)))
    }

    /// Drop the newest step of `path` if it holds only a link. Returns whether
    /// it did.
    pub fn drop_link_step(&mut self, session: &str, path: &Path) -> Result<bool, AftError> {
        self.history_admission().require_generation()?;
        let session = &*request_session(session)?;
        self.run_restore_maintenance()?;
        let key = canonicalize_key(path);
        let _disk_lock = self.acquire_stack_disk_lock(session, &key)?;
        self.ensure_stack_hydrated_locked(session, &key)?;
        let Some(backup_id) = self.link_step(session, &key) else {
            return Ok(false);
        };
        self.commit_restored_backup_locked(session, &key, &backup_id)?;
        Ok(true)
    }

    /// Drop the steps of `plan` that hold only a link, and add their paths to
    /// `dropped`. Returns what is left of the plan, or `None` if nothing is.
    pub fn drop_link_steps(
        &mut self,
        session: &str,
        mut plan: OperationPlan,
        dropped: &mut Vec<PathBuf>,
    ) -> Result<Option<OperationPlan>, AftError> {
        self.history_admission().require_generation()?;
        let session = &*request_session(session)?;
        if !plan
            .keys
            .iter()
            .any(|key| self.link_step(session, key).is_some())
        {
            return Ok(Some(plan));
        }
        let (_disk_locks, current) = self.select_last_operation_locked(session)?;
        if current != plan {
            // The restore refuses a plan that is out of date, and the caller
            // then makes a new one.
            return Ok(Some(plan));
        }
        for key in std::mem::take(&mut plan.keys) {
            let Some(backup_id) = self.link_step(session, &key) else {
                plan.keys.push(key);
                continue;
            };
            self.commit_restored_backup_locked(session, &key, &backup_id)?;
            plan.tops.retain(|top| *top != backup_id);
            plan.touched.retain(|path| *path != key);
            dropped.push(key);
        }
        Ok((!plan.keys.is_empty()).then_some(plan))
    }

    /// The newest loaded step of `key`, if it holds only a link.
    fn link_step(&self, session: &str, key: &Path) -> Option<String> {
        let top = self.eligible_top(self.entries.get(session)?.get(key)?)?;
        holds_only_the_link(top, key).then(|| top.backup_id.clone())
    }
}
