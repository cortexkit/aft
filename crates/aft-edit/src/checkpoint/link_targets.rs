//! Selective restore follows only the links whose targets the checkpoint added.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::{Checkpoint, CheckpointFileKind, CheckpointRequest, CheckpointStore};
use crate::error::AftError;

impl CheckpointStore {
    /// Save a named selection and remember which targets it added for links.
    pub fn create_for_files_with_link_targets(
        &mut self,
        session: &str,
        name: &str,
        files: Vec<PathBuf>,
        link_targets: HashMap<PathBuf, PathBuf>,
    ) -> Result<super::CheckpointInfo, AftError> {
        let request = CheckpointRequest::Named {
            explicit_files: !files.is_empty(),
        };
        self.create_impl(session, name, files, None, None, request, link_targets)
    }

    /// Return the targets that were added for these links. Older checkpoints
    /// have no associations, even if they contain both a link and its target.
    pub fn saved_link_targets(
        &mut self,
        session: &str,
        name: &str,
        paths: &[PathBuf],
    ) -> Result<Vec<PathBuf>, AftError> {
        self.history_admission().require_named()?;
        let session = &*crate::backup::namespace::request_session(session)?;
        let _mutation_lock = self.acquire_mutation_lock(Some(session))?;
        self.hydrate_for_read(session)?;
        let checkpoint = self.get(session, name)?;
        Ok(paths
            .iter()
            .filter_map(|path| checkpoint.saved_link_target(path))
            .collect())
    }
}

impl Checkpoint {
    pub(super) fn durable_link_targets(&self) -> HashMap<PathBuf, PathBuf> {
        // The disk format stores paths as UTF-8. Never turn a lossy spelling
        // into a relation to a different file that actually has that name.
        self.link_targets
            .iter()
            .filter(|(link, target)| link.to_str().is_some() && target.to_str().is_some())
            .map(|(link, target)| (link.clone(), target.clone()))
            .collect()
    }

    fn saved_link_target(&self, link: &Path) -> Option<PathBuf> {
        let target = self.link_targets.get(link)?;
        Self::holds_link_and_target(&self.file_contents, link, target).then(|| target.clone())
    }

    pub(super) fn holds_link_and_target(
        files: &HashMap<PathBuf, super::CheckpointFile>,
        link: &Path,
        target: &Path,
    ) -> bool {
        files.get(link).is_some_and(|file| {
            matches!(
                file.kind,
                CheckpointFileKind::Symlink {
                    target_is_dir: false,
                    ..
                }
            )
        }) && files
            .get(target)
            .is_some_and(|file| matches!(file.kind, CheckpointFileKind::Regular { .. }))
    }
}
