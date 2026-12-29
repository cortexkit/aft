//! Same-machine history copy for a trusted management caller.

pub(crate) mod paths;
pub(crate) mod plan;
mod receipts;
#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Instant;

use cortexkit_project_identity::Presence;
use serde::{Deserialize, Serialize};

use self::paths::CopyPaths;
use super::native::NativeStores;
use super::participant::ResolvedSession;
use super::registry;
use super::{DropCounts, SessionSnapshot, SnapshotGroup};
use crate::backup::BackupStore;
use crate::harness::Harness;

pub const OPERATION: &str = "agent_data.copy_session";

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    request_key: String,
    from: Session,
    to: Session,
    folder: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Session {
    harness: String,
    session: String,
}

impl Session {
    fn storage_harness(&self) -> Result<Harness, Error> {
        if !crate::backup::namespace::Namespace::is_bound_session(&self.session) {
            return Err(Error::Invalid("Both session IDs must name bound sessions."));
        }
        self.harness
            .parse()
            .map_err(|_| Error::Invalid("Unknown harness name."))
    }

    fn resolve(&self, harness: Harness, root: PathBuf) -> ResolvedSession {
        ResolvedSession {
            registered_ref: String::new(),
            project_root: root,
            harness: self.harness.clone(),
            session: self.session.clone(),
            storage_harness: harness,
            agent_id: None,
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct Done {
    pub undo_files: usize,
    pub undo_entries: usize,
    pub checkpoints: usize,
    pub dropped: DropCounts,
    pub already_done: bool,
}

#[derive(Debug)]
pub enum Error {
    Invalid(&'static str),
    Conflict,
    Busy,
    AgentBoundary,
    TargetNotEmpty,
    Unavailable(String),
    UnavailableBeforeCopy(String),
    Database(rusqlite::Error),
    DatabaseLock(String),
    SessionOwnedByAnotherAgent(String),
}

impl From<super::native::ResolveError> for Error {
    fn from(error: super::native::ResolveError) -> Self {
        use super::native::ResolveError;
        match error {
            ResolveError::Database(error) => Self::Database(error),
            ResolveError::Lock(detail) => Self::DatabaseLock(detail),
            ResolveError::OtherAgent => Self::SessionOwnedByAnotherAgent(error.to_string()),
        }
    }
}

#[derive(Default)]
struct CopyReport {
    backups: usize,
    tombstones: usize,
    checkpoints: usize,
    dropped: DropCounts,
}

/// Copy a session without publishing any changes to its source stores.
/// The caller must authorize the management request before entering here.
pub fn copy(stores: &NativeStores, request: Request) -> Result<Done, Error> {
    let start = Instant::now();
    let mut report = CopyReport::default();
    let result = copy_inner(stores, &request, &mut report);
    let outcome = match &result {
        Ok(_) => "ok",
        Err(Error::Invalid(_)) => "refused:invalid_params",
        Err(Error::Conflict) => "refused:request_key_conflict",
        Err(Error::Busy) => "refused:busy",
        Err(Error::AgentBoundary) => "refused:agent_boundary",
        Err(Error::TargetNotEmpty) => "refused:target_not_empty",
        Err(
            Error::Unavailable(_)
            | Error::UnavailableBeforeCopy(_)
            | Error::Database(_)
            | Error::DatabaseLock(_)
            | Error::SessionOwnedByAnotherAgent(_),
        ) => "refused:unavailable",
    };
    // Directory undo rows are unsupported; they contribute to skipped, not copied rows.
    crate::slog_info!(
        "agent_data copy_session done source_harness={:?} source_session={:?} \
         dest_harness={:?} dest_session={:?} backups_copied={} tombstones={} directories=0 \
         checkpoints_copied={} skipped={} duration_ms={} outcome={outcome}",
        request.from.harness,
        request.from.session,
        request.to.harness,
        request.to.session,
        report.backups,
        report.tombstones,
        report.checkpoints,
        report.dropped.0.values().sum::<u64>(),
        start.elapsed().as_millis(),
    );
    result
}

fn copy_inner(
    stores: &NativeStores,
    request: &Request,
    report: &mut CopyReport,
) -> Result<Done, Error> {
    if request.request_key.trim().is_empty() || request.request_key.contains('\0') {
        return Err(Error::Invalid("A request key is required."));
    }
    let serialized =
        serde_json::to_vec(request).map_err(|error| Error::Unavailable(error.to_string()))?;
    let mut receipt = receipts::open(&stores.storage_root, &request.request_key, &serialized)?;
    if let Some(done) = receipt.done.take() {
        return Ok(Done {
            already_done: true,
            ..done
        });
    }

    let folder = Path::new(&request.folder);
    if !folder.is_absolute() {
        return Err(Error::Invalid("Folder must be an absolute path."));
    }
    let from_harness = request.from.storage_harness()?;
    let to_harness = request.to.storage_harness()?;
    if from_harness == to_harness && request.from.session == request.to.session {
        let native =
            crate::backup::namespace::Namespace::native(&from_harness, &request.from.session);
        if stores.resolve_native(native)?.segment != crate::backup::namespace::AGENT_SEGMENT {
            return Err(Error::Invalid(
                "Source and target must be different sessions.",
            ));
        }
    }
    let folder = folder
        .canonicalize()
        .map_err(|_| Error::Invalid("Folder does not exist."))?;
    if !folder.is_dir() {
        return Err(Error::Invalid("Folder must be a directory."));
    }
    let mut from = request.from.resolve(from_harness, folder.clone());
    let mut to = request.to.resolve(to_harness, folder.clone());
    let source = stores.resolve(&from)?;
    let target = stores.resolve(&to)?;
    use crate::backup::namespace::AGENT_SEGMENT;
    if source.segment == AGENT_SEGMENT || target.segment == AGENT_SEGMENT {
        // An agent's history belongs to the agent, so its next session finds it
        // without a copy. That session is registered at its first edit; until
        // then nobody owns it. Only another agent's session, or history that
        // this would leave behind, is a boundary. This comes before the project
        // lookup because an agent's own folder isn't in a registered project.
        let same_history = source == target
            || target.segment != AGENT_SEGMENT
            || (source.segment != AGENT_SEGMENT
                && !stores.holds_files(&source).map_err(Error::Unavailable)?);
        if !same_history {
            return Err(Error::AgentBoundary);
        }
        // Aliases never change owner. A no-op needs no lease on the history.
        let done = Done {
            already_done: true,
            ..Done::default()
        };
        receipt.save_done(&done)?;
        return Ok(done);
    }
    let project = stores
        .registry
        .resolve(&folder)
        .map_err(Error::Unavailable)?;
    let root = match &project.root_records {
        Presence::Present(records) if !project.gone && !project.project_id.is_empty() => records
            .iter()
            .filter(|record| registry::usable_for_copy(record))
            .map(|record| (Path::new(&record.root), record.root_key.is_none()))
            .filter(|(root, _)| {
                folder.starts_with(root) && root.canonicalize().is_ok_and(|path| path == *root)
            })
            .max_by_key(|(root, _)| root.components().count()),
        _ => None,
    };
    let Some((root, keyless)) = root else {
        if !receipt.pending && !stores.holds_files(&source).map_err(Error::Unavailable)? {
            let done = Done::default();
            receipt.save_done(&done)?;
            return Ok(done);
        }
        return Err(Error::Invalid("Folder is not in a registered project."));
    };
    from.project_root = root.to_path_buf();
    to.project_root = root.to_path_buf();

    let _native = stores
        .lock_native_sessions(&[&from, &to])
        .map_err(Error::Unavailable)?;
    if stores.resolve(&from)? != source || stores.resolve(&to)? != target {
        return Err(Error::Busy);
    }
    if source == target {
        return Err(Error::Invalid(
            "Source and target must be different sessions.",
        ));
    }
    let mut locked = stores
        .try_copy(&from, &to, source, target)?
        .ok_or(Error::Busy)?;
    if !locked
        .target_can_copy(receipt.pending, receipt.plan.as_ref())
        .map_err(Error::Unavailable)?
    {
        return Err(Error::TargetNotEmpty);
    }

    let local = receipt.plan.as_ref().map_or(keyless, |plan| plan.local);
    let mut paths = CopyPaths::new(
        stores.registry.as_ref(),
        &project.project_id,
        local.then_some(root),
    );
    let groups = locked
        .snapshot(&mut paths, &mut report.dropped, receipt.plan.is_some())
        .map_err(Error::Unavailable)?;
    let projection = match &receipt.plan {
        Some(plan) => {
            report.dropped = plan.dropped.clone();
            plan.resume(groups, &mut paths)
                .map_err(Error::Unavailable)?
                .ok_or(Error::TargetNotEmpty)?
        }
        None => SessionSnapshot::project_groups(&groups, &mut report.dropped, |path| {
            paths.project(path)
        })
        .map_err(Error::Unavailable)?,
    };

    let mut done = Done {
        dropped: report.dropped.clone(),
        ..Done::default()
    };
    let mut tombstones = 0;
    let mut undo_files = BTreeSet::new();
    for (group, paths) in &projection {
        match group {
            SnapshotGroup::Undo { files, .. } => {
                done.undo_entries += files.len();
                tombstones += files.iter().filter(|file| file.before.is_none()).count();
                undo_files.extend(paths.iter().map(|path| BackupStore::path_key(path)));
            }
            SnapshotGroup::Checkpoint { .. } => done.checkpoints += 1,
        }
    }
    done.undo_files = undo_files.len();
    if !projection.is_empty() {
        if receipt.plan.is_none() {
            let plan = plan::Plan::new(&projection, done.dropped.clone(), local)
                .map_err(Error::Unavailable)?;
            receipt.save_pending(&plan)?;
        }
        locked.publish(&projection).map_err(Error::Unavailable)?;
        // A failed publish can leave partial history; count only confirmed publication.
        report.backups = done.undo_entries - tombstones;
        report.tombstones = tombstones;
        report.checkpoints = done.checkpoints;
    }
    receipt.save_done(&done)?;
    Ok(done)
}
