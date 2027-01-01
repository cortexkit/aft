//! Changes that AFT made without a backup, for example of a file over the size
//! limit. Undo has to say that such a change can't be undone, and must not take
//! back an older one instead. So that this also holds after a restart, a small
//! record of them is saved beside the session's undo stacks.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::thread::ThreadId;

use serde::{Deserialize, Serialize};

use super::{
    boundary::{history_append_refused, HistoryAdmission, HistoryGeneration},
    canonicalize_key, request_session, session_record, BackupEntryHead, BackupSkippedReason,
    BackupStore,
};
use crate::error::AftError;

#[cfg(test)]
#[path = "skipped_undo_tests.rs"]
mod tests;

const FILE_NAME: &str = "skipped.json";

/// How many changes without a backup a session's record keeps. Undo takes back
/// one change at a time, so only the newest ones matter.
const SAVED_LIMIT: usize = 100;

#[derive(Debug, Clone)]
pub(super) struct SkippedBackup {
    pub(super) generation: HistoryGeneration,
    pub(super) path: PathBuf,
    pub(super) op_id: Option<String>,
    pub(super) reason: BackupSkippedReason,
    pub(super) order: u128,
    /// The thread whose request made the change. Its end saves the record. One
    /// that is already saved has none.
    owner: Option<ThreadId>,
}

/// A [`SkippedBackup`] on disk. The order is text, as in the undo stacks: it
/// can be larger than what JSON readers take as a number.
#[derive(Serialize, Deserialize)]
struct SavedSkip {
    #[serde(default, skip_serializing_if = "HistoryGeneration::is_initial")]
    history_generation: HistoryGeneration,
    path: String,
    op_id: Option<String>,
    reason: BackupSkippedReason,
    order: String,
}

impl SavedSkip {
    fn of(skip: &SkippedBackup) -> Self {
        Self {
            history_generation: skip.generation,
            path: skip.path.display().to_string(),
            op_id: skip.op_id.clone(),
            reason: skip.reason,
            order: skip.order.to_string(),
        }
    }

    fn skip(self) -> Option<SkippedBackup> {
        Some(SkippedBackup {
            generation: self.history_generation,
            path: self.path.into(),
            op_id: self.op_id,
            reason: self.reason,
            order: self.order.parse().ok()?,
            owner: None,
        })
    }
}

impl BackupStore {
    /// Remember that `path` was changed without a backup. The end of the
    /// request saves it, so a change that is rolled back leaves no trace.
    pub(super) fn add_skip(
        &mut self,
        session: &str,
        path: &Path,
        op_id: Option<&str>,
        reason: BackupSkippedReason,
    ) {
        let admitted = self.history_admission();
        let Ok(generation) = admitted.require_generation() else {
            return;
        };
        if !self.append_allowed(admitted) {
            return;
        }
        let (_, candidate) = self.next_id_and_order();
        let session_order = self.session_order_lock(session);
        let mut highest = session_order.as_ref().map(|order| {
            order
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        });
        // A skip need not migrate old stacks. Leave the session order uninitialized so
        // the first actual snapshot can scan after bringing its history over.
        let seeded = highest.as_deref_mut().filter(|highest| highest.is_some());
        let order = self
            .order_above_session(session, candidate, seeded)
            .unwrap_or_else(|_| candidate);
        self.skipped_backups
            .entry(self.skipped_session(session))
            .or_default()
            .push(SkippedBackup {
                generation,
                path: canonicalize_key(path),
                op_id: op_id.map(str::to_string),
                reason,
                order,
                owner: Some(std::thread::current().id()),
            });
    }

    pub fn skipped_reason_for_operation(
        &self,
        session: &str,
        op_id: &str,
        path: Option<&Path>,
    ) -> Option<BackupSkippedReason> {
        let current = self.history_admission();
        if matches!(current.require_generation(), Err(AftError::BackupsDisabled))
            || history_append_refused()
        {
            return Some(BackupSkippedReason::Disabled);
        }
        let key = path.map(canonicalize_key);
        self.skipped_backups
            .get(&self.skipped_session(&request_session(session).ok()?))?
            .iter()
            .rev()
            .find(|skip| {
                skip.generation == current.generation()
                    && skip.op_id.as_deref() == Some(op_id)
                    && key.as_ref().is_none_or(|key| &skip.path == key)
            })
            .map(|skip| skip.reason)
    }

    fn skipped_session(&self, session: &str) -> (Option<String>, String) {
        (self.effective_storage_harness(), session.to_owned())
    }

    /// The session's changes without a backup: the saved ones, and those of
    /// requests that still run.
    pub(super) fn skips(&self, session: &str) -> Vec<SkippedBackup> {
        let Ok(generation) = self.history_admission().require_generation() else {
            return Vec::new();
        };
        let mut skips = self.all_skips(session);
        skips.retain(|skip| skip.generation == generation);
        skips
    }

    pub(super) fn all_skips(&self, session: &str) -> Vec<SkippedBackup> {
        let mut skips = self.saved_skips(session);
        skips.extend(
            self.skipped_backups
                .get(&self.skipped_session(session))
                .into_iter()
                .flatten()
                .cloned(),
        );
        skips
    }

    fn saved_skips(&self, session: &str) -> Vec<SkippedBackup> {
        let Some(dir) = self.session_dir(session) else {
            return Vec::new();
        };
        session_record::read::<Vec<SavedSkip>>(&dir.join(FILE_NAME))
            .into_iter()
            .filter_map(SavedSkip::skip)
            .collect()
    }

    /// Forget every change without a backup that `matches` selects, because it
    /// was rolled back or undo has answered for it.
    pub(super) fn forget_skips(&mut self, session: &str, matches: impl Fn(&SkippedBackup) -> bool) {
        let key = self.skipped_session(session);
        if let Some(skips) = self.skipped_backups.get_mut(&key) {
            skips.retain(|skip| !matches(skip));
            if skips.is_empty() {
                self.skipped_backups.remove(&key);
            }
        }
        // Most sessions have no record, and then no lock is needed.
        if self.saved_skips(session).iter().any(&matches) {
            if let Err(error) =
                self.change_saved_skips(session, None, |saved| saved.retain(|skip| !matches(skip)))
            {
                crate::slog_warn!("record of changes without a backup not updated: {error}");
            }
        }
    }

    /// Save what the requests that ended on this thread changed without a
    /// backup. `ended` selects their namespace and session.
    pub(super) fn save_skips(&mut self, ended: impl Fn(&Option<String>, &str) -> bool) {
        let admitted = self.history_admission();
        let Ok(generation) = admitted.require_generation() else {
            return;
        };
        let thread = Some(std::thread::current().id());
        let sessions = self
            .skipped_backups
            .iter()
            .filter(|((namespace, session), skips)| {
                ended(namespace, session) && skips.iter().any(|skip| skip.owner == thread)
            })
            .map(|(key, _)| key.clone())
            .collect::<Vec<_>>();
        for key in sessions {
            // Without any history there, undo has no older change to take back.
            let ended = self.skipped_backups[&key]
                .iter()
                .filter(|skip| skip.owner == thread && skip.generation == generation)
                .cloned()
                .collect::<Vec<_>>();
            if !ended.is_empty()
                && self.append_allowed(admitted)
                && self.session_dir(&key.1).is_none_or(|dir| !dir.is_dir())
            {
                continue;
            }
            let result = if ended.is_empty() || !self.append_allowed(admitted) {
                Ok(())
            } else {
                self.change_saved_skips(&key.1, Some(admitted), |saved| saved.extend(ended))
            };
            match result {
                Ok(()) => {
                    if let Some(skips) = self.skipped_backups.get_mut(&key) {
                        skips.retain(|skip| skip.owner != thread);
                        if skips.is_empty() {
                            self.skipped_backups.remove(&key);
                        }
                    }
                }
                Err(error) => {
                    crate::slog_warn!("changes without a backup not recorded: {error}");
                }
            }
        }
    }

    fn change_saved_skips(
        &self,
        session: &str,
        admitted: Option<HistoryAdmission>,
        change: impl FnOnce(&mut Vec<SkippedBackup>),
    ) -> Result<(), AftError> {
        let Some(dir) = self.session_dir(session) else {
            return Ok(());
        };
        let file = dir.join(FILE_NAME);
        let _lock = self.acquire_stack_disk_lock(session, &file)?;
        if admitted.is_some_and(|admitted| !self.append_allowed(admitted)) {
            return Ok(());
        }
        let mut skips = self.saved_skips(session);
        change(&mut skips);
        skips.sort_by_key(|skip| skip.order);
        let over = skips.len().saturating_sub(SAVED_LIMIT);
        let saved = skips[over..].iter().map(SavedSkip::of).collect::<Vec<_>>();
        if saved.is_empty() {
            let _ = std::fs::remove_file(&file);
            return Ok(());
        }
        session_record::write(&file, &saved)
    }

    pub fn latest_skipped_reason_for_undo(
        &self,
        session: &str,
        path: Option<&Path>,
    ) -> Option<BackupSkippedReason> {
        self.latest_skip_for_undo(&request_session(session).ok()?, path)
            .map(|skip| skip.reason)
    }

    fn latest_skip_for_undo(&self, session: &str, path: Option<&Path>) -> Option<SkippedBackup> {
        let generation = self.history_admission().require_generation().ok()?;
        let key = path.map(canonicalize_key);
        let skip = self
            .skips(session)
            .into_iter()
            .filter(|skip| key.as_ref().is_none_or(|key| &skip.path == key))
            .max_by_key(|skip| skip.order)?;

        // A route switch evicts cached stacks, but not the namespace's skip records.
        let key = path.map(|path| self.undo_key(session, path));
        let disk_head = if let Some(key) = key.as_ref() {
            self.read_stack_heads_from_disk(session, key)
                .and_then(|heads| {
                    heads
                        .into_iter()
                        .rev()
                        .find(|head| head.history_generation == generation)
                })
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
                files.get(key).and_then(|stack| self.eligible_top(stack))
            } else {
                files
                    .values()
                    .filter_map(|stack| self.eligible_top(stack))
                    .max_by_key(|entry| entry.order)
            }
            .map(BackupEntryHead::from_entry)
        });
        if latest_backup.is_some_and(|head| {
            head.order > skip.order || (head.op_id.is_some() && head.op_id == skip.op_id)
        }) {
            return None;
        }
        Some(skip)
    }

    pub fn take_latest_skipped_reason_for_undo(
        &mut self,
        session: &str,
        path: Option<&Path>,
    ) -> Option<BackupSkippedReason> {
        self.take_skipped_undo_if(session, path, |_| true)
    }

    pub fn preview_skipped_undo(
        &self,
        session: &str,
        path: Option<&Path>,
    ) -> Option<(u128, BackupSkippedReason)> {
        let session = &*request_session(session).ok()?;
        self.latest_skip_for_undo(session, path)
            .map(|skip| (skip.order, skip.reason))
    }

    pub fn take_skipped_undo_if(
        &mut self,
        session: &str,
        path: Option<&Path>,
        matches: impl FnOnce(u128) -> bool,
    ) -> Option<BackupSkippedReason> {
        let session = &*request_session(session).ok()?;
        let latest = self.latest_skip_for_undo(session, path)?;
        if !matches(latest.order) {
            return None;
        }
        self.forget_skips(session, |skip| {
            if skip.generation != latest.generation {
                return false;
            }
            if path.is_none() && latest.op_id.is_some() {
                skip.op_id == latest.op_id
            } else {
                skip.order == latest.order
            }
        });
        Some(latest.reason)
    }
}
