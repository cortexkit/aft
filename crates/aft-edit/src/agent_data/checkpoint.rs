//! Checkpoints carry their historical bytes and a separate cut-time baseline.

use super::*;
use crate::agent_data::copy_session::paths::CopyPath;
use crate::agent_data::copy_session::plan::{checkpoint_file_id, CheckpointPlan};
use crate::agent_data::registry::{ExportPaths, PathDrop};
use crate::agent_data::{
    DropCounts, ExpectedState, FileRecord, ImportedGuard, ProjectRegistry, SnapshotGroup,
};
use std::collections::{BTreeMap, BTreeSet};

impl CheckpointStore {
    pub(crate) fn for_portable_history(root: PathBuf, segment: &str) -> Self {
        let mut store = Self::for_storage(root);
        // Export must not migrate checkpoints saved before the harness was known.
        store.storage_harness = Some(segment.to_owned());
        store.configured_harness = store.storage_harness.clone();
        store
    }

    pub(crate) fn try_copy_checkpoint_fence(
        &self,
        session: &str,
    ) -> Result<Option<fs_lock::LockGuard>, String> {
        self.history_admission()
            .require_named()
            .map_err(|error| error.to_string())?;
        try_checkpoint_fence(&self.mutation_lock_path(Some(session)))
    }

    pub fn set_portable_registry(&mut self, registry: Arc<dyn ProjectRegistry>) {
        self.portable_registry = Some(registry);
    }

    pub fn export_portable_checkpoints(
        &mut self,
        session: &str,
        registry: &dyn ProjectRegistry,
        drops: &mut DropCounts,
    ) -> Result<Vec<SnapshotGroup>, String> {
        self.export_portable_checkpoints_with_paths(session, &mut ExportPaths::new(registry), drops)
    }

    /// The absolute paths each of the session's checkpoints holds, by
    /// checkpoint name. Every checkpoint counts, including those export
    /// leaves out.
    pub(crate) fn held_checkpoint_paths(
        &mut self,
        session: &str,
    ) -> Result<BTreeMap<String, BTreeSet<PathBuf>>, String> {
        self.hydrate_bounded(session)?;
        Ok(self.hydrated_portable_checkpoint_paths(session))
    }

    pub(crate) fn hydrated_portable_checkpoint_paths(
        &self,
        session: &str,
    ) -> BTreeMap<String, BTreeSet<PathBuf>> {
        self.checkpoints
            .get(session)
            .into_iter()
            .flat_map(|checkpoints| checkpoints.values())
            .map(|checkpoint| {
                (
                    checkpoint.name.clone(),
                    checkpoint.file_contents.keys().cloned().collect(),
                )
            })
            .collect()
    }

    pub(crate) fn holds_only_copy_checkpoints(
        &self,
        session: &str,
        planned: &BTreeMap<String, CheckpointPlan>,
    ) -> Result<bool, String> {
        self.history_admission()
            .require_named()
            .map_err(|error| error.to_string())?;
        for checkpoint in self
            .checkpoints
            .get(session)
            .into_iter()
            .flat_map(|c| c.values())
        {
            let Some(plan) = planned.get(&checkpoint.name) else {
                return Ok(false);
            };
            if checkpoint.created_at != plan.created_at
                || checkpoint.created_order != plan.created_order
                || checkpoint.file_contents.len() != plan.files.len()
                || checkpoint.imported_guards.len() != plan.files.len()
            {
                return Ok(false);
            }
            for (path, file) in &checkpoint.file_contents {
                let CheckpointFileKind::Regular { bytes } = &file.kind else {
                    return Ok(false);
                };
                let Some(guard) = checkpoint.imported_guards.get(path) else {
                    return Ok(false);
                };
                let id = checkpoint_file_id(path, &guard.path, file.mode, bytes)?;
                if plan.files.get(&id) != Some(&guard.expected) {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// Loads the session's checkpoints, refusing a session larger than one
    /// snapshot may carry.
    fn hydrate_bounded(&mut self, session: &str) -> Result<(), String> {
        self.history_admission()
            .require_named()
            .map_err(|error| error.to_string())?;
        let _lock = self
            .acquire_mutation_lock(Some(session))
            .map_err(|error| error.to_string())?;
        self.hydrate_portable_checkpoints_locked(session, true, false)
    }

    pub(crate) fn hydrate_portable_checkpoints_locked(
        &mut self,
        session: &str,
        repair: bool,
        allow_unpublished: bool,
    ) -> Result<(), String> {
        self.history_admission()
            .require_named()
            .map_err(|error| error.to_string())?;
        // Check stored lengths before hydration, which otherwise reads every blob.
        let mut count = 0usize;
        let mut bytes = 0u64;
        let mut names = 0usize;
        for (_, dir) in self.durable_session_dirs(session) {
            match fs::read_dir(dir) {
                Ok(items) => {
                    for item in items {
                        names += 1;
                        if names > MAX_CHECKPOINTS_PER_SESSION + 4 {
                            return Err("checkpoint count limit".into());
                        }
                        let item = item.map_err(|error| error.to_string())?;
                        if !item
                            .file_type()
                            .map_err(|error| error.to_string())?
                            .is_dir()
                        {
                            continue;
                        }
                        let meta_path = item.path().join("meta.json");
                        let size = match fs::metadata(&meta_path) {
                            Ok(meta) => meta.len(),
                            Err(error)
                                if allow_unpublished && error.kind() == io::ErrorKind::NotFound =>
                            {
                                continue
                            }
                            Err(error) => return Err(error.to_string()),
                        };
                        if size > crate::agent_data::snapshot::SESSION_LIMIT {
                            return Err("session_limit".into());
                        }
                        let meta: DiskCheckpointMeta = serde_json::from_slice(
                            &fs::read(&meta_path).map_err(|error| error.to_string())?,
                        )
                        .map_err(|error| error.to_string())?;
                        for file in &meta.files {
                            count += 1;
                            if count > crate::agent_data::snapshot::ENTRY_LIMIT {
                                return Err("entry_limit".into());
                            }
                            if !is_safe_blob_name(&file.blob) {
                                return Err("invalid checkpoint blob".into());
                            }
                            bytes = bytes
                                .checked_add(
                                    fs::symlink_metadata(item.path().join(&file.blob))
                                        .map_err(|error| error.to_string())?
                                        .len(),
                                )
                                .ok_or("session_limit")?;
                            if bytes > crate::agent_data::snapshot::SESSION_LIMIT {
                                return Err("session_limit".into());
                            }
                        }
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.to_string()),
            }
        }
        self.hydrate_session(session, repair)
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    pub(crate) fn export_portable_checkpoints_with_paths(
        &mut self,
        session: &str,
        registry: &mut ExportPaths<'_>,
        drops: &mut DropCounts,
    ) -> Result<Vec<SnapshotGroup>, String> {
        self.hydrate_bounded(session)?;
        self.collect_hydrated_checkpoints(
            session,
            |path| registry.export(path),
            drops,
            ExpectedState::capture,
        )
    }

    pub(crate) fn collect_hydrated_checkpoints<P>(
        &self,
        session: &str,
        mut capture_path: impl FnMut(&Path) -> Result<Result<P, PathDrop>, String>,
        drops: &mut DropCounts,
        capture_guard: impl Fn(&Path) -> Result<ExpectedState, String>,
    ) -> Result<Vec<SnapshotGroup<P>>, String> {
        self.history_admission()
            .require_named()
            .map_err(|error| error.to_string())?;
        let mut groups = Vec::new();
        let mut bytes = 0u64;
        let mut entries = 0usize;
        if let Some(checkpoints) = self.checkpoints.get(session) {
            for checkpoint in checkpoints.values() {
                if checkpoint
                    .created_at
                    .saturating_add(NAMED_CHECKPOINT_RETENTION_SECS)
                    <= current_timestamp()
                {
                    continue;
                }
                let mut files = Vec::new();
                let mut reason = None;
                for (path, file) in &checkpoint.file_contents {
                    entries += 1;
                    if entries > crate::agent_data::snapshot::ENTRY_LIMIT {
                        return Err("entry_limit".into());
                    }
                    let CheckpointFileKind::Regular { bytes: content } = &file.kind else {
                        reason = Some("unsupported_kind");
                        break;
                    };
                    bytes = bytes
                        .checked_add(content.len() as u64)
                        .ok_or("session_limit")?;
                    if bytes > crate::agent_data::snapshot::SESSION_LIMIT {
                        return Err("session_limit".into());
                    }
                    let expected = match capture_guard(path) {
                        Ok(state) => state,
                        Err(_) => {
                            reason = Some("unsupported_kind");
                            break;
                        }
                    };
                    let key = match capture_path(path)? {
                        Ok(key) => key,
                        Err(drop) => {
                            reason = Some(drop.reason());
                            break;
                        }
                    };
                    files.push(FileRecord {
                        path: key,
                        id: format!("{}:{}", checkpoint.name, files.len()),
                        order: checkpoint.created_order as u128,
                        timestamp: checkpoint.created_at,
                        mode: file.mode,
                        before: Some(content.to_vec()),
                        expected,
                    });
                }
                if let Some(reason) = reason {
                    drops.add(reason, checkpoint.file_contents.len() as u64);
                } else {
                    groups.push(SnapshotGroup::Checkpoint {
                        name: checkpoint.name.clone(),
                        created_at: checkpoint.created_at,
                        created_order: checkpoint.created_order,
                        files,
                    });
                }
            }
        }
        groups.sort_by_key(|group| match group {
            SnapshotGroup::Checkpoint { created_order, .. } => *created_order,
            _ => 0,
        });
        Ok(groups)
    }

    pub fn install_portable_checkpoints(
        &mut self,
        session: &str,
        groups: &[(SnapshotGroup, Vec<PathBuf>)],
    ) -> Result<(), String> {
        self.history_admission()
            .require_named()
            .map_err(|error| error.to_string())?;
        let _lock = self
            .acquire_mutation_lock(Some(session))
            .map_err(|error| error.to_string())?;
        self.install_portable_checkpoints_locked(session, groups, false)
    }

    pub(crate) fn install_portable_checkpoints_locked<'a, P: Clone + Into<CopyPath> + 'a>(
        &mut self,
        session: &str,
        groups: impl IntoIterator<Item = &'a (SnapshotGroup<P>, Vec<PathBuf>)>,
        preserve_verified: bool,
    ) -> Result<(), String> {
        self.history_admission()
            .require_named()
            .map_err(|error| error.to_string())?;
        let mut imported = HashMap::new();
        for (group, paths) in groups {
            let SnapshotGroup::Checkpoint {
                name,
                created_at,
                created_order,
                files,
            } = group
            else {
                continue;
            };
            validate_checkpoint_name(name).map_err(|error| error.to_string())?;
            if created_at.saturating_add(NAMED_CHECKPOINT_RETENTION_SECS) <= current_timestamp() {
                continue;
            }
            if files.len() != paths.len() {
                return Err("invalid path projection".into());
            }
            let mut file_contents = HashMap::new();
            let mut imported_guards = HashMap::new();
            for (file, path) in files.iter().zip(paths) {
                let bytes = file.before.clone().ok_or("checkpoint missing content")?;
                file_contents.insert(
                    path.clone(),
                    CheckpointFile {
                        metadata: None,
                        mode: file.mode,
                        kind: CheckpointFileKind::Regular {
                            bytes: bytes.into(),
                        },
                    },
                );
                imported_guards.insert(
                    path.clone(),
                    ImportedGuard {
                        path: file.path.clone().into(),
                        expected: file.expected.clone(),
                    },
                );
            }
            let checkpoint = Checkpoint {
                name: name.clone(),
                file_contents,
                imported_guards,
                link_targets: HashMap::new(),
                created_at: *created_at,
                created_order: *created_order,
                automatic: is_name_of_saved_change(name),
                automatic_storage: is_name_of_saved_change(name),
                pending_purge: Vec::new(),
            };
            if imported.insert(name.clone(), checkpoint).is_some() {
                return Err("duplicate checkpoint".into());
            }
        }
        if imported.len() > MAX_CHECKPOINTS_PER_SESSION {
            return Err("checkpoint count limit".into());
        }
        for checkpoint in imported.values() {
            if preserve_verified
                && self
                    .checkpoints
                    .get(session)
                    .is_some_and(|held| held.contains_key(&checkpoint.name))
            {
                // A restarted store can reuse blob names. Keep the verified
                // metadata and all of the blobs it references untouched.
                // The last attempt may have renamed the metadata but stopped
                // before making the directory entry durable.
                if let Some(dir) = self.durable_checkpoint_dir(session, &checkpoint.name) {
                    fsync_dir(&dir).map_err(|error| error.to_string())?;
                }
                continue;
            }
            self.persist_checkpoint_locked(session, checkpoint)
                .map_err(|error| error.to_string())?;
        }
        self.checkpoints.insert(session.to_owned(), imported);
        Ok(())
    }
}
