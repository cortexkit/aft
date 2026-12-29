//! Undo of a change in the case of a file's name, asked for by the new name.
//!
//! Where `Name.txt` and `name.txt` are one file, the step of such a move is kept
//! under the old name, because undo has to bring that name back. The step also
//! names the new one, so that undo of the file finds it. Names are only ever
//! joined by such a recorded move. Where they can be two files, they stay two.

use super::*;
use std::collections::BTreeMap;

#[cfg(test)]
#[path = "case_changes_tests.rs"]
mod tests;

/// Which stacks can hold a change of case, so that undo of one file doesn't
/// have to read all of the session's history: the hash of the new name with
/// those of the old ones. The steps themselves say whether it still holds.
const FILE_NAME: &str = "case-changes.json";

type OldNames = BTreeMap<String, BTreeSet<String>>;

impl BackupStore {
    /// The operation is about to rename `path`, for which it already saved a
    /// step, to `renamed`, which differs only in case. Call it before the
    /// rename. If this can't be recorded, undo of the whole operation still
    /// works, and only undo by the new name doesn't find it.
    pub fn mark_case_change(&mut self, session: &str, op_id: &str, path: &Path, renamed: &Path) {
        if self.history_admission().require_generation().is_err() {
            return;
        }
        let Some(name) = renamed.file_name() else {
            return;
        };
        let key = canonicalize_key(path);
        let renamed = key.with_file_name(name);
        let recorded = self.update_step(session, op_id, &key, |step| {
            step.renamed_to = Some(renamed.clone());
        });
        let result = match recorded {
            Ok(true) => request_session(session)
                .and_then(|session| self.save_old_name(&session, &key, &renamed)),
            other => other.map(|_| ()),
        };
        if let Err(error) = result {
            crate::slog_warn!(
                "backup new name not recorded for {}: {error}",
                key.display()
            );
        }
    }

    fn save_old_name(&self, session: &str, old: &Path, new: &Path) -> Result<(), AftError> {
        let Some(dir) = self.session_dir(session) else {
            return Ok(());
        };
        let file = dir.join(FILE_NAME);
        let _lock = self.acquire_stack_disk_lock(session, &file)?;
        if !self.append_allowed(self.history_admission()) {
            return Ok(());
        }
        let mut names: OldNames = session_record::read(&file);
        names.retain(|_, old| {
            old.retain(|stack| dir.join(stack).join("meta.json").exists());
            !old.is_empty()
        });
        names
            .entry(Self::path_hash(new))
            .or_default()
            .insert(Self::path_hash(old));
        session_record::write(&file, &names)
    }

    /// The path whose newest step undo of `path` takes back: `path` itself, or
    /// the old name if the file's newest change was one of case.
    pub(super) fn undo_key(&self, session: &str, path: &Path) -> PathBuf {
        let key = canonicalize_key(path);
        let renamed = self
            .old_names(session, &key)
            .into_iter()
            .filter_map(|old| Some((self.newest_step(session, &old)?, old)))
            .filter(|(step, _)| step.renamed_to.as_ref() == Some(&key))
            .max_by_key(|(step, _)| step.order);
        match renamed {
            Some((step, old))
                if self
                    .newest_step(session, &key)
                    .is_none_or(|own| own.order < step.order) =>
            {
                old
            }
            _ => key,
        }
    }

    fn old_names(&self, session: &str, key: &Path) -> Vec<PathBuf> {
        let Some(dir) = self.session_dir(session) else {
            // A store without a disk has all its steps in memory.
            return self
                .entries
                .get(session)
                .into_iter()
                .flat_map(HashMap::keys)
                .filter(|old| *old != key)
                .cloned()
                .collect();
        };
        let names: OldNames = session_record::read(&dir.join(FILE_NAME));
        names
            .get(&Self::path_hash(key))
            .into_iter()
            .flatten()
            .filter_map(|stack| purge::recorded_key(&dir.join(stack)))
            .collect()
    }

    /// The newest step of `key`. The history's index file is replaced
    /// atomically, so this reads it without the lock.
    fn newest_step(&self, session: &str, key: &Path) -> Option<BackupEntry> {
        if self.session_dir(session).is_none() {
            return self
                .eligible_top(self.entries.get(session)?.get(key)?)
                .cloned();
        }
        let stack = self
            .read_stack_from_disk_unlocked(session, key)
            .unwrap_or_else(|error| {
                crate::slog_warn!("backup disk read failed for {}: {error}", key.display());
                None
            })?;
        self.eligible_top(&stack).cloned()
    }
}
