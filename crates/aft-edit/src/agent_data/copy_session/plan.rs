use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::super::snapshot::ProjectedGroups;
use super::super::{DropCounts, ExpectedState, FileRecord, SnapshotGroup};
use super::paths::{CopyPath, CopyPaths};
use crate::backup::boundary::HistoryGeneration;
use crate::backup::BackupStore;

pub(in crate::agent_data) type Projection = ProjectedGroups<CopyPath>;

/// A pending receipt commits to the target paths and saved records, without
/// storing another copy of their blobs. Keep the checkpoint restore guards:
/// unlike undo guards, they were captured from the live tree during projection.
#[derive(Serialize, Deserialize)]
pub(crate) struct Plan {
    pub undo: BTreeSet<String>,
    pub checkpoints: BTreeMap<String, CheckpointPlan>,
    pub dropped: DropCounts,
    // Older pending receipts contain portable paths only.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub local: bool,
    #[serde(default, skip_serializing_if = "HistoryGeneration::is_initial")]
    pub history_generation: HistoryGeneration,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct CheckpointPlan {
    pub created_at: u64,
    pub created_order: u64,
    pub files: BTreeMap<String, ExpectedState>,
}

fn digest(value: impl Serialize) -> Result<String, String> {
    let bytes = serde_json::to_vec(&value).map_err(|error| error.to_string())?;
    Ok(blake3::hash(&bytes).to_hex().to_string())
}

pub(crate) fn checkpoint_file_id(
    path: &Path,
    history_path: &CopyPath,
    mode: Option<u32>,
    before: &[u8],
) -> Result<String, String> {
    digest((
        path.as_os_str().as_encoded_bytes(),
        history_path,
        mode,
        blake3::hash(before).to_hex().as_str(),
    ))
}

fn projected_checkpoint_id(file: &FileRecord<CopyPath>, path: &Path) -> Result<String, String> {
    checkpoint_file_id(
        path,
        &file.path,
        file.mode,
        file.before.as_deref().ok_or("checkpoint missing content")?,
    )
}

pub(crate) struct UndoRecord<'a> {
    pub target_path: &'a Path,
    pub operation: &'a str,
    pub id: &'a str,
    pub order: u128,
    pub timestamp: u64,
    pub mode: Option<u32>,
    pub before: Option<&'a [u8]>,
    pub history_path: &'a CopyPath,
    pub expected: &'a ExpectedState,
}

impl UndoRecord<'_> {
    pub(crate) fn digest(&self) -> Result<String, String> {
        digest((
            self.target_path.as_os_str().as_encoded_bytes(),
            self.operation,
            self.id,
            self.order,
            self.timestamp,
            self.mode,
            self.before
                .map(|bytes| blake3::hash(bytes).to_hex().to_string()),
            self.history_path,
            self.expected,
        ))
    }
}

fn projected_undo_id(
    operation: &str,
    file: &FileRecord<CopyPath>,
    path: &Path,
) -> Result<String, String> {
    UndoRecord {
        target_path: &BackupStore::path_key(path),
        operation,
        id: &file.id,
        order: file.order,
        timestamp: file.timestamp,
        mode: file.mode,
        before: file.before.as_deref(),
        history_path: &file.path,
        expected: &file.expected,
    }
    .digest()
}

impl Plan {
    pub(super) fn new(
        projection: &Projection,
        dropped: DropCounts,
        local: bool,
        history_generation: HistoryGeneration,
    ) -> Result<Self, String> {
        let mut plan = Self {
            undo: BTreeSet::new(),
            checkpoints: BTreeMap::new(),
            dropped,
            local,
            history_generation,
        };
        for (group, paths) in projection {
            match group {
                SnapshotGroup::Undo { id, files } => {
                    for (file, path) in files.iter().zip(paths) {
                        if !plan.undo.insert(projected_undo_id(id, file, path)?) {
                            return Err("duplicate undo record in copy plan".into());
                        }
                    }
                }
                SnapshotGroup::Checkpoint {
                    name,
                    created_at,
                    created_order,
                    files,
                } => {
                    let mut checkpoint = CheckpointPlan {
                        created_at: *created_at,
                        created_order: *created_order,
                        files: BTreeMap::new(),
                    };
                    for (file, path) in files.iter().zip(paths) {
                        let file_id = projected_checkpoint_id(file, path)?;
                        if checkpoint
                            .files
                            .insert(file_id, file.expected.clone())
                            .is_some()
                        {
                            return Err("duplicate checkpoint file in copy plan".into());
                        }
                    }
                    if plan.checkpoints.insert(name.clone(), checkpoint).is_some() {
                        return Err("duplicate checkpoint in copy plan".into());
                    }
                }
            }
        }
        Ok(plan)
    }

    pub(super) fn resume(
        &self,
        groups: Vec<SnapshotGroup<CopyPath>>,
        copy_paths: &mut CopyPaths<'_>,
    ) -> Result<Option<Projection>, String> {
        let mut undo = self.undo.clone();
        let mut checkpoints: BTreeSet<_> = self.checkpoints.keys().collect();
        let mut projection = Vec::new();
        // The working files may have changed since the copy started. Resume
        // only the original records; restore still checks their saved guards.
        for mut group in groups {
            match &mut group {
                SnapshotGroup::Undo { id, files } => {
                    let mut paths = Vec::new();
                    let mut retained = Vec::new();
                    for file in std::mem::take(files) {
                        let Ok(path) = copy_paths.project(&file.path)? else {
                            continue;
                        };
                        if undo.remove(&projected_undo_id(id, &file, &path)?) {
                            retained.push(file);
                            paths.push(path);
                        }
                    }
                    if !retained.is_empty() {
                        *files = retained;
                        projection.push((group, paths));
                    }
                }
                SnapshotGroup::Checkpoint {
                    name,
                    created_at,
                    created_order,
                    files,
                } => {
                    let Some(planned) = self.checkpoints.get(name) else {
                        continue;
                    };
                    if !checkpoints.remove(name)
                        || *created_at != planned.created_at
                        || *created_order != planned.created_order
                        || files.len() != planned.files.len()
                    {
                        return Ok(None);
                    }
                    let mut paths = Vec::new();
                    let mut guards = planned.files.clone();
                    for file in files {
                        let Ok(path) = copy_paths.project(&file.path)? else {
                            return Ok(None);
                        };
                        let Some(guard) = guards.remove(&projected_checkpoint_id(file, &path)?)
                        else {
                            return Ok(None);
                        };
                        file.expected = guard;
                        paths.push(path);
                    }
                    projection.push((group, paths));
                }
            }
        }
        Ok((undo.is_empty() && checkpoints.is_empty()).then_some(projection))
    }
}
