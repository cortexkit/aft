//! Request-time history reads and selection.

use super::*;

impl BackupEntry {
    /// Hash the exact saved bytes without loading a large backup for a question.
    pub fn preview_digest(&self) -> std::io::Result<blake3::Hash> {
        match &self.content {
            BackupContent::Captured(bytes) => Ok(blake3::hash(bytes)),
            BackupContent::OnDisk { path, .. } => {
                refuse_live_history_file(path)?;
                let mut hasher = blake3::Hasher::new();
                hasher.update_reader(std::fs::File::open(path)?)?;
                Ok(hasher.finalize())
            }
        }
    }

    pub fn preview_bytes(&self, limit: u64) -> std::io::Result<Option<Arc<[u8]>>> {
        use std::io::Read;
        if self.content_size() > limit {
            return Ok(None);
        }
        match &self.content {
            BackupContent::Captured(bytes) => Ok(Some(bytes.clone())),
            BackupContent::OnDisk { path, .. } => {
                refuse_live_history_file(path)?;
                let mut bytes = Vec::new();
                std::fs::File::open(path)?
                    .take(limit + 1)
                    .read_to_end(&mut bytes)?;
                Ok((bytes.len() as u64 <= limit).then(|| bytes.into()))
            }
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct BackupEntryHead {
    pub(super) order: u128,
    pub(super) history_generation: HistoryGeneration,
    pub(super) op_id: Option<String>,
    pub(super) backup_id: String,
}

impl BackupEntryHead {
    pub(super) fn from_entry(entry: &BackupEntry) -> Self {
        Self {
            order: entry.order,
            history_generation: entry.history_generation,
            op_id: entry.op_id.clone(),
            backup_id: entry.backup_id.clone(),
        }
    }

    pub(super) fn from_row(row: &BackupRow) -> Self {
        Self {
            order: row.order,
            history_generation: generation_from_row(row),
            op_id: row.op_id.clone(),
            backup_id: row.backup_id.clone(),
        }
    }
}

/// The selected operation and exact backup entries from a read-only undo preview.
#[derive(Clone)]
pub struct UndoHeads {
    pub operation: Option<String>,
    pub files: Vec<(PathBuf, String)>,
}

impl UndoHeads {
    pub fn matches_plan(&self, plan: &OperationPlan) -> bool {
        self.operation.as_ref() == Some(&plan.op_id)
            && self.files.len() == plan.keys.len()
            && self.files.len() == plan.tops.len()
            && self
                .files
                .iter()
                .zip(plan.keys.iter().zip(&plan.tops))
                .all(|((path, id), (key, top))| path == key && id == top)
    }
}

impl BackupStore {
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
        self.preview_latest_head(session, path).map(|selection| {
            selection
                .files
                .into_iter()
                .next()
                .expect("one file previewed")
                .0
        })
    }

    pub fn preview_latest_head(&self, session: &str, path: &Path) -> Result<UndoHeads, AftError> {
        self.history_admission().require_generation()?;
        let session = &*request_session(session)?;
        let key = self.undo_key(session, path);
        if let Some(head) = self.latest_head_for_key(session, &key) {
            Ok(UndoHeads {
                operation: head.op_id,
                files: vec![(key, head.backup_id)],
            })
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
        self.preview_last_operation_heads(session)
            .map(|selection| selection.files.into_iter().map(|(key, _)| key).collect())
    }

    pub fn preview_last_operation_heads(&self, session: &str) -> Result<UndoHeads, AftError> {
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

        let mut files: Vec<_> = heads_by_path
            .into_iter()
            .filter_map(|(key, head)| {
                (head.op_id.as_deref() == Some(op_id.as_str())).then_some((key, head.backup_id))
            })
            .collect();
        files.sort();

        if files.is_empty() {
            Err(AftError::NoUndoHistory {
                path: "operation".to_string(),
            })
        } else {
            Ok(UndoHeads {
                operation: Some(op_id),
                files,
            })
        }
    }
}
