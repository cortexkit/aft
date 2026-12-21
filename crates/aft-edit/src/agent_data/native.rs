//! Native logical-store adapter. The participant's host barrier must be held
//! across these calls and across the corresponding ordinary mutation paths.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::copy_session::paths::{CopyPath, CopyPaths};
use super::copy_session::plan::{Plan, Projection};
use super::participant::{ResolvedSession, SessionStores};
use super::{DropCounts, ExpectedState, GroupKey, ProjectRegistry, SessionSnapshot, SnapshotGroup};
use crate::backup::namespace::{self, AgentHistory, Namespace, AGENT_SEGMENT};
use crate::backup::portable::CopyBackupFence;
use crate::backup::BackupStore;
use crate::checkpoint::CheckpointStore;

pub struct NativeStores {
    pub storage_root: PathBuf,
    pub registry: Arc<dyn ProjectRegistry>,
    /// Supplied by the process that owns aft.db; this adapter never opens it.
    pub database: Option<Arc<crate::db::DbMutex>>,
}

impl NativeStores {
    pub(super) fn lock_native_sessions(
        &self,
        sessions: &[&ResolvedSession],
    ) -> Result<Vec<crate::fs_lock::LockGuard>, String> {
        let deadline = Instant::now() + Duration::from_secs(2);
        let keys: BTreeSet<_> = sessions
            .iter()
            .map(|session| (&session.storage_harness, &session.session))
            .map(|(harness, session)| (harness.storage_segment(), session))
            .collect();
        keys.into_iter()
            .map(|(segment, session)| {
                let native = Namespace {
                    segment,
                    session: session.clone(),
                };
                namespace::lock_native(&self.storage_root, &native, deadline)
            })
            .collect()
    }

    fn pinned(
        &self,
        session: &ResolvedSession,
    ) -> Result<(Namespace, Vec<AgentHistory>, Vec<crate::fs_lock::LockGuard>), String> {
        let ns = self.resolve(session)?;
        let agent = self.lock_aliases(&[&ns])?;
        let native = self.lock_native_sessions(&[session])?;
        if self.resolve(session)? != ns {
            return Err("history namespace changed; retry".into());
        }
        Ok((ns, agent, native))
    }

    fn legacy(&self, ns: &Namespace) -> Result<Option<Namespace>, String> {
        if let Some(db) = self
            .database
            .as_ref()
            .filter(|_| ns.segment == AGENT_SEGMENT)
        {
            let conn = db.lock().map_err(|error| error.to_string())?;
            namespace::legacy_namespace(&conn, &ns.session)
        } else {
            Ok(None)
        }
    }

    pub(super) fn resolve(&self, session: &ResolvedSession) -> Result<Namespace, String> {
        self.resolve_native(Namespace::native(
            &session.storage_harness,
            &session.session,
        ))
    }

    pub(super) fn resolve_native(&self, native: Namespace) -> Result<Namespace, String> {
        let Some(db) = &self.database else {
            return Ok(native);
        };
        let conn = db.lock().map_err(|error| error.to_string())?;
        Ok(
            namespace::bound_agent(&conn, &native)?
                .map_or(native, |agent| Namespace::agent(&agent)),
        )
    }

    pub(super) fn lock_aliases(
        &self,
        namespaces: &[&Namespace],
    ) -> Result<Vec<AgentHistory>, String> {
        let Some(_db) = &self.database else {
            return Ok(Vec::new());
        };
        let agents: BTreeSet<_> = namespaces
            .iter()
            .filter(|ns| ns.segment == AGENT_SEGMENT)
            .map(|ns| ns.session.as_str())
            .collect();
        agents
            .into_iter()
            .map(|agent| AgentHistory::for_alias(&self.storage_root, agent))
            .collect()
    }

    fn stores(
        &self,
        session: &ResolvedSession,
        ns: &Namespace,
        copy: bool,
    ) -> (BackupStore, CheckpointStore) {
        let mut backups = BackupStore::for_history_namespace(&self.storage_root, &ns.segment);
        backups.set_portable_registry(self.registry.clone());
        if let Some(database) = &self.database {
            backups.set_db_pool(database.clone());
            backups.set_db_project_key(crate::path_identity::project_scope_key(
                &session.project_root,
            ));
        }
        let mut checkpoints = if copy || ns.segment != session.storage_harness.storage_segment() {
            CheckpointStore::for_portable_history(self.storage_root.clone(), &ns.segment)
        } else {
            let mut store = CheckpointStore::new();
            store.set_storage_dir_for_harness(
                self.storage_root.clone(),
                session.storage_harness.clone(),
            );
            store
        };
        checkpoints.set_portable_registry(self.registry.clone());
        (backups, checkpoints)
    }

    pub(super) fn try_copy(
        &self,
        from: &ResolvedSession,
        to: &ResolvedSession,
        source: Namespace,
        target: Namespace,
    ) -> Result<Option<CopyStores>, String> {
        let (source_undo, source_checkpoints) = self.stores(from, &source, true);
        let (target_undo, target_checkpoints) = self.stores(to, &target, true);
        // Checkpoint commands can consult undo, so take their lock first.
        let Some(checkpoint_fence) = source_checkpoints.try_copy_checkpoint_fence()? else {
            return Ok(None);
        };
        let Some(undo_fence) =
            source_undo.try_copy_backup_fence(&source.session, &target_undo, &target.session)?
        else {
            return Ok(None);
        };
        // Check the alias again before publishing to a native location.
        if self.resolve(from)? != source || self.resolve(to)? != target {
            return Ok(None);
        }
        Ok(Some(CopyStores {
            from: source,
            to: target,
            source_undo,
            source_checkpoints,
            target_undo,
            target_checkpoints,
            undo_fence,
            _checkpoint_fence: checkpoint_fence,
        }))
    }
}

pub(super) struct CopyStores {
    from: Namespace,
    to: Namespace,
    source_undo: BackupStore,
    source_checkpoints: CheckpointStore,
    target_undo: BackupStore,
    target_checkpoints: CheckpointStore,
    undo_fence: CopyBackupFence,
    _checkpoint_fence: crate::fs_lock::LockGuard,
}

pub(super) type HeldPaths = BTreeMap<GroupKey, BTreeSet<PathBuf>>;

impl CopyStores {
    pub(super) fn snapshot(
        &mut self,
        paths: &mut CopyPaths<'_>,
        drops: &mut DropCounts,
        resume: bool,
    ) -> Result<Vec<SnapshotGroup<CopyPath>>, String> {
        let session = &self.from.session;
        let keys = self.source_undo.session_stack_keys(session)?;
        let mut groups = self.source_undo.read_copy_undo_locked(
            session,
            keys,
            |path| paths.capture(path),
            drops,
        )?;
        self.source_checkpoints
            .hydrate_portable_checkpoints_locked(session, false, false)?;
        groups.extend(self.source_checkpoints.collect_hydrated_checkpoints(
            session,
            |path| paths.capture(path),
            drops,
            |path| {
                if resume {
                    // The receipt supplies the original guard before publication.
                    Ok(ExpectedState::Absent)
                } else {
                    ExpectedState::capture(path)
                }
            },
        )?);
        Ok(groups)
    }

    pub(super) fn target_can_copy(
        &mut self,
        pending: bool,
        plan: Option<&Plan>,
    ) -> Result<bool, String> {
        let session = &self.to.session;
        let keys = self.target_undo.portable_stack_keys(session, pending)?;
        self.target_checkpoints
            .hydrate_portable_checkpoints_locked(session, false, pending)?;
        if let Some(plan) = plan {
            Ok(self
                .target_checkpoints
                .holds_only_copy_checkpoints(session, &plan.checkpoints)?
                && self
                    .target_undo
                    .holds_only_copy_undo_locked(session, keys, &plan.undo)?)
        } else {
            Ok(self
                .target_checkpoints
                .hydrated_portable_checkpoint_paths(session)
                .is_empty()
                && self
                    .target_undo
                    .held_undo_paths_locked(session, keys)?
                    .is_empty())
        }
    }

    pub(super) fn publish(&mut self, projection: &Projection) -> Result<(), String> {
        self.target_undo.install_portable_undo_inner(
            &self.to.session,
            projection,
            Some(&self.undo_fence),
            true,
        )?;
        // The copy receipt records which checkpoints, bytes, and restore guards
        // belong to this request. The target check verified any already published
        // checkpoints against that plan without releasing the checkpoint fence.
        self.target_checkpoints.install_portable_checkpoints_locked(
            &self.to.session,
            projection,
            true,
        )
    }
}

fn held_paths(
    undo: BTreeMap<String, BTreeSet<PathBuf>>,
    named: BTreeMap<String, BTreeSet<PathBuf>>,
) -> HeldPaths {
    undo.into_iter()
        .map(|(id, paths)| (GroupKey::Undo(id), paths))
        .chain(named.into_iter().map(|(name, paths)| {
            let paths = paths
                .iter()
                .map(|path| BackupStore::path_key(path))
                .collect();
            (GroupKey::Checkpoint(name), paths)
        }))
        .collect()
}

impl SessionStores for NativeStores {
    fn generation(&self, session: &ResolvedSession) -> Result<String, String> {
        use sha2::{Digest, Sha256};
        use std::io::Read;
        let mut hash = Sha256::new();
        let (ns, _agent, _native) = self.pinned(session)?;
        let legacy = self.legacy(&ns)?;
        let mut files = Vec::new();
        let mut examined = 0usize;
        let mut size = 0u64;
        for namespace in std::iter::once(ns).chain(legacy) {
            let session_hash = crate::backup::hash_session(&namespace.session);
            for domain in ["backups", "checkpoints"] {
                let root = self
                    .storage_root
                    .join(&namespace.segment)
                    .join(domain)
                    .join(&session_hash);
                let mut directories = vec![root.clone()];
                while let Some(dir) = directories.pop() {
                    let entries = match std::fs::read_dir(dir) {
                        Ok(entries) => entries,
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                        Err(error) => return Err(error.to_string()),
                    };
                    for item in entries {
                        examined += 1;
                        if examined > super::snapshot::ENTRY_LIMIT * 4 + 64 {
                            return Err("entry_limit".into());
                        }
                        let item = item.map_err(|error| error.to_string())?;
                        let kind = item.file_type().map_err(|error| error.to_string())?;
                        if kind.is_symlink() {
                            return Err("unsafe history storage link".into());
                        }
                        if kind.is_dir() {
                            directories.push(item.path());
                            continue;
                        }
                        if !kind.is_file() {
                            return Err("unsafe history storage kind".into());
                        }
                        let name = item.file_name();
                        let name = name.to_string_lossy();
                        if name == "session.json" || name.ends_with(".lock") {
                            continue;
                        }
                        size = size
                            .checked_add(item.metadata().map_err(|error| error.to_string())?.len())
                            .ok_or("session_limit")?;
                        if size > super::snapshot::SESSION_LIMIT {
                            return Err("session_limit".into());
                        }
                        files.push(item.path());
                    }
                }
            }
        }
        files.sort();
        for path in files {
            let relative = path
                .strip_prefix(&self.storage_root)
                .map_err(|error| error.to_string())?;
            let name = relative.to_str().ok_or("non-UTF8 history name")?.as_bytes();
            hash.update((name.len() as u64).to_le_bytes());
            hash.update(name);
            let mut file = std::fs::File::open(&path).map_err(|error| error.to_string())?;
            hash.update(
                file.metadata()
                    .map_err(|error| error.to_string())?
                    .len()
                    .to_le_bytes(),
            );
            let mut chunk = [0u8; 65536];
            loop {
                let count = file.read(&mut chunk).map_err(|error| error.to_string())?;
                if count == 0 {
                    break;
                }
                hash.update(&chunk[..count]);
            }
        }
        Ok(format!("{:x}", hash.finalize()))
    }

    fn snapshot(
        &self,
        session: &ResolvedSession,
        drops: &mut DropCounts,
    ) -> Result<SessionSnapshot, String> {
        if matches!(session.session.as_str(), "" | "__default__" | "unbound") {
            return Err("session ownership is not bound".into());
        }
        let (ns, _agent, _native) = self.pinned(session)?;
        let (mut backups, mut checkpoints) = self.stores(session, &ns, false);
        let mut paths = super::registry::ExportPaths::new(self.registry.as_ref());
        let mut groups = backups.export_portable_undo_with_paths(&ns.session, &mut paths, drops)?;
        groups.extend(checkpoints.export_portable_checkpoints_with_paths(
            &ns.session,
            &mut paths,
            drops,
        )?);
        if let Some(legacy) = self.legacy(&ns)? {
            let primary_names = checkpoints.held_checkpoint_paths(&ns.session)?;
            let (mut backups, mut checkpoints) = self.stores(session, &legacy, true);
            let mut older =
                backups.export_portable_undo_with_paths(&legacy.session, &mut paths, drops)?;
            older.extend(checkpoints.export_portable_checkpoints_with_paths(&legacy.session, &mut paths, drops)?
                .into_iter().filter(|group| !matches!(group, SnapshotGroup::Checkpoint { name, .. } if primary_names.contains_key(name))));
            return SessionSnapshot::combine_history(groups, older, drops);
        }
        Ok(SessionSnapshot { groups })
    }

    fn held_paths(
        &self,
        session: &ResolvedSession,
    ) -> Result<BTreeMap<GroupKey, BTreeSet<PathBuf>>, String> {
        let (ns, _agent, _native) = self.pinned(session)?;
        let (mut backups, mut checkpoints) = self.stores(session, &ns, false);
        let mut undo = backups.held_undo_paths(&ns.session)?;
        let mut named = checkpoints.held_checkpoint_paths(&ns.session)?;
        if let Some(legacy) = self.legacy(&ns)? {
            let (mut backups, mut checkpoints) = self.stores(session, &legacy, true);
            for (id, paths) in backups.held_undo_paths(&legacy.session)? {
                undo.entry(id).or_default().extend(paths);
            }
            for (name, paths) in checkpoints.held_checkpoint_paths(&legacy.session)? {
                named.entry(name).or_default().extend(paths);
            }
        }
        Ok(held_paths(undo, named))
    }

    fn publish(
        &self,
        session: &ResolvedSession,
        projection: &[(SnapshotGroup, Vec<PathBuf>)],
    ) -> Result<(), String> {
        let (ns, _agent, _native) = self.pinned(session)?;
        let (mut backups, mut checkpoints) = self.stores(session, &ns, false);
        let _checkpoint_fence = checkpoints
            .try_copy_checkpoint_fence()?
            .ok_or("checkpoint namespace is busy")?;
        let undo_fence = backups
            .try_copy_backup_fence(&ns.session, &backups, &ns.session)?
            .ok_or("undo namespace is busy")?;
        if self.resolve(session)? != ns {
            return Err("history namespace changed during import; retry".into());
        }
        backups.install_portable_undo_inner(&ns.session, projection, Some(&undo_fence), false)?;
        let legacy_names = if let Some(legacy) = self.legacy(&ns)? {
            let mut store = self.stores(session, &legacy, true).1;
            store.hydrate_portable_checkpoints_locked(&legacy.session, false, false)?;
            store.hydrated_portable_checkpoint_paths(&legacy.session)
        } else {
            BTreeMap::new()
        };
        checkpoints.install_portable_checkpoints_locked(&ns.session, projection.iter().filter(|(group, _)| {
            !matches!(group, SnapshotGroup::Checkpoint { name, .. } if legacy_names.contains_key(name))
        }), false)?;
        Ok(())
    }
}
