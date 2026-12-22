//! Local versions of `return_paths` files that changed while the job ran.
//!
//! The runner's copy is built from the files as they were submitted. Its copy
//! still replaces the local file, as `return_paths` promises, but a version
//! written here in the meantime goes to the session's undo history first.

use serde::{Deserialize, Serialize};

/// What tells one version of a file from another without reading it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FileStamp {
    size: u64,
    modified_s: i64,
    modified_ns: i64,
    inode: u64,
}

/// What a returned file did to a local version newer than the submitted one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[doc(hidden)]
pub enum ReplacedVersion {
    /// It is in the session's undo history.
    Saved,
    /// Undo history is off, or the file is one it doesn't keep.
    NotSaved,
}

#[cfg(unix)]
pub(crate) use unix::{stamp_paths, LocalEdits};

#[cfg(unix)]
mod unix {
    use super::{FileStamp, ReplacedVersion};
    use crate::backup::{with_request_harness, BackupStore};
    use crate::bash_background::registry::{BgTask, BgTaskRegistry};
    use std::fs;
    use std::io::{self, Read};
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;
    use std::sync::Arc;

    /// Each requested file as it is now; `None` for one that doesn't exist.
    pub(crate) fn stamp_paths(workdir: &Path, paths: &[String]) -> Vec<Option<FileStamp>> {
        paths
            .iter()
            .map(|path| stamp(&workdir.join(path)))
            .collect()
    }

    fn stamp(path: &Path) -> Option<FileStamp> {
        let metadata = fs::symlink_metadata(path).ok()?;
        Some(FileStamp {
            size: metadata.size(),
            modified_s: metadata.mtime(),
            modified_ns: metadata.mtime_nsec(),
            inode: metadata.ino(),
        })
    }

    /// Saves a task's newer local versions to its session's undo history.
    pub(crate) struct LocalEdits {
        /// The requested files at submission, in request order. Empty for a
        /// task submitted before AFT recorded them.
        pub(crate) submitted: Vec<Option<FileStamp>>,
        pub(crate) store: Option<Arc<parking_lot::Mutex<BackupStore>>>,
        pub(crate) session: String,
        pub(crate) harness: String,
        /// Shared by all files of the job, so one undo restores them together.
        pub(crate) operation: String,
    }

    /// A newer local version about to be replaced.
    pub(crate) struct Replacing {
        pub(crate) version: ReplacedVersion,
        backup_id: Option<String>,
    }

    impl LocalEdits {
        /// Save the file at `path` when it is not the submitted version and
        /// differs from the copy about to replace it. An error means it could
        /// not be saved and must not be replaced.
        pub(crate) fn before_replace(
            &self,
            index: usize,
            path: &Path,
            returned: &fs::File,
        ) -> Result<Option<Replacing>, String> {
            let Some(submitted) = self.submitted.get(index) else {
                return Ok(None);
            };
            let now = stamp(path);
            if now.is_none() || now == *submitted || same_bytes(path, returned).unwrap_or(false) {
                return Ok(None);
            }
            let backup_id = match &self.store {
                None => None,
                Some(store) => with_request_harness(&self.harness, || {
                    store.lock().snapshot_for_background_write(
                        &self.session,
                        path,
                        "replaced by the build server's copy (return_paths)",
                        &self.operation,
                    )
                })
                .map_err(|error| {
                    format!("a newer local version could not be saved for undo: {error}")
                })?,
            };
            Ok(Some(Replacing {
                version: if backup_id.is_some() {
                    ReplacedVersion::Saved
                } else {
                    ReplacedVersion::NotSaved
                },
                backup_id,
            }))
        }

        /// Record what replaced the saved version, so that undo can tell the
        /// returned copy from a later change.
        pub(crate) fn after_replace(&self, path: &Path, replacing: &Replacing) {
            if let (Some(store), Some(id)) = (&self.store, &replacing.backup_id) {
                with_request_harness(&self.harness, || {
                    store
                        .lock()
                        .finish_background_write(&self.session, path, id);
                });
            }
        }
    }

    fn same_bytes(path: &Path, returned: &fs::File) -> io::Result<bool> {
        use std::os::unix::fs::FileExt;
        let mut local = fs::File::open(path)?;
        if local.metadata()?.len() != returned.metadata()?.len() {
            return Ok(false);
        }
        let mut offset = 0;
        let mut local_bytes = vec![0; 64 * 1024];
        let mut returned_bytes = vec![0; 64 * 1024];
        loop {
            let count = local.read(&mut local_bytes)?;
            if count == 0 {
                return Ok(true);
            }
            returned.read_exact_at(&mut returned_bytes[..count], offset)?;
            if local_bytes[..count] != returned_bytes[..count] {
                return Ok(false);
            }
            offset += count as u64;
        }
    }

    impl BgTaskRegistry {
        /// The undo history of the project this registry belongs to.
        pub fn set_undo_store(&self, store: Arc<parking_lot::Mutex<BackupStore>>) {
            *self
                .inner
                .undo_store
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(store);
        }

        pub(crate) fn local_edits(
            &self,
            task: &BgTask,
            submitted: Vec<Option<FileStamp>>,
        ) -> LocalEdits {
            let harness = task
                .lock_state()
                .ok()
                .and_then(|state| state.metadata.harness.clone())
                .unwrap_or_default();
            LocalEdits {
                submitted,
                store: self
                    .inner
                    .undo_store
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone(),
                session: task.session_id.clone(),
                harness,
                operation: crate::backup::new_op_id(),
            }
        }
    }
}
