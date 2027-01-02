use super::*;
use std::collections::BTreeMap;

/// A name can be reused with the same path list. Bind a restore question to
/// the saved revision and the backup bytes and link targets it will restore.
#[derive(Clone, PartialEq, Eq)]
pub struct CheckpointApproval {
    revision: u64,
    files: BTreeMap<PathBuf, (Option<u32>, SavedFile)>,
    link_targets: HashMap<PathBuf, PathBuf>,
}

#[derive(Clone, PartialEq, Eq)]
enum SavedFile {
    Contents(blake3::Hash),
    Symlink(PathBuf, bool),
}

/// A view of already loaded checkpoint data, not a second copy of the bytes.
pub enum RestorePreviewFile {
    Contents(std::sync::Arc<[u8]>),
    Symlink(PathBuf),
}

impl CheckpointApproval {
    pub(super) fn of(checkpoint: &Checkpoint) -> Self {
        Self {
            revision: checkpoint.created_order,
            files: checkpoint
                .file_contents
                .iter()
                .map(|(path, file)| {
                    let saved = match &file.kind {
                        CheckpointFileKind::Regular { bytes } => {
                            SavedFile::Contents(blake3::hash(bytes))
                        }
                        CheckpointFileKind::Symlink {
                            target,
                            target_is_dir,
                        } => SavedFile::Symlink(target.clone(), *target_is_dir),
                    };
                    (path.clone(), (file.mode, saved))
                })
                .collect(),
            link_targets: checkpoint.link_targets.clone(),
        }
    }

    pub fn absolute_paths(&self) -> Vec<PathBuf> {
        let mut paths: Vec<_> = self
            .files
            .keys()
            .cloned()
            .map(absolute_checkpoint_path)
            .collect();
        paths.sort();
        paths
    }
}

impl CheckpointStore {
    pub fn preview_restore(
        &mut self,
        session: &str,
        name: &str,
    ) -> Result<CheckpointApproval, AftError> {
        self.history_admission().require_named()?;
        let session = &*crate::backup::namespace::request_session(session)?;
        let _mutation_lock = self.acquire_mutation_lock(Some(session))?;
        self.hydrate_for_read(session)?;
        self.get(session, name).map(CheckpointApproval::of)
    }

    /// Borrow the contents selected by the preview after the caller has checked
    /// its paths. A concurrent replacement must not supply a different diff.
    pub fn preview_restore_files(
        &self,
        session: &str,
        name: &str,
        approval: &CheckpointApproval,
        paths: &[PathBuf],
    ) -> Option<Vec<RestorePreviewFile>> {
        let session = crate::backup::namespace::request_session(session).ok()?;
        let checkpoint = self.get(&session, name).ok()?;
        if &CheckpointApproval::of(checkpoint) != approval {
            return None;
        }
        paths
            .iter()
            .map(|path| {
                let file = checkpoint.file_contents.get(path)?;
                Some(match &file.kind {
                    CheckpointFileKind::Regular { bytes } => {
                        RestorePreviewFile::Contents(bytes.clone())
                    }
                    CheckpointFileKind::Symlink { target, .. } => {
                        RestorePreviewFile::Symlink(target.clone())
                    }
                })
            })
            .collect()
    }

    /// The saved data is rehydrated and compared under the same cross-process
    /// lock that stays held while restoring it.
    pub fn restore_validated_if_current(
        &mut self,
        session: &str,
        name: &str,
        paths: &[PathBuf],
        expected: &CheckpointApproval,
        still_current: &dyn Fn() -> Result<(), AftError>,
    ) -> Result<Option<CheckpointInfo>, AftError> {
        self.restore_validated_impl(session, name, paths, Some((expected, still_current)))
    }
}
