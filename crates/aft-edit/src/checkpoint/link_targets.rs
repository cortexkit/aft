//! A checkpoint can hold a link together with the file that the link leads to.
//! Both are ordinary entries, so nothing in the saved format connects them.

use std::path::{Path, PathBuf};

use super::{Checkpoint, CheckpointFileKind, CheckpointStore};
use crate::error::AftError;
use crate::path_identity::normalize_path;
use aft_base::policy_path::policy_path;

impl CheckpointStore {
    /// The files whose text a caller means who names some of `paths`: for each
    /// link that the checkpoint holds, the file it leads to, if that was saved
    /// too. Up to AFT 0.75 only the link was, and then it adds nothing.
    pub fn saved_link_targets(
        &mut self,
        session: &str,
        name: &str,
        paths: &[PathBuf],
    ) -> Result<Vec<PathBuf>, AftError> {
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
    fn saved_link_target(&self, link: &Path) -> Option<PathBuf> {
        let CheckpointFileKind::Symlink {
            target,
            target_is_dir: false,
        } = &self.file_contents.get(link)?.kind
        else {
            return None;
        };
        let saved_text_at = |place: &Path| {
            self.file_contents
                .iter()
                .find(|(path, file)| {
                    matches!(file.kind, CheckpointFileKind::Regular { .. })
                        && normalize_path(path) == place
                })
                .map(|(path, _)| path.clone())
        };
        // Go by the saved address of the link. By now the link can lead
        // elsewhere, and another link can stand where the file was.
        let address = link.parent()?.join(target);
        let entry = policy_path(address.parent()?).join(address.file_name()?);
        // The address can also be that of a second link.
        saved_text_at(&entry).or_else(|| saved_text_at(&policy_path(&entry)))
    }
}
