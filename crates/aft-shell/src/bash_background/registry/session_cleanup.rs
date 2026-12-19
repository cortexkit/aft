use std::ffi::OsString;
use std::path::{Path, PathBuf};

use super::super::persistence;
use super::BgTaskRegistry;

impl BgTaskRegistry {
    pub(super) fn prune_gc_session_if_empty(
        &self,
        session_dir: &Path,
        last_entry: Option<&OsString>,
    ) -> std::io::Result<()> {
        // Check an entry the walk already saw, after any task deletions. If it
        // still exists, there is no need to reopen the storage lock for rmdir.
        // If another writer removes the last entry after this check, a later
        // sweep can remove the empty parent; no task data is at stake.
        if let Some(name) = last_entry {
            #[cfg(test)]
            persistence::work_counts::record_stat();
            if std::fs::symlink_metadata(session_dir.join(name)).is_ok() {
                return Ok(());
            }
        }
        self.remove_empty_session_directory_if_unused(session_dir, &[session_dir.to_path_buf()])
    }

    pub(super) fn with_session_directory_use_fence<T>(
        &self,
        session_dir: &Path,
        related_task_sessions: &[PathBuf],
        operation: impl FnOnce() -> std::io::Result<T>,
    ) -> std::io::Result<Option<T>> {
        let storage_locks = persistence::lock_session_directories(&[session_dir])?;
        let recovery_key = session_dir.file_name().and_then(|name| name.to_str());
        let recoveries = self
            .inner
            .session_recovery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if recovery_key
            .and_then(|key| recoveries.get(key))
            .is_some_and(|state| state.in_flight > 0)
        {
            return Ok(None);
        }
        let tasks = self
            .inner
            .tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if tasks.values().any(|task| {
            !task.is_terminal() && related_task_sessions.contains(&task.paths.session_dir)
        }) {
            return Ok(None);
        }
        drop(tasks);
        let result = operation()?;
        drop(recoveries);
        drop(storage_locks);
        Ok(Some(result))
    }

    pub(super) fn remove_empty_session_directory_if_unused(
        &self,
        session_dir: &Path,
        related_task_sessions: &[PathBuf],
    ) -> std::io::Result<()> {
        if self
            .with_session_directory_use_fence(session_dir, related_task_sessions, || {
                persistence::remove_empty_session_directory_locked(session_dir)
            })?
            .is_none()
        {
            log::debug!(
                "kept empty background task session directory {} while a replay or live task owns it",
                session_dir.display()
            );
        }
        Ok(())
    }
}
