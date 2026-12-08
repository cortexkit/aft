//! Same-machine history copy for a trusted management caller.

mod receipts;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use cortexkit_project_identity::Presence;
use serde::{Deserialize, Serialize};

use super::native::NativeStores;
use super::participant::ResolvedSession;
use super::registry::{self, ExportPaths};
use super::{DropCounts, SnapshotGroup};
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
        if self.session.trim().is_empty()
            || matches!(self.session.as_str(), "__default__" | "unbound")
            || self.session.contains('\0')
        {
            return Err(Error::Invalid("Both session IDs must name bound sessions."));
        }
        self.harness
            .parse()
            .map_err(|_| Error::Invalid("Unknown harness name."))
    }

    fn resolve(self, harness: Harness, root: PathBuf) -> ResolvedSession {
        ResolvedSession {
            registered_ref: String::new(),
            project_root: root,
            harness: self.harness,
            session: self.session,
            storage_harness: harness,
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
    TargetNotEmpty,
    Unavailable(String),
}

/// Copy a session without publishing any changes to its source stores.
/// The caller must authorize the management request before entering here.
pub fn copy(stores: &NativeStores, request: Request) -> Result<Done, Error> {
    if request.request_key.trim().is_empty() || request.request_key.contains('\0') {
        return Err(Error::Invalid("A request key is required."));
    }
    let folder = Path::new(&request.folder);
    if !folder.is_absolute() {
        return Err(Error::Invalid("Folder must be an absolute path."));
    }
    let from_harness = request.from.storage_harness()?;
    let to_harness = request.to.storage_harness()?;
    if from_harness == to_harness && request.from.session == request.to.session {
        return Err(Error::Invalid(
            "Source and target must be different sessions.",
        ));
    }

    let serialized =
        serde_json::to_vec(&request).map_err(|error| Error::Unavailable(error.to_string()))?;
    let mut receipt = receipts::open(&stores.storage_root, &request.request_key, &serialized)?;
    if let Some(done) = receipt.done.take() {
        return Ok(Done {
            already_done: true,
            ..done
        });
    }

    let folder = folder
        .canonicalize()
        .map_err(|_| Error::Invalid("Folder does not exist."))?;
    if !folder.is_dir() {
        return Err(Error::Invalid("Folder must be a directory."));
    }
    let project = stores
        .registry
        .resolve(&folder)
        .map_err(Error::Unavailable)?;
    let root = match project.root_records {
        Presence::Present(records) if !project.gone && !project.project_id.is_empty() => records
            .iter()
            .filter(|record| registry::usable(record))
            .map(|record| Path::new(&record.root))
            .filter(|root| folder.starts_with(root))
            .max_by_key(|root| root.components().count())
            .map(Path::to_path_buf),
        _ => None,
    }
    .ok_or(Error::Invalid("Folder is not in a registered project."))?;

    let from = request.from.resolve(from_harness, root.clone());
    let to = request.to.resolve(to_harness, root);
    let mut locked = stores
        .try_copy(&from, &to)
        .map_err(Error::Unavailable)?
        .ok_or(Error::Busy)?;
    let held = locked
        .target_paths(receipt.pending)
        .map_err(Error::Unavailable)?;
    if !held.is_empty() && !receipt.pending {
        return Err(Error::TargetNotEmpty);
    }

    let mut drops = DropCounts::default();
    let mut paths = ExportPaths::for_project(stores.registry.as_ref(), &project.project_id);
    let snapshot = locked
        .snapshot(&mut paths, &mut drops)
        .map_err(Error::Unavailable)?;
    let projection = if snapshot.groups.is_empty() {
        Vec::new()
    } else {
        snapshot
            .project(stores.registry.as_ref(), &mut drops)
            .map_err(Error::Unavailable)?
    };
    // A retry can complete partial publication, but must never add to history
    // that does not belong to the same projection.
    for (key, paths) in held {
        if !projection.iter().any(|(group, projected)| {
            group.key() == key
                && paths.iter().all(|path| {
                    projected
                        .iter()
                        .any(|candidate| BackupStore::path_key(candidate) == *path)
                })
        }) {
            return Err(Error::TargetNotEmpty);
        }
    }

    let mut done = Done {
        dropped: drops,
        ..Done::default()
    };
    let mut undo_files = BTreeSet::new();
    for (group, paths) in &projection {
        match group {
            SnapshotGroup::Undo { files, .. } => {
                done.undo_entries += files.len();
                undo_files.extend(paths.iter().map(|path| BackupStore::path_key(path)));
            }
            SnapshotGroup::Checkpoint { .. } => done.checkpoints += 1,
        }
    }
    done.undo_files = undo_files.len();
    if !projection.is_empty() {
        if !receipt.pending {
            receipt.save(None)?;
        }
        locked.publish(&projection).map_err(Error::Unavailable)?;
    }
    receipt.save(Some(&done))?;
    Ok(done)
}
