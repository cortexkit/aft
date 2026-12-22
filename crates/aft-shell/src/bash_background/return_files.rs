//! Files a `runon` job copies back from the build server (`return_paths`).
//!
//! The runner streams each requested file in `return_chunk` records and then
//! reports every path in one `return_manifest`. [`ReturnReceiver`] stages the
//! bytes of each path in a private file inside the project and moves it to the
//! requested path only after the manifest verified its size and SHA-256
//! (checked by the contract crate's `ReturnAssembler`). A path that failed,
//! did not verify, or would resolve outside the project writes nothing and
//! leaves any file already there untouched.
//!
//! [`ReturnedPath`] is the per-path outcome saved with the task, and
//! [`render_report`] prints it with the command's result.

use serde::{Deserialize, Serialize};

/// Most paths one bash call may ask the runner to copy back.
pub(crate) const MAX_RETURN_PATHS: usize = 64;

#[path = "return_types.rs"]
pub(crate) mod return_types;
pub(crate) use return_types::{ReplacedVersion, ReturnOutcome, ReturnedPath};

#[cfg(unix)]
/// Use the checkout the runner snapshots for submission checks and returned writes.
/// Non-git workdirs retain the project boundary;
/// request construction separately refuses workdirs it cannot snapshot.
pub fn return_paths_root(
    project_root: &std::path::Path,
    workdir: &std::path::Path,
) -> std::path::PathBuf {
    super::remote::worktree_root_containing(
        workdir,
        crate::exec_remote::DirectoryKind::WorkingDirectory,
    )
    .ok()
    .flatten()
    .unwrap_or_else(|| project_root.to_path_buf())
}

/// Why a requested path was not written locally.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[doc(hidden)]
pub enum NotReturned {
    /// The runner's manifest named this failure cause (`missing`,
    /// `not_regular`, `escape`, `over_cap`, `read_error`, `expired`, or a
    /// cause this version does not know).
    Runner { cause: String },
    /// The bytes the runner sent did not pass the stream checks, so every
    /// path of the job was discarded. `code` is the checker's error code.
    Unverified { code: String },
    /// A bounded replay could not recover these returned-file records.
    ReplayGap { from_seq: u64, before_seq: u64 },
    /// The job ended without the runner's per-path report.
    NoReport,
    /// The local destination, or a symlink on the way to it, leads outside
    /// the project.
    OutsideProject,
    /// Staging or placing the verified file failed locally.
    LocalWrite { error: String },
    /// A symlink or something other than a regular file is at the local
    /// path. It is never followed or replaced.
    NotRegular,
}

// Only the Unix remote-run path prints the report.
#[cfg_attr(not(unix), allow(dead_code))]
impl NotReturned {
    fn describe(&self, cap_bytes: u64) -> String {
        match self {
            Self::Runner { cause } => match cause.as_str() {
                "missing" => "no such file on the server".into(),
                "not_regular" => "not a regular file on the server".into(),
                "escape" => "it resolves outside the checkout on the server".into(),
                "over_cap" => format!(
                    "it would take the total past the {} limit",
                    format_cap(cap_bytes)
                ),
                "read_error" => {
                    "the server could not read it, or it changed while being read".into()
                }
                "expired" => "the server no longer keeps this job's files".into(),
                other => format!("the server reported {}", other.escape_default()),
            },
            Self::Unverified { code } => {
                format!("the copy failed verification ({code}); nothing was written")
            }
            Self::ReplayGap {
                from_seq,
                before_seq,
            } => format!(
                "the build server's replay was missing returned-file records seq {from_seq}-{}",
                before_seq.saturating_sub(1)
            ),
            Self::NoReport => "the server sent no report for it".into(),
            Self::OutsideProject => "the local path resolves outside the project".into(),
            Self::LocalWrite { error } => format!("could not write it here: {error}"),
            Self::NotRegular => {
                "a symlink or other non-regular file is already at this path; AFT left it unchanged"
                    .into()
            }
        }
    }
}

// Only the Unix remote-run path prints the report.
#[cfg_attr(not(unix), allow(dead_code))]
fn format_cap(bytes: u64) -> String {
    const MIB: u64 = 1024 * 1024;
    if bytes % MIB == 0 {
        format!("{} MiB", bytes / MIB)
    } else {
        format!("{bytes}-byte")
    }
}

/// The block printed after a remote command's output: each requested path
/// once, returned with its size or not returned with the reason.
// Only the Unix remote-run path prints the report.
#[cfg(test)]
pub(crate) fn render_report(paths: &[ReturnedPath]) -> String {
    render_report_with_cap(paths, crate::exec_remote::return_max_bytes())
}

#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn render_report_with_cap(paths: &[ReturnedPath], cap: u64) -> String {
    let mut block = String::from("Files requested back from the server (return_paths):");
    for entry in paths {
        let path = entry.path.escape_default();
        match &entry.outcome {
            ReturnOutcome::Returned { bytes, replaced } => block.push_str(&format!(
                "\n  {path}: returned ({bytes} byte{}){}",
                if *bytes == 1 { "" } else { "s" },
                match replaced {
                    None => "",
                    Some(ReplacedVersion::Saved) =>
                        ", replacing a newer local version; undo restores that version",
                    Some(ReplacedVersion::NotSaved) =>
                        ", replacing a newer local version that was not saved for undo",
                }
            )),
            ReturnOutcome::NotReturned { reason } => block.push_str(&format!(
                "\n  {path}: not returned ({})",
                reason.describe(cap)
            )),
        }
    }
    block
}

/// The note added when a command that asked for `return_paths` ran on this
/// machine instead of the build server.
// Only the Unix remote-run path prints the report.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) const LOCAL_RUN_NOTE: &str =
    "return_paths: the command ran on this machine, so its files are already where it wrote them; nothing was copied back";

/// Validate workdir-relative file paths before submission. Cancel dot components
/// in paths with `..` so that they name the same file on the runner and locally.
/// Check these paths against the checkout lexically; symlinks are checked separately.
#[doc(hidden)]
pub fn check_requested_paths(
    paths: &[String],
    workdir: &std::path::Path,
    root: &std::path::Path,
) -> Result<Vec<String>, String> {
    use crate::path_identity::lexical_normalize;
    use std::path::{Component, Path};
    if paths.len() > MAX_RETURN_PATHS {
        return Err(format!(
            "return_paths lists {} paths; at most {MAX_RETURN_PATHS} are allowed",
            paths.len()
        ));
    }
    let mut checked = Vec::with_capacity(paths.len());
    for path in paths {
        let shown = path.escape_default();
        if path.trim().is_empty() {
            return Err("return_paths has an empty path".into());
        }
        if path.contains('\0') {
            return Err(format!("return_paths path {shown} contains a NUL byte"));
        }
        let parsed = Path::new(path);
        if parsed.is_absolute() || path.starts_with(['/', '\\']) || parsed.has_root() {
            return Err(format!(
                "return_paths path {shown} must be relative to workdir"
            ));
        }
        if parsed
            .components()
            .any(|component| matches!(component, Component::Prefix(_)))
        {
            return Err(format!("return_paths path {shown} must not use .."));
        }
        let has_parent = parsed.components().any(|part| part == Component::ParentDir);
        let normalized = if has_parent {
            let relative = lexical_normalize(parsed);
            let mut base = workdir.to_path_buf();
            // Pop leading parents explicitly: normalizing an absolute join
            // would silently discard steps above the filesystem root.
            let mut suffix = relative.as_path();
            while let Ok(rest) = suffix.strip_prefix("..") {
                if !base.pop() {
                    return Err(format!("return_paths path {shown} must not use .."));
                }
                suffix = rest;
            }
            if !base.join(suffix).starts_with(root) {
                return Err(format!("return_paths path {shown} must not use .."));
            }
            Some(relative)
        } else {
            None
        };
        if path.ends_with(['/', '\\']) || parsed.file_name().is_none() {
            return Err(format!(
                "return_paths path {shown} names a directory; list the files to copy back"
            ));
        }
        let path =
            normalized.map_or_else(|| path.clone(), |path| path.to_string_lossy().into_owned());
        if checked.contains(&path) {
            return Err(format!("return_paths lists {shown} twice"));
        }
        checked.push(path);
    }
    Ok(checked)
}

/// Where a returned path's file goes, as resolved before any of it is written.
#[derive(Debug, PartialEq, Eq)]
#[doc(hidden)]
pub struct Destination {
    /// The resolved file to replace or create.
    pub target: std::path::PathBuf,
    /// Parent directories that do not exist yet, shallowest first. Each lies
    /// below an existing directory already checked to be inside the project.
    pub missing_dirs: Vec<std::path::PathBuf>,
}

/// The parent of a returned path's file: the deepest directory that exists,
/// resolved through any symlinks and refused unless it is inside `root`
/// (which must itself be resolved), the names of the directories below it
/// that do not exist yet, and the file's own name.
pub(crate) struct ResolvedParent {
    pub existing: std::path::PathBuf,
    pub missing: Vec<std::ffi::OsString>,
    pub file_name: std::ffi::OsString,
}

pub(crate) fn resolve_parent(
    root: &std::path::Path,
    requested: &std::path::Path,
) -> Result<ResolvedParent, NotReturned> {
    use std::fs;
    let file_name = requested
        .file_name()
        .ok_or_else(|| NotReturned::LocalWrite {
            error: "the path has no file name".into(),
        })?
        .to_owned();
    let parent = requested.parent().ok_or(NotReturned::OutsideProject)?;
    let mut existing = parent;
    let mut missing = Vec::new();
    while fs::symlink_metadata(existing).is_err() {
        missing.push(
            existing
                .file_name()
                .ok_or(NotReturned::OutsideProject)?
                .to_owned(),
        );
        existing = existing.parent().ok_or(NotReturned::OutsideProject)?;
    }
    let resolved = fs::canonicalize(existing).map_err(|_| NotReturned::OutsideProject)?;
    if !resolved.starts_with(root) {
        return Err(NotReturned::OutsideProject);
    }
    missing.reverse();
    Ok(ResolvedParent {
        existing: resolved,
        missing,
        file_name,
    })
}

/// The local file a returned path writes: `requested` resolved through any
/// symlinks, refused unless every existing part of it stays inside `root`
/// (which must itself be resolved). Nothing is created here. This is the
/// check made before the job is submitted; placing the file later refuses a
/// symlink at the path itself instead of following it.
#[doc(hidden)]
pub fn resolve_destination(
    root: &std::path::Path,
    requested: &std::path::Path,
) -> Result<Destination, NotReturned> {
    use std::{fs, io};
    let local = |error: io::Error| NotReturned::LocalWrite {
        error: error.to_string(),
    };
    let parent = resolve_parent(root, requested)?;
    let mut directory = parent.existing;
    let mut missing_dirs = Vec::with_capacity(parent.missing.len());
    for component in parent.missing {
        directory.push(component);
        missing_dirs.push(directory.clone());
    }
    let target = directory.join(parent.file_name);
    if !missing_dirs.is_empty() {
        return Ok(Destination {
            target,
            missing_dirs,
        });
    }
    match fs::symlink_metadata(&target) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Destination {
            target,
            missing_dirs,
        }),
        Err(error) => Err(local(error)),
        Ok(metadata) => {
            // Like `write`, a symlink is followed to its target, which must
            // itself be inside the project.
            let resolved = if metadata.file_type().is_symlink() {
                fs::canonicalize(&target).map_err(|_| NotReturned::OutsideProject)?
            } else {
                target
            };
            if !resolved.starts_with(root) {
                return Err(NotReturned::OutsideProject);
            }
            if fs::metadata(&resolved).map_err(local)?.is_dir() {
                return Err(NotReturned::LocalWrite {
                    error: "a directory is at this path".into(),
                });
            }
            Ok(Destination {
                target: resolved,
                missing_dirs,
            })
        }
    }
}

/// Staging files and directories a task created for its returned files,
/// saved in the task record before each is created. After a restart they
/// are removed from these recorded places; nothing is found by scanning.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StagingRecord {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<std::path::PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dirs: Vec<std::path::PathBuf>,
}

impl StagingRecord {
    pub(crate) fn is_empty(&self) -> bool {
        self.files.is_empty() && self.dirs.is_empty()
    }
}

/// The name of a path's staging file in the task's private control folder:
/// specific to the task and the path's position in `return_paths`.
// Only the Unix remote-run path stages returned files.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn staging_name(task_id: &str, index: usize) -> String {
    format!(".aft-return-{task_id}-{index}.part")
}

/// Remove what an earlier AFT process staged for this task and did not
/// finish: each recorded staging file, then each recorded directory that is
/// still empty, deepest first. A recorded file whose name is not one of this
/// task's staging names is left alone.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn remove_recorded_staging(record: &StagingRecord, task_id: &str) {
    let prefix = format!(".aft-return-{task_id}-");
    for file in &record.files {
        let ours = file
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with(&prefix) && name.ends_with(".part"));
        if ours {
            let _ = std::fs::remove_file(file);
        }
    }
    for dir in record.dirs.iter().rev() {
        remove_empty_dir(dir);
    }
}

/// Remove a directory AFT created, only when its path still resolves to
/// itself, so a path already redirected through a symlink is left alone. The
/// removal itself goes by path, so this narrows rather than closes a race;
/// at worst it removes an empty directory. A failed removal, including for a
/// directory that is not empty, is ignored.
#[cfg_attr(not(unix), allow(dead_code))]
fn remove_empty_dir(dir: &std::path::Path) {
    if std::fs::canonicalize(dir).is_ok_and(|resolved| resolved == dir) {
        // Fails, and keeps the directory, when anything is in it.
        let _ = std::fs::remove_dir(dir);
    }
}

#[cfg(unix)]
pub(crate) use receiver::ReturnReceiver;
#[cfg(all(unix, test))]
pub(crate) use receiver::{
    with_before_destination_walk_for_test, with_before_publish_for_test, with_copy_for_test,
    STOPPED_FOR_TEST,
};

#[cfg(unix)]
mod receiver {
    use super::{
        remove_empty_dir, resolve_parent, staging_name, NotReturned, ReplacedVersion,
        ReturnOutcome, ReturnedPath, StagingRecord,
    };
    use crate::bash_background::persistence::PinnedDir;
    use crate::bash_background::registry::local_edits::LocalEdits;
    use crate::exec_remote::types::{
        returned_file_mode, ReturnAssembler, ReturnChunk, ReturnManifest, ReturnManifestOutcome,
        ReturnPathsFailureCause,
    };
    use sha2::Digest;
    use std::cell::OnceCell;
    use std::ffi::{CString, OsStr, OsString};
    use std::fs;
    use std::io::{self, Read, Seek, SeekFrom, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Component, Path, PathBuf};
    use std::sync::Arc;

    /// Saves staging files and directories in the task record before the
    /// receiver creates them, so a restart can remove them.
    pub(crate) type Recorder<'a> = dyn FnMut(&StagingRecord) -> io::Result<()> + 'a;

    /// One path's bytes as received so far, in a file in the task's private
    /// control folder, which no sandboxed command can write.
    struct Staged {
        name: OsString,
        file: fs::File,
    }

    /// Receives one job's returned files and places those that verify.
    pub(crate) struct ReturnReceiver {
        paths: Vec<String>,
        cap_bytes: u64,
        task_id: String,
        /// The command's working directory; requested paths are relative to it.
        cwd: PathBuf,
        /// The resolved project root. Every destination must resolve inside it.
        root: PathBuf,
        /// The resolved checkout the runner's workspace reports are relative
        /// to, when the workdir is in one.
        checkout_root: Option<PathBuf>,
        /// The task's private control folder, where received bytes are staged.
        private: Arc<PinnedDir>,
        /// Permissions allowed by file creation in the private folder, or a
        /// cached failure so later files don't try the probe again.
        allowed_mode: OnceCell<Option<u32>>,
        /// `None` once a stream check failed; every path is then discarded.
        assembler: Option<ReturnAssembler>,
        stream_error: Option<String>,
        replay_gap: Option<(u64, u64)>,
        staged: Vec<Option<Staged>>,
        /// A local staging failure for one path. That path is not placed even
        /// if the manifest verifies it.
        write_errors: Vec<Option<NotReturned>>,
        /// Directories this receiver created in the project, shallowest
        /// first. Those still empty when the job's files are settled are
        /// removed again.
        created_dirs: Vec<PathBuf>,
        received_chunk: bool,
        /// The last accepted chunk's path index, offset and SHA-256. If saving
        /// the stream cursor fails after a chunk was taken, the stream
        /// delivers that chunk again; an exact repeat is not new data.
        last_chunk: Option<(u32, u64, [u8; 32])>,
        /// Saves a local version newer than the submitted one before the
        /// returned copy replaces it.
        local_edits: Option<LocalEdits>,
    }

    impl ReturnReceiver {
        pub(crate) fn new(
            paths: Vec<String>,
            cap_bytes: u64,
            cwd: &Path,
            project_root: &Path,
            checkout_root: Option<&Path>,
            private: Arc<PinnedDir>,
            task_id: &str,
        ) -> io::Result<Self> {
            Ok(Self {
                staged: (0..paths.len()).map(|_| None).collect(),
                write_errors: vec![None; paths.len()],
                assembler: Some(ReturnAssembler::new(&paths, cap_bytes)),
                paths,
                cap_bytes,
                task_id: task_id.to_string(),
                cwd: cwd.to_path_buf(),
                root: fs::canonicalize(project_root)?,
                checkout_root: checkout_root.map(Path::to_path_buf),
                private,
                allowed_mode: OnceCell::new(),
                stream_error: None,
                replay_gap: None,
                created_dirs: Vec::new(),
                received_chunk: false,
                last_chunk: None,
                local_edits: None,
            })
        }

        pub(crate) fn keep_local_edits(mut self, local_edits: LocalEdits) -> Self {
            self.local_edits = Some(local_edits);
            self
        }

        /// Whether any chunk has arrived since the receiver started or was
        /// last reset.
        pub(crate) fn received_chunk(&self) -> bool {
            self.received_chunk
        }

        pub(crate) fn set_cap(&mut self, cap_bytes: u64) {
            self.cap_bytes = cap_bytes;
            self.reset();
        }

        /// Start over for a new job, such as a resubmission after the runner
        /// refused the first one, discarding anything already staged.
        pub(crate) fn reset(&mut self) {
            self.settle();
            self.allowed_mode.take();
            self.assembler = Some(ReturnAssembler::new(&self.paths, self.cap_bytes));
            self.stream_error = None;
            self.replay_gap = None;
            self.write_errors = vec![None; self.paths.len()];
            self.received_chunk = false;
            self.last_chunk = None;
        }

        /// Check one chunk and append its bytes to the path's staging file.
        pub(crate) fn chunk(&mut self, chunk: &ReturnChunk, record: &mut Recorder<'_>) {
            self.received_chunk = true;
            let Some(assembler) = self.assembler.as_mut() else {
                return;
            };
            // Only the same offset with the same bytes is a repeat. Anything
            // else at an earlier offset goes to the assembler, which refuses
            // it and voids the job.
            let digest: [u8; 32] = sha2::Sha256::digest(chunk.data()).into();
            if self.last_chunk == Some((chunk.path_index, chunk.offset, digest)) {
                return;
            }
            let data = match assembler.accept_chunk(chunk) {
                Ok(data) => data,
                Err(error) => {
                    // Any stream error voids every path of the job.
                    self.stream_error = Some(error.code().to_string());
                    self.assembler = None;
                    self.discard_all();
                    return;
                }
            };
            self.last_chunk = Some((chunk.path_index, chunk.offset, digest));
            // The assembler accepted the index, so it is in range.
            let index = chunk.path_index as usize;
            if self.write_errors[index].is_some() {
                return;
            }
            if let Err(reason) = self.write(index, chunk.offset, data, record) {
                self.write_errors[index] = Some(reason);
                self.discard(index);
            }
        }

        pub(crate) fn missing_records(&mut self, from_seq: u64, before_seq: u64) {
            self.replay_gap.get_or_insert((from_seq, before_seq));
            self.assembler = None;
            self.discard_all();
        }

        fn write(
            &mut self,
            index: usize,
            offset: u64,
            data: &[u8],
            record: &mut Recorder<'_>,
        ) -> Result<(), NotReturned> {
            self.stage(index, record)?;
            let staged = self.staged[index].as_mut().unwrap();
            staged
                .file
                .seek(SeekFrom::Start(offset))
                .and_then(|_| staged.file.write_all(data))
                .map_err(local)
        }

        /// Create the path's private staging file, once.
        fn stage(&mut self, index: usize, record: &mut Recorder<'_>) -> Result<(), NotReturned> {
            if self.staged[index].is_some() {
                return Ok(());
            }
            let name = OsString::from(staging_name(&self.task_id, index));
            record(&StagingRecord {
                files: vec![self.private.path().join(&name)],
                dirs: Vec::new(),
            })
            .map_err(local)?;
            let file = self.private.open_new_file(&name).map_err(local)?;
            self.staged[index] = Some(Staged { name, file });
            Ok(())
        }

        /// Verify the manifest and place every verified file. Returns one
        /// entry per requested path, in request order. `expired_replay` is
        /// the seq of the last output record when the manifest is a replay
        /// after the runner stopped keeping the job's files.
        pub(crate) fn manifest(
            &mut self,
            manifest: &ReturnManifest,
            expired_replay: Option<u64>,
            record: &mut Recorder<'_>,
        ) -> Vec<ReturnedPath> {
            if let Some((from_seq, before_seq)) = self.replay_gap {
                self.settle();
                if let Some(report) = self.expired_report(manifest) {
                    return report;
                }
                return self.all_not_returned(NotReturned::ReplayGap {
                    from_seq,
                    before_seq,
                });
            }
            let assembler = self.assembler.take();
            let verified = match (assembler, expired_replay) {
                // An expired replay sends no chunks and places nothing; any
                // chunks taken before a reconnect are discarded, so it is
                // checked by a fresh assembler under the contract's replay
                // rule rather than against bytes this receiver holds.
                (_, Some(last_output_seq)) => ReturnAssembler::new(&self.paths, self.cap_bytes)
                    .finish_expired_replay(manifest, last_output_seq)
                    .map_err(|error| error.code().to_string()),
                (None, None) => Err(self
                    .stream_error
                    .clone()
                    .unwrap_or_else(|| "stream_refused".into())),
                (Some(assembler), None) => assembler
                    .finish(manifest)
                    .map_err(|error| error.code().to_string()),
            };
            let verified = match verified {
                Ok(verified) => verified,
                Err(code) => {
                    self.settle();
                    if let Some(report) = self.expired_report(manifest) {
                        return report;
                    }
                    return self.all_not_returned(NotReturned::Unverified { code });
                }
            };
            let mut report = Vec::with_capacity(self.paths.len());
            // Verification checked the manifest's paths in request order, but
            // the verified entries carry only the outcome, not the mode flag.
            for (index, (entry, manifest_entry)) in
                verified.into_iter().zip(&manifest.files).enumerate()
            {
                let outcome = match entry.outcome {
                    ReturnManifestOutcome::Returned { size, .. } => {
                        match self.write_errors[index].take() {
                            Some(reason) => ReturnOutcome::NotReturned { reason },
                            None => {
                                match self.place(index, size, manifest_entry.executable(), record) {
                                    Ok(replaced) => ReturnOutcome::Returned {
                                        bytes: size,
                                        replaced,
                                    },
                                    Err(reason) => ReturnOutcome::NotReturned { reason },
                                }
                            }
                        }
                    }
                    ReturnManifestOutcome::Failed { cause, .. } => ReturnOutcome::NotReturned {
                        reason: NotReturned::Runner {
                            cause: String::from(cause),
                        },
                    },
                    // A future outcome shape is not proof the bytes are good.
                    _ => ReturnOutcome::NotReturned {
                        reason: NotReturned::Unverified {
                            code: "unknown_outcome".into(),
                        },
                    },
                };
                if !matches!(outcome, ReturnOutcome::Returned { .. }) {
                    self.discard(index);
                }
                report.push(self.entry(index, outcome));
            }
            self.settle();
            report
        }

        /// A refused gap cannot verify bytes, but a correctly echoed expired
        /// manifest still explains why the host has no files left. This path
        /// only reports failures; it never authorizes placing any file.
        fn expired_report(&self, manifest: &ReturnManifest) -> Option<Vec<ReturnedPath>> {
            if manifest.total_bytes != 0
                || manifest.files.len() != self.paths.len()
                || !manifest
                    .files
                    .iter()
                    .zip(&self.paths)
                    .all(|(entry, path)| entry.path == *path)
                || !manifest.files.iter().any(|entry| {
                    matches!(
                        &entry.outcome,
                        ReturnManifestOutcome::Failed {
                            cause: ReturnPathsFailureCause::Expired,
                            ..
                        }
                    )
                })
            {
                return None;
            }
            manifest
                .files
                .iter()
                .enumerate()
                .map(|(index, entry)| {
                    let ReturnManifestOutcome::Failed { cause, .. } = &entry.outcome else {
                        return None;
                    };
                    Some(self.entry(
                        index,
                        ReturnOutcome::NotReturned {
                            reason: NotReturned::Runner {
                                cause: String::from(cause.clone()),
                            },
                        },
                    ))
                })
                .collect()
        }

        /// The job ended without a manifest: nothing is placed.
        pub(crate) fn without_manifest(&mut self) -> Vec<ReturnedPath> {
            self.assembler = None;
            self.settle();
            if let Some((from_seq, before_seq)) = self.replay_gap {
                return self.all_not_returned(NotReturned::ReplayGap {
                    from_seq,
                    before_seq,
                });
            }
            self.all_not_returned(NotReturned::NoReport)
        }

        fn all_not_returned(&self, reason: NotReturned) -> Vec<ReturnedPath> {
            (0..self.paths.len())
                .map(|index| {
                    self.entry(
                        index,
                        ReturnOutcome::NotReturned {
                            reason: reason.clone(),
                        },
                    )
                })
                .collect()
        }

        fn entry(&self, index: usize, outcome: ReturnOutcome) -> ReturnedPath {
            ReturnedPath {
                path: self.paths[index].clone(),
                checkout_path: self.checkout_path(index),
                outcome,
            }
        }

        /// The requested path relative to the checkout, with `/` separators:
        /// the form the runner uses for the files it reports as changed.
        fn checkout_path(&self, index: usize) -> Option<String> {
            let checkout = self.checkout_root.as_deref()?;
            let cwd = fs::canonicalize(&self.cwd).unwrap_or_else(|_| self.cwd.clone());
            let destination =
                crate::path_identity::lexical_normalize(&cwd.join(&self.paths[index]));
            let relative = destination.strip_prefix(checkout).ok()?;
            let parts: Vec<String> = relative
                .components()
                .filter_map(|component| match component {
                    Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
                    _ => None,
                })
                .collect();
            Some(parts.join("/"))
        }

        /// Place a verified file at its destination.
        ///
        /// Every step works on open handles, never on a name a sandboxed
        /// command in the project could swap between a check and its use:
        /// - the destination's directory is opened component by component
        ///   from the project root without following any symlink;
        /// - a symlink or non-regular file already at the destination is
        ///   refused, never followed;
        /// - the mode is set through the staged file's own handle;
        /// - on the same filesystem the staged file is renamed from the
        ///   private control folder, which no sandboxed command can write,
        ///   into the destination directory: the rename replaces the
        ///   destination's directory entry, never anything it points to;
        /// - on another filesystem the bytes are copied into a recorded temp
        ///   file created exclusively in the destination directory, which is
        ///   then renamed over the destination within that directory, so the
        ///   destination is replaced in one step or not at all;
        /// - afterwards the destination must be the file written (same
        ///   device and inode), or the path is reported as not returned.
        ///
        /// Returns what happened to a local version newer than the submitted
        /// one, if the file replaced such a version.
        fn place(
            &mut self,
            index: usize,
            size: u64,
            executable: Option<bool>,
            record: &mut Recorder<'_>,
        ) -> Result<Option<ReplacedVersion>, NotReturned> {
            // A zero-byte file has no chunks, so it has no staging file yet.
            self.stage(index, record)?;
            let staged = self.staged[index].take().unwrap();
            let result = self.place_staged(index, size, executable, &staged, record);
            // Renamed away on success; otherwise removed here.
            let _ = unlink_at(self.private.as_raw_fd(), &staged.name);
            result
        }

        fn place_staged(
            &mut self,
            index: usize,
            size: u64,
            executable: Option<bool>,
            staged: &Staged,
            record: &mut Recorder<'_>,
        ) -> Result<Option<ReplacedVersion>, NotReturned> {
            let staged_stat = fstat(staged.file.as_raw_fd()).map_err(local)?;
            if staged_stat.st_size as u64 != size {
                return Err(NotReturned::LocalWrite {
                    error: format!("staged {} bytes, expected {size}", staged_stat.st_size),
                });
            }
            aft_store::sync::sync_all(&staged.file, &self.private.path().join(&staged.name))
                .map_err(local)?;
            // The private entry must still be the file the bytes were written to.
            if !stat_at(self.private.as_raw_fd(), &staged.name)
                .map_err(local)?
                .is_some_and(|entry| same_file(&entry, &staged_stat))
            {
                return Err(NotReturned::LocalWrite {
                    error: "the private staging file changed before placement".into(),
                });
            }
            let (directory, directory_path, name) = self.open_destination_dir(index, record)?;
            let existing = stat_at(directory.as_raw_fd(), &name).map_err(local)?;
            if existing
                .as_ref()
                .is_some_and(|entry| entry.st_mode & libc::S_IFMT != libc::S_IFREG)
            {
                return Err(NotReturned::NotRegular);
            }
            // Without a flag, keep an existing file's permissions or give a
            // new file the usual 0644 instead of the staging 0600.
            let legacy_mode = existing
                .as_ref()
                .map_or(0o644, |entry| u32::from(entry.st_mode) & 0o7777);
            let mode = executable.map_or(legacy_mode, |executable| {
                self.flagged_mode(
                    index,
                    executable,
                    &directory_path.join(&name),
                    legacy_mode,
                    record,
                )
            });
            let directory_stat = fstat(directory.as_raw_fd()).map_err(local)?;
            let destination = directory_path.join(&name);
            let replacing = match self.local_edits.as_ref().filter(|_| existing.is_some()) {
                Some(edits) => edits
                    .before_replace(index, &destination, &staged.file)
                    .map_err(|error| NotReturned::LocalWrite { error })?,
                None => None,
            };
            let renamed = if directory_stat.st_dev == staged_stat.st_dev {
                staged
                    .file
                    .set_permissions(fs::Permissions::from_mode(mode))
                    .map_err(local)?;
                match rename_at(
                    self.private.as_raw_fd(),
                    &staged.name,
                    directory.as_raw_fd(),
                    &name,
                ) {
                    Ok(()) => true,
                    // Separate mounts can share a device number but still reject a rename.
                    Err(error) if error.raw_os_error() == Some(libc::EXDEV) => false,
                    Err(error) => return Err(local(error)),
                }
            } else {
                false
            };
            let placed = if renamed {
                staged_stat
            } else {
                self.copy_and_publish(
                    index,
                    staged,
                    &directory,
                    &directory_path,
                    &name,
                    mode,
                    record,
                )?
            };
            match stat_at(directory.as_raw_fd(), &name).map_err(local)? {
                Some(entry) if same_file(&entry, &placed) => {
                    if let (Some(edits), Some(replacing)) = (&self.local_edits, &replacing) {
                        edits.after_replace(&destination, replacing);
                    }
                    Ok(replacing.map(|replacing| replacing.version))
                }
                _ => Err(NotReturned::LocalWrite {
                    error: "the file at this path changed while it was placed".into(),
                }),
            }
        }

        fn flagged_mode(
            &self,
            index: usize,
            executable: bool,
            destination: &Path,
            legacy_mode: u32,
            record: &mut Recorder<'_>,
        ) -> u32 {
            let mode = returned_file_mode(Some(executable), destination)
                .expect("an explicitly reported executable flag has a mode");
            // A symlink can hide a .git component in either spelling. Strip
            // execute bits there even if probing the umask failed.
            let requested = self.cwd.join(&self.paths[index]);
            let in_git = [requested.as_path(), destination]
                .into_iter()
                .any(|path| returned_file_mode(Some(true), path) == Some(0o666));
            let allowed = *self.allowed_mode.get_or_init(|| match self.probe_mode(record) {
                Ok(mode) => Some(mode),
                Err(error) => {
                    log::warn!(
                        "could not probe returned-file creation mode for {}: {error}; keeping legacy permissions",
                        self.task_id
                    );
                    None
                }
            });
            let mode = allowed.map_or(legacy_mode, |allowed| mode & allowed);
            if in_git {
                mode & !0o111
            } else {
                mode
            }
        }

        fn probe_mode(&self, record: &mut Recorder<'_>) -> io::Result<u32> {
            // chmod ignores umask. Let the kernel apply it to an empty file
            // in the private folder without changing this process's umask.
            let name = OsString::from(staging_name(&self.task_id, self.paths.len()));
            record(&StagingRecord {
                files: vec![self.private.path().join(&name)],
                dirs: Vec::new(),
            })?;
            let directory = self.private.as_raw_fd();
            let file = create_exclusive_at(directory, &name, 0o777)?;
            let mode = file
                .metadata()
                .map(|metadata| metadata.permissions().mode());
            unlink_at(directory, &name)?;
            mode
        }

        /// Copy the staged bytes to the destination on another filesystem and
        /// publish them in one step: write a recorded temp file, created
        /// exclusively through the destination directory's handle without
        /// following a symlink, set its mode and sync it through its own
        /// handle, then rename it over `name` within that directory.
        ///
        /// The temp name sits in a directory sandboxed commands can write, so
        /// one could swap it before the rename. That can at worst put a link
        /// or another file at the destination, a path the same command could
        /// already write directly; nothing outside the project is opened or
        /// changed, and the identity check after the rename then reports the
        /// path as not returned.
        #[allow(clippy::too_many_arguments)]
        fn copy_and_publish(
            &self,
            index: usize,
            staged: &Staged,
            directory: &OwnedFd,
            directory_path: &Path,
            name: &OsStr,
            mode: u32,
            record: &mut Recorder<'_>,
        ) -> Result<libc::stat, NotReturned> {
            let temp = OsString::from(staging_name(&self.task_id, index));
            // Saved before the temp file exists, so a restart can remove it.
            record(&StagingRecord {
                files: vec![directory_path.join(&temp)],
                dirs: Vec::new(),
            })
            .map_err(local)?;
            let mut out =
                create_exclusive_at(directory.as_raw_fd(), &temp, 0o600).map_err(local)?;
            let written = fstat(out.as_raw_fd()).map_err(local)?;
            let published = (|| {
                let mut source = staged.file.try_clone()?;
                source.seek(SeekFrom::Start(0))?;
                copy_staged(&mut source, &mut out)?;
                out.set_permissions(fs::Permissions::from_mode(mode))?;
                aft_store::sync::sync_all(&out, &directory_path.join(&temp))?;
                before_publish_for_test(&directory_path.join(&temp))?;
                rename_at(directory.as_raw_fd(), &temp, directory.as_raw_fd(), name)
            })();
            if let Err(error) = published {
                if !stopped_for_test(&error) {
                    // Remove only the temp file created here, never an entry
                    // put in its place.
                    if stat_at(directory.as_raw_fd(), &temp)
                        .ok()
                        .flatten()
                        .is_some_and(|entry| same_file(&entry, &written))
                    {
                        let _ = unlink_at(directory.as_raw_fd(), &temp);
                    }
                }
                return Err(local(error));
            }
            Ok(written)
        }

        /// Open the destination's directory from the project root, one
        /// component at a time and following no symlink, creating missing
        /// directories after recording them. Returns it, its path and the
        /// file name.
        fn open_destination_dir(
            &mut self,
            index: usize,
            record: &mut Recorder<'_>,
        ) -> Result<(OwnedFd, PathBuf, OsString), NotReturned> {
            let parent = resolve_parent(&self.root, &self.cwd.join(&self.paths[index]))?;
            // The parent resolved inside the project; a sandboxed command may
            // still swap a folder on the way for a symlink before it is
            // opened. The walk below opens each folder from the project root
            // without following symlinks, so that swap is refused too.
            before_destination_walk_for_test();
            let relative = parent
                .existing
                .strip_prefix(&self.root)
                .map_err(|_| NotReturned::OutsideProject)?;
            let mut directory = open_directory(&self.root).map_err(local)?;
            for component in relative.components() {
                let Component::Normal(part) = component else {
                    return Err(NotReturned::OutsideProject);
                };
                directory =
                    open_directory_at(directory.as_raw_fd(), part).map_err(not_a_directory)?;
            }
            let mut path = parent.existing.clone();
            let missing: Vec<PathBuf> = parent
                .missing
                .iter()
                .map(|part| {
                    path.push(part);
                    path.clone()
                })
                .collect();
            if !missing.is_empty() {
                record(&StagingRecord {
                    files: Vec::new(),
                    dirs: missing.clone(),
                })
                .map_err(local)?;
            }
            for (part, full) in parent.missing.iter().zip(missing) {
                match make_directory_at(directory.as_raw_fd(), part) {
                    Ok(()) => self.created_dirs.push(full),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(local(error)),
                }
                directory =
                    open_directory_at(directory.as_raw_fd(), part).map_err(not_a_directory)?;
            }
            Ok((directory, path, parent.file_name))
        }

        fn discard(&mut self, index: usize) {
            if let Some(staged) = self.staged[index].take() {
                let _ = unlink_at(self.private.as_raw_fd(), &staged.name);
            }
        }

        fn discard_all(&mut self) {
            for index in 0..self.staged.len() {
                self.discard(index);
            }
        }

        /// Discard what is still staged and remove the directories this
        /// receiver created that nothing was placed in, deepest first.
        fn settle(&mut self) {
            self.discard_all();
            for dir in self.created_dirs.drain(..).rev() {
                remove_empty_dir(&dir);
            }
        }
    }

    impl Drop for ReturnReceiver {
        fn drop(&mut self) {
            self.settle();
        }
    }

    // A fixed buffer bounds memory even when a returned file spans filesystems.
    // Keep this loop shared with the short-read test rather than relying on a
    // platform-specific copy implementation's allocation behavior.
    fn copy_staged(source: &mut impl Read, out: &mut impl Write) -> io::Result<u64> {
        let mut buffer = [0; 64 * 1024];
        let mut copied = 0;
        loop {
            let count = match source.read(&mut buffer) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                result => result?,
            };
            if count == 0 {
                return Ok(copied);
            }
            #[cfg(test)]
            COPY_READS_FOR_TEST.with(|reads| reads.set(reads.get() + 1));
            out.write_all(&buffer[..count])?;
            copied += count as u64;
        }
    }

    #[cfg(test)]
    #[test]
    fn copy_staged_large_file_uses_bounded_reads() {
        struct BoundedReader(std::io::Take<std::io::Repeat>);
        impl Read for BoundedReader {
            fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
                assert!(bytes.len() <= 64 * 1024);
                self.0.read(bytes)
            }
        }
        let size = 20 * 1024 * 1024;
        let mut source = BoundedReader(io::repeat(42).take(size));
        assert_eq!(copy_staged(&mut source, &mut io::sink()).unwrap(), size);
    }

    fn local(error: io::Error) -> NotReturned {
        NotReturned::LocalWrite {
            error: error.to_string(),
        }
    }

    /// A path component that is now a symlink or not a directory means the
    /// directory changed after it was checked to be inside the project.
    fn not_a_directory(error: io::Error) -> NotReturned {
        match error.raw_os_error() {
            Some(libc::ELOOP | libc::ENOTDIR) => NotReturned::OutsideProject,
            _ => local(error),
        }
    }

    fn same_file(a: &libc::stat, b: &libc::stat) -> bool {
        a.st_dev == b.st_dev && a.st_ino == b.st_ino
    }

    #[cfg(test)]
    thread_local! {
        static COPY_FOR_TEST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        pub(crate) static COPY_READS_FOR_TEST: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// Make the rename from private staging fail as if it crossed a mount.
    #[cfg(test)]
    pub(crate) fn with_copy_for_test<T>(run: impl FnOnce() -> T) -> T {
        COPY_FOR_TEST.with(|copy| copy.set(true));
        COPY_READS_FOR_TEST.with(|reads| reads.set(0));
        let result = run();
        COPY_FOR_TEST.with(|copy| copy.set(false));
        result
    }

    #[cfg(test)]
    type BeforePublish = Box<dyn FnMut(&Path) -> io::Result<()>>;

    #[cfg(test)]
    thread_local! {
        static BEFORE_PUBLISH: std::cell::RefCell<Option<BeforePublish>> =
            const { std::cell::RefCell::new(None) };
    }

    /// The error a test hook returns to simulate AFT stopping just before the
    /// other-filesystem rename: the temp file is left as a crash leaves it.
    #[cfg(test)]
    pub(crate) const STOPPED_FOR_TEST: &str = "AFT stopped before publishing (test)";

    /// Run `hook` with the temp file's path just before the rename that
    /// publishes it, for tests.
    #[cfg(test)]
    pub(crate) fn with_before_publish_for_test<T>(
        hook: impl FnMut(&Path) -> io::Result<()> + 'static,
        run: impl FnOnce() -> T,
    ) -> T {
        BEFORE_PUBLISH.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
        let result = run();
        BEFORE_PUBLISH.with(|slot| *slot.borrow_mut() = None);
        result
    }

    #[cfg(test)]
    thread_local! {
        static BEFORE_DESTINATION_WALK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::RefCell::new(None) };
    }

    /// Run `hook` once, after the destination's parent is resolved and
    /// before its folders are opened, for tests.
    #[cfg(test)]
    pub(crate) fn with_before_destination_walk_for_test<T>(
        hook: impl FnOnce() + 'static,
        run: impl FnOnce() -> T,
    ) -> T {
        BEFORE_DESTINATION_WALK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
        let result = run();
        BEFORE_DESTINATION_WALK.with(|slot| *slot.borrow_mut() = None);
        result
    }

    fn before_destination_walk_for_test() {
        #[cfg(test)]
        if let Some(hook) = BEFORE_DESTINATION_WALK.with(|slot| slot.borrow_mut().take()) {
            hook();
        }
    }

    fn before_publish_for_test(_temp: &Path) -> io::Result<()> {
        #[cfg(test)]
        if let Some(hook) = BEFORE_PUBLISH.with(|slot| slot.borrow_mut().take()) {
            let mut hook = hook;
            let result = hook(_temp);
            BEFORE_PUBLISH.with(|slot| *slot.borrow_mut() = Some(hook));
            return result;
        }
        Ok(())
    }

    fn stopped_for_test(_error: &io::Error) -> bool {
        #[cfg(test)]
        return _error.to_string() == STOPPED_FOR_TEST;
        #[cfg(not(test))]
        false
    }

    fn c_name(name: &OsStr) -> io::Result<CString> {
        CString::new(name.as_bytes()).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))
    }

    fn open_directory(path: &Path) -> io::Result<OwnedFd> {
        let path = c_name(path.as_os_str())?;
        // SAFETY: `path` is a NUL-terminated string that outlives the call.
        let fd = unsafe {
            libc::open(
                path.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` was just opened and is owned by nothing else.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    fn open_directory_at(parent: RawFd, name: &OsStr) -> io::Result<OwnedFd> {
        let name = c_name(name)?;
        // SAFETY: `parent` is an open directory and `name` outlives the call.
        let fd = unsafe {
            libc::openat(
                parent,
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` was just opened and is owned by nothing else.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    fn make_directory_at(parent: RawFd, name: &OsStr) -> io::Result<()> {
        let name = c_name(name)?;
        // SAFETY: `parent` is an open directory and `name` outlives the call.
        if unsafe { libc::mkdirat(parent, name.as_ptr(), 0o755) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn create_exclusive_at(
        directory: RawFd,
        name: &OsStr,
        mode: libc::c_uint,
    ) -> io::Result<fs::File> {
        let name = c_name(name)?;
        // SAFETY: `directory` is an open directory and `name` outlives the call.
        let fd = unsafe {
            libc::openat(
                directory,
                name.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                mode,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` was just opened and is owned by nothing else.
        Ok(unsafe { fs::File::from_raw_fd(fd) })
    }

    /// The entry `name` in `directory`, not following a symlink; `None` when
    /// there is no such entry.
    fn stat_at(directory: RawFd, name: &OsStr) -> io::Result<Option<libc::stat>> {
        let name = c_name(name)?;
        let mut entry = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: the pointers are valid for the call; `entry` is written by it.
        let result = unsafe {
            libc::fstatat(
                directory,
                name.as_ptr(),
                entry.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if result != 0 {
            let error = io::Error::last_os_error();
            return if error.kind() == io::ErrorKind::NotFound {
                Ok(None)
            } else {
                Err(error)
            };
        }
        // SAFETY: `fstatat` succeeded, so it initialised `entry`.
        Ok(Some(unsafe { entry.assume_init() }))
    }

    fn fstat(fd: RawFd) -> io::Result<libc::stat> {
        let mut entry = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `fd` is open and `entry` is written by the call.
        if unsafe { libc::fstat(fd, entry.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fstat` succeeded, so it initialised `entry`.
        Ok(unsafe { entry.assume_init() })
    }

    fn rename_at(from_dir: RawFd, from: &OsStr, to_dir: RawFd, to: &OsStr) -> io::Result<()> {
        #[cfg(test)]
        if from_dir != to_dir && COPY_FOR_TEST.with(std::cell::Cell::get) {
            return Err(io::Error::from_raw_os_error(libc::EXDEV));
        }
        let from = c_name(from)?;
        let to = c_name(to)?;
        // SAFETY: both directories are open and both names outlive the call.
        if unsafe { libc::renameat(from_dir, from.as_ptr(), to_dir, to.as_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn unlink_at(directory: RawFd, name: &OsStr) -> io::Result<()> {
        let name = c_name(name)?;
        // SAFETY: `directory` is open and `name` outlives the call.
        if unsafe { libc::unlinkat(directory, name.as_ptr(), 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "return_files_tests.rs"]
mod tests;
