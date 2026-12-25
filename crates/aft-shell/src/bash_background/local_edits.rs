//! Local versions of `return_paths` files that changed while the job ran.
//!
//! The runner's copy is built from the files as they were submitted. Its copy
//! still replaces the local file, as `return_paths` promises, but a version
//! written here in the meantime goes to the chat's undo history first.

use crate::backup::namespace::{managed_head_of_task, AgentHistory, EnterError, Namespace};
use crate::backup::{with_request_harness, BackupStore};
use crate::bash_background::registry::{BgTask, BgTaskRegistry};
use serde::{Deserialize, Serialize};
use std::cell::OnceCell;
use std::fs;
use std::io::{self, Read};
use std::path::Path;
use std::sync::Arc;
use subc_protocol::scope::ScopeStamp;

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
    /// It is in the chat's undo history.
    Saved,
    /// Undo history is off, or the file is one it doesn't keep.
    NotSaved,
}

/// Each requested file as it is now; `None` for one that doesn't exist.
pub(crate) fn stamp_paths(workdir: &Path, paths: &[String]) -> Vec<Option<FileStamp>> {
    paths
        .iter()
        .map(|path| stamp(&workdir.join(path)))
        .collect()
}

#[cfg(unix)]
fn stamp(path: &Path) -> Option<FileStamp> {
    use std::os::unix::fs::MetadataExt;
    let metadata = fs::symlink_metadata(path).ok()?;
    Some(FileStamp {
        size: metadata.size(),
        modified_s: metadata.mtime(),
        modified_ns: metadata.mtime_nsec(),
        inode: metadata.ino(),
    })
}

#[cfg(windows)]
fn stamp(path: &Path) -> Option<FileStamp> {
    use crate::file_identity::{symlink_metadata, FileIdentity};
    use std::os::windows::fs::MetadataExt;
    /// Windows counts file times in steps of 100 ns.
    const STEPS_PER_SECOND: u64 = 10_000_000;
    let (metadata, identity) = symlink_metadata(path).ok()?;
    let written = metadata.last_write_time();
    Some(FileStamp {
        size: metadata.file_size(),
        modified_s: (written / STEPS_PER_SECOND) as i64,
        modified_ns: (written % STEPS_PER_SECOND * 100) as i64,
        inode: match identity {
            FileIdentity::Known { index, .. } => index,
            FileIdentity::Unavailable => 0,
        },
    })
}

/// Saves a task's newer local versions to the undo history its chat reads.
pub(crate) struct LocalEdits {
    /// The requested files at submission, in request order. Empty for a
    /// task submitted before AFT recorded them.
    pub(crate) submitted: Vec<Option<FileStamp>>,
    pub(crate) store: Option<Arc<parking_lot::Mutex<BackupStore>>>,
    pub(crate) session: String,
    pub(crate) harness: String,
    /// Shared by all files of the job, so one undo restores them together.
    pub(crate) operation: String,
    /// The scope the daemon stamped the task with at launch. It names a
    /// managed head's agent even after a restart or a move to another
    /// harness.
    pub(crate) scope: Option<ScopeStamp>,
    pub(crate) history: OnceCell<Result<Option<TaskHistory>, String>>,
}

/// A managed head's undo history, held until the job's files are placed.
/// One opening serves them all, so a busy lock is waited for once.
pub(crate) struct TaskHistory {
    native: Namespace,
    agent: AgentHistory,
}

/// A newer local version about to be replaced.
pub(crate) struct Replacing {
    pub(crate) version: ReplacedVersion,
    backup_id: Option<String>,
}

impl LocalEdits {
    fn open_history(
        &self,
        store: &parking_lot::Mutex<BackupStore>,
    ) -> Result<Option<TaskHistory>, String> {
        let Some((native, agent)) = self
            .scope
            .as_ref()
            .and_then(|scope| managed_head_of_task(&self.harness, &self.session, scope))
        else {
            return Ok(None);
        };
        let storage = store.lock().agent_history_storage();
        let opened = storage
            .ok_or_else(|| EnterError::Unavailable("missing aft.db".into()))
            .and_then(|(root, db)| AgentHistory::for_task(&root, &db, &native, agent));
        match opened {
            Ok(agent) => Ok(Some(TaskHistory { native, agent })),
            Err(EnterError::Stale) => Err("this session now belongs to another agent".into()),
            Err(EnterError::Unavailable(detail)) => {
                crate::slog_warn!("could not open agent undo history: {detail}");
                Err("undo history is unavailable".into())
            }
        }
    }

    fn in_history<R>(
        &self,
        store: &parking_lot::Mutex<BackupStore>,
        run: impl FnOnce(&mut BackupStore) -> R,
    ) -> Result<R, String> {
        let history = self.history.get_or_init(|| self.open_history(store));
        let run = || run(&mut store.lock());
        Ok(match history.as_ref().map_err(String::clone)? {
            Some(history) => history.agent.run(&history.native, false, run),
            None => with_request_harness(&self.harness, run),
        })
    }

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
            Some(store) => self
                .in_history(store, |store| {
                    store
                        .snapshot_for_background_write(
                            &self.session,
                            path,
                            "replaced by the build server's copy (return_paths)",
                            &self.operation,
                        )
                        .map_err(|error| error.to_string())
                })
                .and_then(|saved| saved)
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
            // The history that saved the version is still open.
            let _ = self.in_history(store, |store| {
                store.finish_background_write(&self.session, path, id);
            });
        }
    }
}

#[cfg(unix)]
fn read_exact_at(file: &fs::File, bytes: &mut [u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, bytes, offset)
}

#[cfg(windows)]
fn read_exact_at(mut file: &fs::File, bytes: &mut [u8], offset: u64) -> io::Result<()> {
    use std::io::{Seek, SeekFrom};
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(bytes)
}

fn same_bytes(path: &Path, returned: &fs::File) -> io::Result<bool> {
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
        read_exact_at(returned, &mut returned_bytes[..count], offset)?;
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
        let (harness, scope) = task.lock_state().map_or_else(
            |_| Default::default(),
            |state| {
                let metadata = &state.metadata;
                (metadata.harness.clone(), metadata.scope.clone())
            },
        );
        LocalEdits {
            submitted,
            store: self
                .inner
                .undo_store
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
            session: task.session_id.clone(),
            harness: harness.unwrap_or_default(),
            operation: crate::backup::new_op_id(),
            scope,
            history: OnceCell::new(),
        }
    }
}
