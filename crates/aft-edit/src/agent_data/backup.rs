//! Logical undo-store access; never copy the path-hashed storage directories.

use super::*;
use crate::agent_data::copy_session::paths::CopyPath;
use crate::agent_data::copy_session::plan::UndoRecord;
use crate::agent_data::registry::{ExportPaths, PathDrop};
use crate::agent_data::{
    DropCounts, ExpectedState, FileRecord, ImportedGuard, ProjectRegistry, SnapshotGroup,
};
use std::collections::{BTreeMap, BTreeSet};

type OwnedUndo = BTreeMap<String, Vec<(PathBuf, BackupEntry, Option<Result<Arc<[u8]>, String>>)>>;

pub(crate) struct CopyBackupFence {
    _leases: Vec<crate::fs_lock::LockGuard>,
    _sessions: Vec<AdvisoryLockGuard>,
    _namespace: AdvisoryLockGuard,
}

impl BackupStore {
    pub fn set_portable_registry(&mut self, registry: Arc<dyn ProjectRegistry>) {
        self.portable_registry = Some(registry);
    }

    pub fn export_portable_undo(
        &mut self,
        session: &str,
        registry: &dyn ProjectRegistry,
        drops: &mut DropCounts,
    ) -> Result<Vec<SnapshotGroup>, String> {
        self.export_portable_undo_with_paths(session, &mut ExportPaths::new(registry), drops)
    }

    pub(crate) fn export_portable_undo_with_paths(
        &mut self,
        session: &str,
        registry: &mut ExportPaths<'_>,
        drops: &mut DropCounts,
    ) -> Result<Vec<SnapshotGroup>, String> {
        let keys = self.session_stack_keys(session)?;
        let locks = self
            .acquire_stack_disk_locks(session, &keys)
            .map_err(|error| error.to_string())?;
        let owned = self.read_portable_undo_locked(session, keys)?;
        drop(locks);
        Self::export_owned_undo(owned, |path| registry.export(path), drops)
    }

    pub(crate) fn read_copy_undo_locked(
        &mut self,
        session: &str,
        keys: Vec<PathBuf>,
        capture_path: impl FnMut(&Path) -> Result<Result<CopyPath, PathDrop>, String>,
        drops: &mut DropCounts,
    ) -> Result<Vec<SnapshotGroup<CopyPath>>, String> {
        let owned = self.read_portable_undo_locked(session, keys)?;
        Self::export_owned_undo(owned, capture_path, drops)
    }

    fn read_portable_undo_locked(
        &mut self,
        session: &str,
        keys: Vec<PathBuf>,
    ) -> Result<OwnedUndo, String> {
        let generation = self
            .history_admission()
            .require_generation()
            .map_err(|error| error.to_string())?;
        let mut groups = OwnedUndo::new();
        let mut count = 0usize;
        let mut bytes = 0u64;
        for key in keys {
            self.ensure_stack_hydrated_locked(session, &key)
                .map_err(|error| error.to_string())?;
            if let Some(stack) = self.entries.get(session).and_then(|files| files.get(&key)) {
                for entry in stack
                    .iter()
                    .filter(|entry| entry.history_generation == generation)
                {
                    count += 1;
                    if count > crate::agent_data::snapshot::ENTRY_LIMIT {
                        return Err("entry_limit".into());
                    }
                    bytes = bytes
                        .checked_add(entry.content_size())
                        .ok_or("session_limit")?;
                    if bytes > crate::agent_data::snapshot::SESSION_LIMIT {
                        return Err("session_limit".into());
                    }
                    let id = undo_group_id(entry);
                    // A later undo can prune the blob as soon as the stack
                    // lock is released. Keep the bytes, not just the disk key.
                    let before = (entry.kind == BackupEntryKind::Content
                        && !entry.hardlink_detached
                        && matches!(
                            entry.post_state,
                            Some(PathFingerprint::Absent | PathFingerprint::Content(_))
                        ))
                    .then(|| entry.content_bytes().map_err(|error| error.to_string()));
                    groups
                        .entry(id)
                        .or_default()
                        .push((key.clone(), entry.clone(), before));
                }
            }
        }
        Ok(groups)
    }

    fn export_owned_undo<P>(
        groups: OwnedUndo,
        mut capture_path: impl FnMut(&Path) -> Result<Result<P, PathDrop>, String>,
        drops: &mut DropCounts,
    ) -> Result<Vec<SnapshotGroup<P>>, String> {
        let mut portable = Vec::new();
        for (id, entries) in groups {
            let count = entries.len() as u64;
            let mut files = Vec::new();
            let mut reason = None;
            for (path, entry, before) in entries {
                if !matches!(
                    entry.kind,
                    BackupEntryKind::Content | BackupEntryKind::Tombstone
                ) || entry.hardlink_detached
                {
                    reason = Some("unsupported_kind");
                    break;
                }
                let expected = match &entry.post_state {
                    Some(PathFingerprint::Absent) => ExpectedState::Absent,
                    Some(PathFingerprint::Content(hash)) => ExpectedState::File(hash.clone()),
                    _ => {
                        reason = Some("missing_postimage");
                        break;
                    }
                };
                let key = match capture_path(&path)? {
                    Ok(key) => key,
                    Err(drop) => {
                        reason = Some(drop.reason());
                        break;
                    }
                };
                let before = before.transpose()?.map(|bytes| bytes.to_vec());
                files.push(FileRecord {
                    path: key,
                    id: entry.backup_id,
                    order: entry.order,
                    timestamp: entry.timestamp,
                    mode: entry.mode,
                    before,
                    expected,
                });
            }
            if let Some(reason) = reason {
                drops.add(reason, count);
            } else {
                portable.push(SnapshotGroup::Undo { id, files });
            }
        }
        portable.sort_by_key(|group| {
            group
                .files()
                .iter()
                .map(|file| file.order)
                .min()
                .unwrap_or(0)
        });
        Ok(portable)
    }

    /// The absolute paths the session's undo stacks hold, as stack keys,
    /// grouped by the operation the entries share, the same grouping
    /// `export_portable_undo` uses. Every entry counts, including the kinds
    /// export leaves out.
    pub(crate) fn held_undo_paths(
        &mut self,
        session: &str,
    ) -> Result<BTreeMap<String, BTreeSet<PathBuf>>, String> {
        let keys = self.session_stack_keys(session)?;
        let _locks = self
            .acquire_stack_disk_locks(session, &keys)
            .map_err(|error| error.to_string())?;
        self.held_undo_paths_locked(session, keys)
    }

    pub(crate) fn held_undo_paths_locked(
        &mut self,
        session: &str,
        keys: Vec<PathBuf>,
    ) -> Result<BTreeMap<String, BTreeSet<PathBuf>>, String> {
        let generation = self
            .history_admission()
            .require_generation()
            .map_err(|error| error.to_string())?;
        let mut held: BTreeMap<String, BTreeSet<PathBuf>> = BTreeMap::new();
        for key in keys {
            self.ensure_stack_hydrated_locked(session, &key)
                .map_err(|error| error.to_string())?;
            for entry in self
                .entries
                .get(session)
                .and_then(|files| files.get(&key))
                .into_iter()
                .flatten()
                .filter(|entry| entry.history_generation == generation)
            {
                held.entry(undo_group_id(entry))
                    .or_default()
                    .insert(key.clone());
            }
        }
        Ok(held)
    }

    pub(crate) fn holds_only_copy_undo_locked(
        &mut self,
        session: &str,
        keys: Vec<PathBuf>,
        planned: &BTreeSet<String>,
    ) -> Result<bool, String> {
        let generation = self
            .history_admission()
            .require_generation()
            .map_err(|error| error.to_string())?;
        let mut seen = BTreeSet::new();
        let mut bytes = 0u64;
        for key in keys {
            self.ensure_stack_hydrated_locked(session, &key)
                .map_err(|error| error.to_string())?;
            let mut post_state_file_missing = None;
            for entry in self
                .entries
                .get(session)
                .and_then(|files| files.get(&key))
                .into_iter()
                .flatten()
            {
                if entry.history_generation != generation {
                    return Ok(false);
                }
                let Some(guard) = &entry.imported_guard else {
                    return Ok(false);
                };
                let same_postimage = match (&entry.post_state, &guard.expected) {
                    (Some(PathFingerprint::Absent), ExpectedState::Absent) => true,
                    (Some(PathFingerprint::Content(a)), ExpectedState::File(b)) => a == b,
                    // The pending copy receipt hashes the undo record and its
                    // expected postimage. A match lets the installer recreate
                    // the missing annotation without reading the working file.
                    (None, _) => *post_state_file_missing
                        .get_or_insert_with(|| self.post_state_file_is_missing(session, &key)),
                    _ => false,
                };
                if !same_postimage || entry.hardlink_detached {
                    return Ok(false);
                }
                bytes = bytes.saturating_add(entry.content_size());
                if bytes > crate::agent_data::snapshot::SESSION_LIMIT {
                    return Ok(false);
                }
                let before = match entry.kind {
                    BackupEntryKind::Content => {
                        Some(entry.content_bytes().map_err(|e| e.to_string())?)
                    }
                    BackupEntryKind::Tombstone => None,
                    _ => return Ok(false),
                };
                let id = UndoRecord {
                    target_path: &key,
                    operation: &undo_group_id(entry),
                    id: &entry.backup_id,
                    order: entry.order,
                    timestamp: entry.timestamp,
                    mode: entry.mode,
                    before: before.as_deref(),
                    history_path: &guard.path,
                    expected: &guard.expected,
                }
                .digest()?;
                if !planned.contains(&id) || !seen.insert(id) {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// The key an undo stack is stored under for `path`, so a path from
    /// elsewhere can be compared with the keys `held_undo_paths` returns.
    pub(crate) fn path_key(path: &Path) -> PathBuf {
        canonicalize_key(path)
    }

    /// Every path the session has an undo stack for, in memory or on disk,
    /// sorted. Refuses a session with more paths than a snapshot may carry.
    pub(crate) fn session_stack_keys(&self, session: &str) -> Result<Vec<PathBuf>, String> {
        self.portable_stack_keys(session, false)
    }

    pub(crate) fn portable_stack_keys(
        &self,
        session: &str,
        allow_unpublished: bool,
    ) -> Result<Vec<PathBuf>, String> {
        self.history_admission()
            .require_generation()
            .map_err(|error| error.to_string())?;
        let mut keys = HashSet::new();
        for key in self
            .entries
            .get(session)
            .into_iter()
            .flat_map(|files| files.keys())
            .chain(
                self.disk_index
                    .get(session)
                    .into_iter()
                    .flat_map(|files| files.keys()),
            )
        {
            keys.insert(key.clone());
            if keys.len() > crate::agent_data::snapshot::ENTRY_LIMIT {
                return Err("entry_limit".into());
            }
        }
        let mut disk_entries = 0usize;
        if let Some(dir) = self.session_dir(session) {
            match std::fs::read_dir(dir) {
                Ok(entries) => {
                    let mut examined = 0;
                    for item in entries {
                        examined += 1;
                        if examined > crate::agent_data::snapshot::ENTRY_LIMIT + 4 {
                            return Err("entry_limit".into());
                        }
                        let item = item.map_err(|error| error.to_string())?;
                        if item.file_name() == ".locks" {
                            continue;
                        }
                        if !item
                            .file_type()
                            .map_err(|error| error.to_string())?
                            .is_dir()
                        {
                            continue;
                        }
                        let meta_path = item.path().join("meta.json");
                        let size = match std::fs::metadata(&meta_path) {
                            Ok(meta) => meta.len(),
                            Err(error)
                                if allow_unpublished
                                    && error.kind() == std::io::ErrorKind::NotFound =>
                            {
                                continue
                            }
                            Err(error) => return Err(error.to_string()),
                        };
                        if size > crate::agent_data::snapshot::SESSION_LIMIT {
                            return Err("session_limit".into());
                        }
                        let meta: serde_json::Value = serde_json::from_slice(
                            &std::fs::read(&meta_path).map_err(|error| error.to_string())?,
                        )
                        .map_err(|error| error.to_string())?;
                        disk_entries = disk_entries
                            .checked_add(
                                meta_entry_count(&meta).ok_or("invalid backup entry count")?,
                            )
                            .ok_or("entry_limit")?;
                        if disk_entries > crate::agent_data::snapshot::ENTRY_LIMIT {
                            return Err("entry_limit".into());
                        }
                        let path = meta
                            .get("path")
                            .and_then(|value| value.as_str())
                            .ok_or("invalid backup path")?;
                        let key = canonicalize_key(Path::new(path));
                        if Self::path_hash(&key) != item.file_name().to_string_lossy() {
                            return Err("invalid backup path hash".into());
                        }
                        keys.insert(key);
                        if keys.len() > crate::agent_data::snapshot::ENTRY_LIMIT {
                            return Err("entry_limit".into());
                        }
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.to_string()),
            }
        }
        let mut keys: Vec<_> = keys.into_iter().collect();
        keys.sort();
        Ok(keys)
    }

    pub fn install_portable_undo(
        &mut self,
        session: &str,
        groups: &[(SnapshotGroup, Vec<PathBuf>)],
    ) -> Result<(), String> {
        self.install_portable_undo_inner(session, groups, None, false)
    }

    pub(crate) fn install_portable_undo_inner<P: Clone + Into<CopyPath>>(
        &mut self,
        session: &str,
        groups: &[(SnapshotGroup<P>, Vec<PathBuf>)],
        fence: Option<&CopyBackupFence>,
        copy: bool,
    ) -> Result<(), String> {
        let admitted = self.history_admission();
        let generation = admitted
            .require_generation()
            .map_err(|error| error.to_string())?;
        let mut stacks: HashMap<PathBuf, Vec<BackupEntry>> = HashMap::new();
        for (group, paths) in groups {
            let SnapshotGroup::Undo { id, files } = group else {
                continue;
            };
            if files.len() != paths.len() {
                return Err("invalid path projection".into());
            }
            for (file, path) in files.iter().zip(paths) {
                refuse_storage_path(path).map_err(|error| error.to_string())?;
                let guard = ImportedGuard {
                    path: file.path.clone().into(),
                    expected: file.expected.clone(),
                };
                let post_state = match &file.expected {
                    ExpectedState::Absent => PathFingerprint::Absent,
                    ExpectedState::File(hash) => PathFingerprint::Content(hash.clone()),
                };
                let backup_id = if copy {
                    // Copy receipts match already-published entries by ID.
                    file.id.clone()
                } else {
                    let mut nonce = [0u8; 16];
                    getrandom::fill(&mut nonce).map_err(|error| error.to_string())?;
                    format!("import-{:032x}", u128::from_le_bytes(nonce))
                };
                // Share snapshot/lookup identity: a projected spelling can name
                // a symlinked parent or omit Windows's canonical path prefix.
                stacks
                    .entry(canonicalize_key(path))
                    .or_default()
                    .push(BackupEntry {
                        backup_id,
                        history_generation: generation,
                        content: BackupContent::Captured(
                            file.before.clone().unwrap_or_default().into(),
                        ),
                        timestamp: file.timestamp,
                        order: file.order,
                        description: "imported undo".into(),
                        op_id: Some(id.clone()),
                        kind: if file.before.is_some() {
                            BackupEntryKind::Content
                        } else {
                            BackupEntryKind::Tombstone
                        },
                        mode: file.mode,
                        link_target: None,
                        created_dirs: Vec::new(),
                        post_state: Some(post_state),
                        external_change_before: false,
                        external_change_checkpoint: None,
                        link_to: None,
                        renamed_to: None,
                        hardlink_detached: false,
                        imported_guard: Some(guard),
                    });
            }
        }
        let mut max_depth = self.policy.max_depth;
        for stack in stacks.values_mut() {
            stack.sort_by_key(|entry| entry.order);
            max_depth = max_depth.max(stack.len());
        }
        if max_depth > self.policy.max_depth {
            if !copy {
                return Err("imported stack exceeds undo depth".into());
            }
            // Only the copy's temporary store expands to fit the validated source
            // history. The live destination prunes to its own depth on a normal write.
            self.set_policy(BackupPolicy {
                max_depth,
                ..self.policy
            });
        }
        let _locks = if fence.is_none() {
            let keys: Vec<_> = stacks.keys().cloned().collect();
            self.acquire_stack_disk_locks(session, &keys)
                .map_err(|error| error.to_string())?
        } else {
            // The fence excludes new leases, even for stacks not on disk yet.
            Vec::new()
        };
        let durability = if copy {
            PostStateDurability::Required
        } else {
            PostStateDurability::BestEffort
        };
        let session_order = self.session_order_lock(session);
        let mut highest = session_order.as_ref().map(|order| {
            order
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        });
        for (path, stack) in &stacks {
            if !self.append_allowed(admitted) {
                return Err(AftError::BackupsDisabled.to_string());
            }
            self.write_snapshot_to_disk_locked_with_db_plan(
                session,
                path,
                stack,
                DbMirrorPlan::Full,
                durability,
            )
            .map_err(|error| error.to_string())?;
            // Copies keep their source order. If this process already seeded
            // the destination's order, include the newly published stack.
            if let (Some(Some(highest)), Some(latest)) = (highest.as_deref_mut(), stack.last()) {
                *highest = (*highest).max(latest.order);
            }
        }
        self.entries.insert(session.to_string(), stacks);
        self.touch_session(session);
        Ok(())
    }

    pub(crate) fn try_copy_backup_fence(
        &self,
        from: &str,
        target_store: &Self,
        to: &str,
    ) -> Result<Option<CopyBackupFence>, String> {
        for store in [self, target_store] {
            store
                .history_admission()
                .require_generation()
                .map_err(|error| error.to_string())?;
        }
        let namespace = self
            .storage_dir
            .as_deref()
            .ok_or("missing backup storage")?;
        create_private_durable_dir(namespace).map_err(|error| error.to_string())?;
        // Repair cannot migrate a legacy session while its location is in use.
        let Some(namespace) = lock_backup_namespace_inner(namespace, None, true, false)
            .map_err(|error| error.to_string())?
        else {
            return Ok(None);
        };
        let source = self
            .session_dir(from)
            .ok_or("missing source backup store")?;
        let target = target_store
            .session_dir(to)
            .ok_or("missing target backup store")?;
        if source == target && !std::ptr::eq(self, target_store) {
            return Err("source and target share a legacy backup store".into());
        }
        let mut fence = CopyBackupFence {
            _leases: Vec::new(),
            _sessions: Vec::new(),
            _namespace: namespace,
        };
        let mut gates = BTreeSet::new();
        for dir in BTreeSet::from([source, target]) {
            create_private_durable_dir(dir.parent().ok_or("invalid backup store")?)
                .map_err(|error| error.to_string())?;
            // Sessions share a small number of gates. When both sessions have
            // the same one, asking for it twice would find our own lock and
            // report the copy as busy for ever.
            if gates.insert(session_gc_lock_path(&dir)) {
                let Some(gate) = session_gc_gate(&dir, false).map_err(|error| error.to_string())?
                else {
                    return Ok(None);
                };
                fence._sessions.push(gate);
            }
            // Ordinary operations release the gate after admission but hold
            // their stack lease until they finish. Check those leases too.
            let Some(leases) =
                acquire_inactive_session_leases(&dir).map_err(|error| error.to_string())?
            else {
                return Ok(None);
            };
            fence._leases.extend(leases);
        }
        Ok(Some(fence))
    }
}

/// The undo operation an entry belongs to: the files one tool call changed
/// share its id, and an entry recorded without one stands alone.
fn undo_group_id(entry: &BackupEntry) -> String {
    entry
        .op_id
        .clone()
        .unwrap_or_else(|| entry.backup_id.clone())
}
