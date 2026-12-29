//! Native logical-store adapter. The participant's host barrier must be held
//! across these calls and across the corresponding ordinary mutation paths.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;

use super::copy_session::paths::{CopyPath, CopyPaths};
use super::copy_session::plan::{Plan, Projection};
use super::copy_session::Error as CopyError;
use super::participant::{ResolvedSession, SessionStores};
use super::{DropCounts, ExpectedState, GroupKey, ProjectRegistry, SessionSnapshot, SnapshotGroup};
use crate::backup::boundary::{with_history_admission, HistoryAdmission, HistoryBoundary};
use crate::backup::namespace::{self, AgentHistory, Namespace, AGENT_SEGMENT};
use crate::backup::portable::CopyBackupFence;
use crate::backup::BackupStore;
use crate::checkpoint::CheckpointStore;
use crate::harness::Harness;

type HistoryPolicy = dyn Fn(&Harness, Option<&Harness>) -> HistoryAdmission + Send + Sync;

pub struct NativeStores {
    pub storage_root: PathBuf,
    pub registry: Arc<dyn ProjectRegistry>,
    /// Supplied by the process that owns aft.db; this adapter never opens it.
    pub database: Option<Arc<crate::db::DbMutex>>,
    boundary: Arc<HistoryBoundary>,
    history_policy: Box<HistoryPolicy>,
}

#[derive(Debug)]
pub(super) enum ResolveError {
    Database(rusqlite::Error),
    Lock(String),
    OtherAgent,
}

impl std::fmt::Display for ResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Database(error) => std::fmt::Display::fmt(error, f),
            Self::Lock(text) => f.write_str(text),
            Self::OtherAgent => f.write_str("native session belongs to another agent"),
        }
    }
}

impl NativeStores {
    pub fn new(
        storage_root: PathBuf,
        registry: Arc<dyn ProjectRegistry>,
        database: Option<Arc<crate::db::DbMutex>>,
        boundary: Arc<HistoryBoundary>,
        history_policy: impl Fn(&Harness, Option<&Harness>) -> HistoryAdmission + Send + Sync + 'static,
    ) -> Self {
        Self {
            storage_root,
            registry,
            database,
            boundary,
            history_policy: Box::new(history_policy),
        }
    }

    #[cfg(test)]
    pub(super) fn with_history_on(
        storage_root: PathBuf,
        registry: Arc<dyn ProjectRegistry>,
        database: Option<Arc<crate::db::DbMutex>>,
    ) -> Self {
        Self::new(storage_root, registry, database, Arc::default(), |_, _| {
            HistoryAdmission::legacy(true)
        })
    }

    pub(super) fn history_admission(
        &self,
        from: &ResolvedSession,
        to: Option<&ResolvedSession>,
    ) -> HistoryAdmission {
        (self.history_policy)(
            &from.storage_harness,
            to.map(|session| &session.storage_harness),
        )
    }

    fn with_session_history<T>(
        &self,
        session: &ResolvedSession,
        run: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        let admission = self.history_admission(session, None);
        admission
            .require_generation()
            .map_err(|error| error.to_string())?;
        with_history_admission(admission, run)
    }

    pub(super) fn lock_native_sessions(
        &self,
        sessions: &[&ResolvedSession],
    ) -> Result<Vec<crate::fs_lock::LockGuard>, String> {
        let deadline = namespace::request_deadline();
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
        exclusive: bool,
    ) -> Result<
        (
            Namespace,
            Option<AgentHistory>,
            Vec<crate::fs_lock::LockGuard>,
        ),
        String,
    > {
        let ns = self.resolve(session).map_err(|error| error.to_string())?;
        let agent = (ns.segment == AGENT_SEGMENT)
            .then(|| AgentHistory::for_alias(&self.storage_root, &ns.session, exclusive))
            .transpose()?;
        let native = self.lock_native_sessions(&[session])?;
        if self.resolve(session).map_err(|error| error.to_string())? != ns {
            return Err("history namespace changed; retry".into());
        }
        Ok((ns, agent, native))
    }

    pub(super) fn resolve(&self, session: &ResolvedSession) -> Result<Namespace, ResolveError> {
        let native = Namespace::native(&session.storage_harness, &session.session);
        let Some(agent) = session.agent_id.as_deref().filter(|id| !id.is_empty()) else {
            return self.resolve_native(native);
        };
        namespace::attested(self.bound_agent(&native)?.as_deref(), agent)
            .ok_or(ResolveError::OtherAgent)
    }

    fn bound_agent(&self, native: &Namespace) -> Result<Option<String>, ResolveError> {
        let Some(db) = &self.database else {
            return Ok(None);
        };
        let conn = db
            .lock()
            .map_err(|error| ResolveError::Lock(error.to_string()))?;
        namespace::bound_agent(&conn, native).map_err(ResolveError::Database)
    }

    pub(super) fn resolve_native(&self, native: Namespace) -> Result<Namespace, ResolveError> {
        Ok(self
            .bound_agent(&native)?
            .map_or(native, |agent| Namespace::agent(&agent)))
    }

    /// Whether the history folders or the native DB mirror hold saved history.
    pub(super) fn holds_files(&self, ns: &Namespace) -> Result<bool, String> {
        let session = crate::backup::hash_session(&ns.session);
        for domain in std::iter::once("backups").chain(crate::checkpoint::CHECKPOINT_DIRS) {
            let root = self.storage_root.join(&ns.segment).join(domain);
            let entries = match std::fs::read_dir(root.join(&session)) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.to_string()),
            };
            for entry in entries {
                let name = entry.map_err(|error| error.to_string())?.file_name();
                let name = name.to_string_lossy();
                if name != "session.json" && !name.ends_with(".lock") {
                    return Ok(true);
                }
            }
        }
        Self::has_mirrored_undo(self.database.as_deref(), ns)
    }

    fn has_mirrored_undo(db: Option<&crate::db::DbMutex>, ns: &Namespace) -> Result<bool, String> {
        let Some(db) = db.filter(|_| ns.segment != AGENT_SEGMENT) else {
            return Ok(false);
        };
        let conn = db.lock().map_err(|error| error.to_string())?;
        conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM backups WHERE harness = ?1 AND session_id = ?2)",
            rusqlite::params![ns.segment, ns.session],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())
    }

    fn stores(&self, session: &ResolvedSession, ns: &Namespace) -> (BackupStore, CheckpointStore) {
        let mut backups = BackupStore::for_history_namespace(&self.storage_root, &ns.segment);
        backups.use_history_boundary(self.boundary.clone());
        backups.set_portable_registry(self.registry.clone());
        if let Some(database) = &self.database {
            backups.set_db_pool(database.clone());
            backups.set_db_project_key(crate::path_identity::project_scope_key(
                &session.project_root,
            ));
        }
        let mut checkpoints =
            CheckpointStore::for_portable_history(self.storage_root.clone(), &ns.segment);
        checkpoints.use_history_boundary(self.boundary.clone());
        checkpoints.set_portable_registry(self.registry.clone());
        (backups, checkpoints)
    }

    pub(super) fn try_copy(
        &self,
        from: &ResolvedSession,
        to: &ResolvedSession,
        source: Namespace,
        target: Namespace,
    ) -> Result<Option<CopyStores>, CopyError> {
        let (source_undo, source_checkpoints) = self.stores(from, &source);
        let (target_undo, target_checkpoints) = self.stores(to, &target);
        // Checkpoint commands can consult undo, so take their lock first.
        let Some(checkpoint_fence) = source_checkpoints
            .try_copy_checkpoint_fence(&source.session)
            .map_err(CopyError::Unavailable)?
        else {
            return Ok(None);
        };
        let Some(undo_fence) = source_undo
            .try_copy_backup_fence(&source.session, &target_undo, &target.session)
            .map_err(CopyError::Unavailable)?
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
            database: self.database.clone(),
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
    database: Option<Arc<crate::db::DbMutex>>,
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
                // Fenced entries are not selectable, but replacing the target
                // stack would still erase saved history from a different copy.
                && keys.is_empty()
                && !NativeStores::has_mirrored_undo(self.database.as_deref(), &self.to)?)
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
        self.with_session_history(session, || self.session_generation(session))
    }

    fn snapshot(
        &self,
        session: &ResolvedSession,
        drops: &mut DropCounts,
    ) -> Result<SessionSnapshot, String> {
        self.with_session_history(session, || {
            if matches!(session.session.as_str(), "" | "__default__" | "unbound") {
                return Err("session ownership is not bound".into());
            }
            let (ns, _agent, _native) = self.pinned(session, false)?;
            let (mut backups, mut checkpoints) = self.stores(session, &ns);
            let mut paths = super::registry::ExportPaths::new(self.registry.as_ref());
            let mut groups =
                backups.export_portable_undo_with_paths(&ns.session, &mut paths, drops)?;
            groups.extend(checkpoints.export_portable_checkpoints_with_paths(
                &ns.session,
                &mut paths,
                drops,
            )?);
            Ok(SessionSnapshot { groups })
        })
    }

    fn held_paths(&self, session: &ResolvedSession) -> Result<HeldPaths, String> {
        self.with_session_history(session, || {
            let (ns, _agent, _native) = self.pinned(session, false)?;
            let (mut backups, mut checkpoints) = self.stores(session, &ns);
            Ok(held_paths(
                backups.held_undo_paths(&ns.session)?,
                checkpoints.held_checkpoint_paths(&ns.session)?,
            ))
        })
    }

    fn publish(
        &self,
        session: &ResolvedSession,
        projection: &[(SnapshotGroup, Vec<PathBuf>)],
    ) -> Result<(), String> {
        self.with_session_history(session, || self.publish_session(session, projection))
    }
}

impl NativeStores {
    fn session_generation(&self, session: &ResolvedSession) -> Result<String, String> {
        use sha2::{Digest, Sha256};
        use std::io::Read;
        let mut hash = Sha256::new();
        let (ns, _agent, _native) = self.pinned(session, false)?;
        let harness = self.storage_root.join(&ns.segment);
        let mut files = Vec::new();
        let mut examined = 0usize;
        let mut size = 0u64;
        let session_hash = crate::backup::hash_session(&ns.session);
        for domain in std::iter::once("backups").chain(crate::checkpoint::CHECKPOINT_DIRS) {
            let root = harness.join(domain).join(&session_hash);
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
        files.sort();
        for path in files {
            let relative = path
                .strip_prefix(&harness)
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

    fn publish_session(
        &self,
        session: &ResolvedSession,
        projection: &[(SnapshotGroup, Vec<PathBuf>)],
    ) -> Result<(), String> {
        let (ns, _agent, _native) = self.pinned(session, true)?;
        let (mut backups, mut checkpoints) = self.stores(session, &ns);
        let _checkpoint_fence = checkpoints
            .try_copy_checkpoint_fence(&ns.session)?
            .ok_or("checkpoint namespace is busy")?;
        let undo_fence = backups
            .try_copy_backup_fence(&ns.session, &backups, &ns.session)?
            .ok_or("undo namespace is busy")?;
        if self.resolve(session).map_err(|error| error.to_string())? != ns {
            return Err("history namespace changed during import; retry".into());
        }
        backups.install_portable_undo_inner(&ns.session, projection, Some(&undo_fence), false)?;
        checkpoints.install_portable_checkpoints_locked(&ns.session, projection, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn participant_store_methods_refuse_off_before_opening_history() {
        let root = tempfile::tempdir().unwrap();
        let storage = root.path().join("not-opened");
        let stores = NativeStores::new(
            storage.clone(),
            Arc::new(super::super::tests::Registry { roots: vec![] }),
            None,
            Arc::default(),
            |harness, _| HistoryAdmission::legacy(*harness != Harness::Pi),
        );
        let session = ResolvedSession {
            registered_ref: String::new(),
            project_root: root.path().to_owned(),
            harness: "pi".into(),
            session: "native".into(),
            storage_harness: Harness::Pi,
            agent_id: None,
        };
        let assert_off =
            |error: String| assert_eq!(error, crate::error::AftError::BackupsDisabled.to_string());
        assert_off(stores.generation(&session).unwrap_err());
        assert_off(
            stores
                .snapshot(&session, &mut DropCounts::default())
                .err()
                .unwrap(),
        );
        assert_off(stores.held_paths(&session).unwrap_err());
        assert_off(stores.publish(&session, &[]).unwrap_err());
        assert!(!storage.exists());
    }

    #[test]
    fn portable_checkpoint_fence_uses_the_explicit_storage_root() {
        let root = tempfile::tempdir().unwrap();
        let registry = Arc::new(super::super::tests::Registry { roots: vec![] });
        let stores = NativeStores::with_history_on(root.path().to_owned(), registry, None);
        let session = ResolvedSession {
            registered_ref: String::new(),
            project_root: root.path().to_owned(),
            harness: "pi".into(),
            session: "native".into(),
            storage_harness: crate::harness::Harness::Pi,
            agent_id: None,
        };
        let ns = stores.resolve(&session).unwrap();
        let (_, checkpoints) = stores.stores(&session, &ns);
        let fence = stores
            .with_session_history(&session, || {
                checkpoints.try_copy_checkpoint_fence(&ns.session)
            })
            .unwrap()
            .unwrap();
        assert!(
            fence.path().starts_with(root.path()),
            "{}",
            fence.path().display()
        );
    }
}
