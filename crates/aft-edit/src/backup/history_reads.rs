//! Request-time history reads and selection.

use super::*;

impl BackupStore {
    /// Temporary compatibility for daemon tests. Remove when the chat transfer
    /// tests and other daemon callers handle errors from `try_history` directly.
    #[doc(hidden)]
    pub fn history(&self, session: &str, path: &Path) -> Vec<BackupEntry> {
        self.try_history(session, path).unwrap_or_default()
    }

    /// Return eligible backup history for `(session, path)` (oldest first).
    pub fn try_history(&self, session: &str, path: &Path) -> Result<Vec<BackupEntry>, AftError> {
        let generation = self.history_admission().require_generation()?;
        let session = &*request_session(session)?;
        let key = self.undo_key(session, path);
        let _disk_lock = self.acquire_stack_disk_lock(session, &key)?;
        let retain = |mut stack: Vec<BackupEntry>| {
            stack.retain(|entry| entry.history_generation == generation);
            stack
        };
        let io_error = |message| AftError::IoError {
            path: key.display().to_string(),
            message,
        };

        if let Some(stack) = self
            .read_stack_from_disk_unlocked(session, &key)
            .map_err(io_error)?
        {
            if !stack.is_empty() {
                return Ok(retain(stack));
            }
        }

        if let Some(stack) = self
            .resident_matches_request()
            .then(|| self.entries.get(session))
            .flatten()
            .and_then(|s| s.get(&key))
            .cloned()
        {
            if !stack.is_empty() {
                return Ok(retain(stack));
            }
        }

        self.read_stack_from_db(session, &key)
            .transpose()
            .map_err(io_error)
            .map(|stack| retain(stack.unwrap_or_default()))
    }

    /// Return the number of on-disk backup entries for `(session, file)`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn disk_history_count(&self, session: &str, path: &Path) -> usize {
        let Ok(session) = request_session(session) else {
            return 0;
        };
        let session = &*session;
        let key = canonicalize_key(path);
        // Metadata is atomically replaced. Do not take a second stack lock:
        // snapshot callers may already hold the non-reentrant disk lease.
        self.read_disk_meta_value(session, &key)
            .ok()
            .flatten()
            .map_or(0, |(meta, _)| meta.count)
    }

    /// Best-effort tracked-file count input for status displays. Callers that
    /// create restore points must use `try_tracked_files` instead.
    pub fn tracked_files(&self, session: &str) -> Result<Vec<PathBuf>, AftError> {
        self.history_admission().require_generation()?;
        Ok(self.try_tracked_files(session).unwrap_or_else(|error| {
            crate::slog_warn!("backup path discovery failed for session {session}: {error}");
            request_session(session)
                .map(|key| self.cached_tracked_files(&key).into_iter().collect())
                .unwrap_or_default()
        }))
    }

    /// Return the complete session path inventory or the discovery failure;
    /// never let an incomplete scan become an empty or partial checkpoint.
    pub fn try_tracked_files(&self, session: &str) -> Result<Vec<PathBuf>, AftError> {
        let generation = self.history_admission().require_generation()?;
        let session = &*request_session(session)?;
        let mut files = self.cached_tracked_files(session);
        files.extend(self.eligible_disk_paths(session, generation)?);
        Ok(files.into_iter().collect())
    }

    fn cached_tracked_files(&self, session: &str) -> HashSet<PathBuf> {
        if !self.resident_matches_request() {
            return HashSet::new();
        }
        let mut files: std::collections::HashSet<PathBuf> = self
            .entries
            .get(session)
            .map(|s| {
                s.iter()
                    .filter(|(_, stack)| self.eligible_top(stack).is_some())
                    .map(|(key, _)| key.clone())
                    .collect()
            })
            .unwrap_or_default();
        if self.history_admission().generation().is_initial() {
            if let Some(disk) = self.disk_index.get(session) {
                for key in disk.keys() {
                    files.insert(key.clone());
                }
            }
        }
        files
    }

    /// Preview the file path that `restore_latest` would write for `(session, path)`.
    ///
    /// This is intentionally read-only: it inspects DB/disk/in-memory backup metadata
    /// without popping the undo stack or writing restored file contents.
    pub fn preview_latest_path(&self, session: &str, path: &Path) -> Result<PathBuf, AftError> {
        self.history_admission().require_generation()?;
        let session = &*request_session(session)?;
        let key = self.undo_key(session, path);
        if self.latest_head_for_key(session, &key).is_some() {
            Ok(key)
        } else {
            Err(AftError::NoUndoHistory {
                path: path.display().to_string(),
            })
        }
    }

    /// Preview the paths that `restore_last_operation` would touch for `session`.
    ///
    /// This mirrors the operation selection logic used by restore, but only reads
    /// backup metadata. It includes tombstone targets because undoing a create
    /// operation deletes those paths and therefore still requires write permission.
    pub fn preview_last_operation_paths(&self, session: &str) -> Result<Vec<PathBuf>, AftError> {
        self.history_admission().require_generation()?;
        let session = &*request_session(session)?;
        let mut heads_by_path: HashMap<PathBuf, BackupEntryHead> = self
            .resident_matches_request()
            .then(|| self.entries.get(session))
            .flatten()
            .map(|files| {
                files
                    .iter()
                    .filter_map(|(key, stack)| {
                        self.eligible_top(stack)
                            .map(|entry| (key.clone(), BackupEntryHead::from_entry(entry)))
                    })
                    .collect()
            })
            .unwrap_or_default();

        match self.read_latest_operation_heads_from_db(session) {
            Some(Ok(db_heads)) if !db_heads.is_empty() => {
                for (key, head) in db_heads {
                    heads_by_path.insert(key, head);
                }
                self.merge_disk_stack_heads(session, &mut heads_by_path)?;
            }
            Some(Ok(_)) => {
                crate::slog_info!(
                    "backup latest operation preview DB miss for session {}; falling back to disk",
                    session
                );
                self.merge_disk_stack_heads(session, &mut heads_by_path)?;
            }
            Some(Err(error)) => {
                crate::slog_warn!(
                    "backup latest operation preview DB lookup failed for session {}; falling back to disk: {}",
                    session,
                    error
                );
                self.merge_disk_stack_heads(session, &mut heads_by_path)?;
            }
            None => {
                crate::slog_info!(
                    "backup latest operation preview DB unavailable for session {}; falling back to disk",
                    session
                );
                self.merge_disk_stack_heads(session, &mut heads_by_path)?;
            }
        }

        let mut latest: Option<(u128, String)> = None;
        for head in heads_by_path.values() {
            if let Some(op_id) = &head.op_id {
                if latest
                    .as_ref()
                    .map_or(true, |(latest_order, _)| head.order > *latest_order)
                {
                    latest = Some((head.order, op_id.clone()));
                }
            }
        }

        let Some((_, op_id)) = latest else {
            return Err(AftError::NoUndoHistory {
                path: "operation".to_string(),
            });
        };

        let mut paths: Vec<PathBuf> = heads_by_path
            .into_iter()
            .filter_map(|(key, head)| {
                (head.op_id.as_deref() == Some(op_id.as_str())).then_some(key)
            })
            .collect();
        paths.sort();

        if paths.is_empty() {
            Err(AftError::NoUndoHistory {
                path: "operation".to_string(),
            })
        } else {
            Ok(paths)
        }
    }
}
