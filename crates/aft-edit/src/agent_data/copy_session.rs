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
use crate::backup::boundary::{with_history_admission, HistoryGeneration};
use crate::backup::namespace::{Namespace, AGENT_SEGMENT};
use crate::backup::BackupStore;
use crate::error::AftError;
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

impl Request {
    /// Validate the request envelope without opening any stores or receipts.
    pub fn validate(&self) -> Result<(), Error> {
        self.validated_harnesses().map(|_| ())
    }

    fn validated_harnesses(&self) -> Result<(Harness, Harness), Error> {
        if self.request_key.trim().is_empty() || self.request_key.contains('\0') {
            return Err(Error::Invalid("A request key is required."));
        }
        if !Path::new(&self.folder).is_absolute() {
            return Err(Error::Invalid("Folder must be an absolute path."));
        }
        Ok((self.from.storage_harness()?, self.to.storage_harness()?))
    }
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub omitted: Option<Omission>,
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Omission {
    HistoryOff,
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
    let (from_harness, to_harness) = request.validated_harnesses()?;
    let serialized =
        serde_json::to_vec(request).map_err(|error| Error::Unavailable(error.to_string()))?;
    let mut receipt = receipts::open(&stores.storage_root, &request.request_key, &serialized)?;
    if let Some(done) = receipt.done.take() {
        return Ok(Done {
            already_done: true,
            ..done
        });
    }

    let folder = Path::new(&request.folder)
        .canonicalize()
        .map_err(|_| Error::Invalid("Folder does not exist."))?;
    if !folder.is_dir() {
        return Err(Error::Invalid("Folder must be a directory."));
    }
    let from = request.from.resolve(from_harness, folder.clone());
    let to = request.to.resolve(to_harness, folder);
    let source = stores.resolve(&from)?;
    let target = stores.resolve(&to)?;
    match (
        source.segment == AGENT_SEGMENT,
        target.segment == AGENT_SEGMENT,
    ) {
        (true, true) if source != target => return Err(Error::AgentBoundary),
        (true, _) => return finish_without_copy(&receipt, true, None),
        (false, _) if source == target => {
            return Err(Error::Invalid(
                "Source and target must be different sessions.",
            ));
        }
        _ => {}
    }

    let admission = stores
        .history_admission(&from, Some(&to))
        .for_running_copy();
    let generation = match admission.require_generation() {
        Ok(generation) => generation,
        Err(AftError::BackupsDisabled) => {
            return finish_without_copy(&receipt, false, Some(Omission::HistoryOff));
        }
        Err(error) => return Err(Error::UnavailableBeforeCopy(error.to_string())),
    };
    if receipt.pending
        && receipt
            .plan
            .as_ref()
            .map_or_else(HistoryGeneration::default, |plan| plan.history_generation)
            != generation
    {
        return finish_without_copy(&receipt, false, Some(Omission::HistoryOff));
    }
    with_history_admission(admission, || {
        if target.segment == AGENT_SEGMENT {
            // An unowned session with history cannot cross into an agent's
            // namespace. The session-to-agent mapping suffices for transfers
            // whose source already belongs to an agent.
            if stores.holds_files(&source).map_err(Error::Unavailable)? {
                return Err(Error::AgentBoundary);
            }
            return finish_without_copy(&receipt, true, None);
        }
        copy_admitted(
            stores,
            (from, source),
            (to, target),
            &receipt,
            generation,
            report,
        )
    })
}

fn finish_without_copy(
    receipt: &receipts::Receipt,
    already_done: bool,
    omitted: Option<Omission>,
) -> Result<Done, Error> {
    let done = Done {
        already_done,
        omitted,
        ..Done::default()
    };
    receipt.save_done(&done)?;
    Ok(done)
}

fn copy_admitted(
    stores: &NativeStores,
    (mut from, source): (ResolvedSession, Namespace),
    (mut to, target): (ResolvedSession, Namespace),
    receipt: &receipts::Receipt,
    generation: HistoryGeneration,
    report: &mut CopyReport,
) -> Result<Done, Error> {
    let folder = &from.project_root;
    let project = stores
        .registry
        .resolve(folder)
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
            return finish_without_copy(receipt, false, None);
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
            let plan = plan::Plan::new(&projection, done.dropped.clone(), local, generation)
                .map_err(Error::Unavailable)?;
            receipt.save_pending(&plan)?;
            #[cfg(test)]
            tests::after_pending_receipt();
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
