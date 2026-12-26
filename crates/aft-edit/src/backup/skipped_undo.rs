//! Undo steps without the text that an undo would have to put back: the backup
//! was skipped, or it holds only a link.
//!
//! An edit through a link changes the file that the link leads to, and its step
//! is saved for that file. Up to AFT 0.75 it was saved for the link, and then
//! it holds only the link. Restoring that changes nothing, so an undo that
//! meets such a step must not count it as restored. It drops the step, so that
//! the next undo reaches the one below.

use super::{
    canonicalize_key, request_session, BackupEntry, BackupEntryHead, BackupEntryKind,
    BackupSkippedReason, BackupStore, OperationPlan, PathFingerprint,
};
use crate::error::AftError;
use std::collections::HashMap;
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
    pub fn newest_step_path(&self, session: &str, path: &Path) -> PathBuf {
        let named = path.to_path_buf();
        let Ok(session) = request_session(session) else {
            return named;
        };
        if !path.is_symlink() {
            return named;
        }
        // Also finds the place of a target that is missing by now.
        let target = aft_base::policy_path::policy_path(path);
        if self.newest_step_order(&session, &target) > self.newest_step_order(&session, path) {
            target
        } else {
            named
        }
    }

    fn newest_step_order(&self, session: &str, path: &Path) -> Option<u128> {
        let key = canonicalize_key(path);
        let saved = self
            .latest_head_for_key(session, &key)
            .map(|head| head.order);
        let skipped = self
            .skipped_backups
            .get(&self.skipped_session(session))
            .into_iter()
            .flatten()
            .filter(|skip| skip.path == key)
            .map(|skip| skip.order)
            .max();
        saved.max(skipped)
    }

    /// Whether the newest step of `path` holds only a link, not the text that
    /// an edit through it replaced.
    pub fn newest_step_is_only_a_link(&self, session: &str, path: &Path) -> bool {
        self.history(session, path)
            .last()
            .is_some_and(|entry| holds_only_the_link(entry, path))
    }

    /// Drop the newest step of `path` if it holds only a link. Returns whether
    /// it did.
    pub fn drop_link_step(&mut self, session: &str, path: &Path) -> Result<bool, AftError> {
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
        let top = self.entries.get(session)?.get(key)?.last()?;
        holds_only_the_link(top, key).then(|| top.backup_id.clone())
    }
}

impl BackupStore {
    pub fn latest_skipped_reason_for_undo(
        &self,
        session: &str,
        path: Option<&Path>,
    ) -> Option<BackupSkippedReason> {
        self.latest_skipped_candidate_for_undo(&request_session(session).ok()?, path)
            .map(|(_, reason, _)| reason)
    }

    fn latest_skipped_candidate_for_undo(
        &self,
        session: &str,
        path: Option<&Path>,
    ) -> Option<(usize, BackupSkippedReason, Option<String>)> {
        let key = path.map(canonicalize_key);
        let skips = self.skipped_backups.get(&self.skipped_session(session))?;
        let (index, skip) = skips
            .iter()
            .enumerate()
            .filter(|(_, skip)| key.as_ref().is_none_or(|key| &skip.path == key))
            .max_by_key(|(_, skip)| skip.order)?;

        // A route switch evicts cached stacks, but not the namespace's skip records.
        let disk_head = if let Some(key) = key.as_ref() {
            self.read_stack_heads_from_disk(session, key)
                .and_then(|mut heads| heads.pop())
        } else {
            let mut heads = HashMap::new();
            if let Err(error) = self.merge_disk_stack_heads(session, &mut heads) {
                crate::slog_warn!("could not check disk history for skipped undo: {error}");
            }
            heads.into_values().max_by_key(|head| head.order)
        };
        let latest_backup = disk_head.or_else(|| {
            let files = self
                .entries
                .get(session)
                .filter(|_| self.resident_matches_request())?;
            if let Some(key) = key.as_ref() {
                files.get(key).and_then(|stack| stack.last())
            } else {
                files
                    .values()
                    .filter_map(|stack| stack.last())
                    .max_by_key(|entry| entry.order)
            }
            .map(BackupEntryHead::from_entry)
        });
        if latest_backup.is_some_and(|head| {
            head.order > skip.order || (head.op_id.is_some() && head.op_id == skip.op_id)
        }) {
            return None;
        }
        Some((index, skip.reason, skip.op_id.clone()))
    }

    pub fn take_latest_skipped_reason_for_undo(
        &mut self,
        session: &str,
        path: Option<&Path>,
    ) -> Option<BackupSkippedReason> {
        let session = &*request_session(session).ok()?;
        let (index, reason, op_id) = self.latest_skipped_candidate_for_undo(session, path)?;
        let skipped = self.skipped_session(session);
        let skips = self.skipped_backups.get_mut(&skipped)?;
        if path.is_some() {
            skips.remove(index);
        } else if let Some(op_id) = op_id {
            skips.retain(|skip| skip.op_id.as_deref() != Some(op_id.as_str()));
        } else {
            skips.remove(index);
        }
        if skips.is_empty() {
            self.skipped_backups.remove(&skipped);
        }
        Some(reason)
    }
}
