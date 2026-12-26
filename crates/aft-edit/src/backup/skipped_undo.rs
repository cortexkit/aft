use super::{canonicalize_key, request_session, BackupEntryHead, BackupSkippedReason, BackupStore};
use std::collections::HashMap;
use std::path::Path;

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
        let key = path.map(|path| self.undo_key(session, path));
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
