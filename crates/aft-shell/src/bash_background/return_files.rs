//! Files a `runon` job copies back from the build server (`return_paths`).
//!
//! The runner streams each requested file in `return_chunk` records and then
//! reports every path in one `return_manifest`. [`ReturnReceiver`] stages the
//! bytes of each path in a private file inside the project and moves it to the
//! requested path only after the manifest verified its size and SHA-256
//! (checked by the contract crate's `ReturnAssembler`). A path that failed,
//! did not verify, or would resolve outside the project writes nothing and
//! leaves any file already there untouched. So does a path whose local file
//! changed since the job's copy was taken; its returned file goes beside it.
//!
//! [`ReturnedPath`] is the per-path outcome saved with the task, and
//! [`render_report`] prints it with the command's result.

use serde::{Deserialize, Serialize};

/// Most paths one bash call may ask the runner to copy back.
pub(crate) const MAX_RETURN_PATHS: usize = 64;

#[path = "return_types.rs"]
pub(crate) mod return_types;
pub(crate) use return_types::{ReplacedVersion, ReturnOutcome, ReturnedBeside, ReturnedPath};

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
    /// The meaning of [`NotReturned::stopped`]. Only read: builds between
    /// 0.75.0 and the next release saved it, but 0.75.0 can't read it.
    Stopped,
}

/// Why a returned file didn't replace the one here.
const NEWER_HERE: &str = "the local file changed after the job's copy was taken, so it was kept";
const KEPT_AFTER_DISK_FULL: &str =
    "kept your file, because the build server's disk was full and the returned one may be incomplete";
const DISK_FULL_CAUTION: &str = ", but the build server's disk was full, so it may be incomplete";
/// Why a stopped job's file didn't replace the one here.
const STOPPED: &str = "the command was stopped before it finished, so the local file was kept";

impl NotReturned {
    /// The command didn't end by itself, so its file can be half finished, and
    /// a file exists here. A saved reason with a name that an older AFT doesn't
    /// know makes it lose the whole task. This one has a name that all know.
    pub(crate) fn stopped() -> Self {
        Self::LocalWrite {
            error: STOPPED.into(),
        }
    }

    /// The local file stays, and the returned one is at `beside`. Only an AFT
    /// that doesn't know [`ReturnedPath::beside`] shows this text.
    fn kept_here(beside: &str, why: &str) -> Self {
        Self::LocalWrite {
            error: format!("{why}; the returned file is {beside}"),
        }
    }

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
            Self::Stopped => STOPPED.into(),
            Self::LocalWrite { error } if error == STOPPED => STOPPED.into(),
            Self::LocalWrite { error } => format!("could not write it here: {error}"),
            Self::NotRegular => {
                "a symlink or other non-regular file is already at this path; AFT left it unchanged"
                    .into()
            }
        }
    }
}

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
#[cfg(test)]
pub(crate) fn render_report(paths: &[ReturnedPath]) -> String {
    render_report_with_cap(paths, crate::exec_remote::return_max_bytes(), false)
}

pub(crate) fn render_report_with_cap(paths: &[ReturnedPath], cap: u64, disk_full: bool) -> String {
    let mut block = String::from("Files requested back from the server (return_paths):");
    for entry in paths {
        let path = entry.path.escape_default();
        if let Some(beside) = &entry.beside {
            let copy = beside.path.escape_default();
            if disk_full {
                block.push_str(&format!(
                    "\n  {path}: {KEPT_AFTER_DISK_FULL}. It is saved as {copy}"
                ));
            } else {
                block.push_str(&format!(
                    "\n  {path}: returned ({} byte{}) as {copy}; {NEWER_HERE}",
                    beside.bytes,
                    if beside.bytes == 1 { "" } else { "s" },
                ));
            }
            continue;
        }
        match &entry.outcome {
            ReturnOutcome::Returned { bytes, replaced } => block.push_str(&format!(
                "\n  {path}: returned ({bytes} byte{}){}{}",
                if *bytes == 1 { "" } else { "s" },
                match replaced {
                    None => "",
                    Some(ReplacedVersion::Saved) =>
                        ", replacing a newer local version; undo restores that version",
                    Some(ReplacedVersion::NotSaved) =>
                        ", replacing a newer local version that was not saved for undo",
                },
                if disk_full { DISK_FULL_CAUTION } else { "" }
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
// On Windows a command that the build server refuses never runs here instead.
#[cfg(unix)]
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
        // The build server compares these names with its own, which have
        // forward slashes. Here Windows reads both.
        #[cfg(windows)]
        let path = path.replace('\\', "/");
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
pub(crate) fn staging_name(task_id: &str, index: usize) -> String {
    format!(".aft-return-{task_id}-{index}.part")
}

/// Remove what an earlier AFT process staged for this task and did not
/// finish: each recorded staging file, then each recorded directory that is
/// still empty, deepest first. A recorded file whose name is not one of this
/// task's staging names is left alone.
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
fn remove_empty_dir(dir: &std::path::Path) {
    if std::fs::canonicalize(dir).is_ok_and(|resolved| resolved == dir) {
        // Fails, and keeps the directory, when anything is in it.
        let _ = std::fs::remove_dir(dir);
    }
}

#[cfg(unix)]
#[path = "return_files/unix.rs"]
mod placement;
#[cfg(windows)]
#[path = "return_files/windows.rs"]
mod placement;

pub(crate) use receiver::ReturnReceiver;
#[cfg(test)]
pub(crate) use receiver::{
    with_before_destination_walk_for_test, with_before_publish_for_test, with_copy_for_test,
    STOPPED_FOR_TEST,
};

mod receiver {
    use super::placement::{self, Directory};
    use super::{
        remove_empty_dir, resolve_parent, staging_name, NotReturned, ReturnOutcome, ReturnedBeside,
        ReturnedPath, StagingRecord, KEPT_AFTER_DISK_FULL, NEWER_HERE,
    };
    use crate::bash_background::persistence::PinnedDir;
    use crate::bash_background::registry::local_edits::{same_bytes, LocalEdits};
    use crate::exec_remote::types::{
        ReturnAssembler, ReturnChunk, ReturnManifest, ReturnManifestOutcome,
        ReturnPathsFailureCause,
    };
    use sha2::Digest;
    #[cfg(unix)]
    use std::cell::OnceCell;
    use std::ffi::{OsStr, OsString};
    use std::fs;
    use std::io::{self, Read, Seek, SeekFrom, Write};
    use std::path::{Component, Path, PathBuf};
    use std::sync::Arc;

    /// How many differing copies of one returned file AFT keeps beside it.
    const MAX_COPIES_BESIDE: usize = 100;

    /// Saves staging files and directories in the task record before the
    /// receiver creates them, so a restart can remove them.
    pub(crate) type Recorder<'a> = dyn FnMut(&StagingRecord) -> io::Result<()> + 'a;

    /// One path's bytes as received so far, in a file in the task's private
    /// control folder, which no sandboxed command can write.
    struct Staged {
        name: OsString,
        file: fs::File,
    }

    /// One verified file of the runner's report.
    #[derive(Clone, Copy)]
    struct Verified {
        /// Its position in `return_paths`.
        index: usize,
        size: u64,
        executable: Option<bool>,
    }

    /// A name in an open folder of the project, and what is there.
    struct Spot<'a> {
        directory: &'a Directory,
        directory_path: &'a Path,
        name: &'a OsStr,
        existing: Option<placement::Entry>,
    }

    impl<'a> Spot<'a> {
        fn look(
            directory: &'a Directory,
            directory_path: &'a Path,
            name: &'a OsStr,
        ) -> Result<Self, NotReturned> {
            let existing = placement::stat_at(directory, name).map_err(local)?;
            if existing.as_ref().is_some_and(|entry| !entry.is_regular()) {
                return Err(NotReturned::NotRegular);
            }
            Ok(Self {
                directory,
                directory_path,
                name,
                existing,
            })
        }

        fn path(&self) -> PathBuf {
            self.directory_path.join(self.name)
        }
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
        #[cfg(unix)]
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
        /// Tells which local files are newer than the job's copy.
        local_edits: Option<LocalEdits>,
        /// What the name of a file written beside a newer local one ends with.
        beside_suffix: String,
        /// Files that exist here stay as they are; only new ones are placed.
        keep_existing: bool,
        /// A potentially incomplete return can only create a new file.
        disk_full: bool,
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
                #[cfg(unix)]
                allowed_mode: OnceCell::new(),
                stream_error: None,
                replay_gap: None,
                created_dirs: Vec::new(),
                received_chunk: false,
                last_chunk: None,
                local_edits: None,
                beside_suffix: String::new(),
                keep_existing: false,
                disk_full: false,
            })
        }

        pub(crate) fn keep_local_edits(mut self, local_edits: LocalEdits) -> Self {
            self.local_edits = Some(local_edits);
            self
        }

        pub(crate) fn keep_existing_files(&mut self) {
            self.keep_existing = true;
        }

        pub(crate) fn return_after_disk_full(&mut self) {
            self.disk_full = true;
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
            #[cfg(unix)]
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
            // `ck motor run` uses the same name for the same job.
            let job = manifest.job_id.simple().to_string();
            self.beside_suffix = format!(".returned-{}", &job[job.len() - 8..]);
            let mut report = Vec::with_capacity(self.paths.len());
            // Verification checked the manifest's paths in request order, but
            // the verified entries carry only the outcome, not the mode flag.
            for (index, (entry, manifest_entry)) in
                verified.into_iter().zip(&manifest.files).enumerate()
            {
                let mut beside = None;
                let outcome = match entry.outcome {
                    ReturnManifestOutcome::Returned { size, .. } => {
                        match self.write_errors[index].take() {
                            Some(reason) => ReturnOutcome::NotReturned { reason },
                            None => {
                                let file = Verified {
                                    index,
                                    size,
                                    executable: manifest_entry.executable(),
                                };
                                match self.place(file, record) {
                                    Ok(None) => ReturnOutcome::Returned {
                                        bytes: size,
                                        replaced: None,
                                    },
                                    Ok(Some(path)) => {
                                        let reason =
                                            NotReturned::kept_here(&path, self.why_beside());
                                        beside = Some(ReturnedBeside { path, bytes: size });
                                        ReturnOutcome::NotReturned { reason }
                                    }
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
                report.push(ReturnedPath {
                    beside,
                    ..self.entry(index, outcome)
                });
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
                beside: None,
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
        /// - the staged file comes from the private control folder, which no
        ///   sandboxed command can write, and `placement::publish` puts it at
        ///   the destination in the way each system allows;
        /// - afterwards the destination must be the file `publish` reported,
        ///   or the path is reported as not returned.
        ///
        /// Returns the path of the placed file when the requested path was kept.
        fn place(
            &mut self,
            file: Verified,
            record: &mut Recorder<'_>,
        ) -> Result<Option<String>, NotReturned> {
            // A zero-byte file has no chunks, so it has no staging file yet.
            self.stage(file.index, record)?;
            let staged = self.staged[file.index].take().unwrap();
            let result = self.place_staged(file, &staged, record);
            // Renamed away on success where that is possible; otherwise removed here.
            self.remove_staged(staged);
            result
        }

        fn place_staged(
            &mut self,
            file: Verified,
            staged: &Staged,
            record: &mut Recorder<'_>,
        ) -> Result<Option<String>, NotReturned> {
            let size = file.size;
            let staged_entry = placement::stat_file(&staged.file).map_err(local)?;
            if staged_entry.len() != size {
                return Err(NotReturned::LocalWrite {
                    error: format!("staged {} bytes, expected {size}", staged_entry.len()),
                });
            }
            aft_store::sync::sync_all(&staged.file, &self.private.path().join(&staged.name))
                .map_err(local)?;
            // The private entry must still be the file the bytes were written to.
            if !placement::stat_private(&self.private, &staged.name)
                .map_err(local)?
                .is_some_and(|entry| entry.same_file(&staged_entry))
            {
                return Err(NotReturned::LocalWrite {
                    error: "the private staging file changed before placement".into(),
                });
            }
            let (directory, directory_path, name) =
                self.open_destination_dir(file.index, record)?;
            let spot = Spot::look(&directory, &directory_path, &name)?;
            if self.keep_existing && spot.existing.is_some() {
                return Err(NotReturned::stopped());
            }
            let destination = spot.path();
            let is_newer = || {
                !self.disk_full
                    && self
                        .local_edits
                        .as_ref()
                        .is_some_and(|edits| edits.is_newer(file.index, &destination))
            };
            if (self.disk_full && spot.existing.is_some()) || is_newer() {
                return self.place_beside(file, staged, &spot, record);
            }
            let only_new = self.keep_existing || self.disk_full;
            match self.publish(file, staged, &spot, &is_newer, only_new, record) {
                Ok(()) => Ok(None),
                // The look above was before the bytes were copied. A file saved
                // here during that time stays too.
                Err(error)
                    if self.keep_existing && error.kind() == io::ErrorKind::AlreadyExists =>
                {
                    Err(NotReturned::stopped())
                }
                Err(error)
                    if error.kind() == io::ErrorKind::AlreadyExists
                        && (self.disk_full || is_newer()) =>
                {
                    let spot = Spot::look(&directory, &directory_path, &name)?;
                    if self.disk_full && spot.existing.is_none() {
                        self.publish(file, staged, &spot, &is_newer, true, record)
                            .map_err(local)?;
                        Ok(None)
                    } else {
                        self.place_beside(file, staged, &spot, record)
                    }
                }
                Err(error) => Err(local(error)),
            }
        }

        fn why_beside(&self) -> &'static str {
            if self.disk_full {
                KEPT_AFTER_DISK_FULL
            } else {
                NEWER_HERE
            }
        }

        /// Write the return beside the local file unless it is already there.
        /// Returns the path of the beside copy, or `None` for the requested path.
        fn place_beside(
            &self,
            file: Verified,
            staged: &Staged,
            here: &Spot<'_>,
            record: &mut Recorder<'_>,
        ) -> Result<Option<String>, NotReturned> {
            if self.matches_existing(file, staged, here, record) {
                #[cfg(unix)]
                if !self.disk_full {
                    self.allow_execution(file, here, record).map_err(local)?;
                }
                return Ok(None);
            }
            let failed = |path: &str, reason: String| NotReturned::LocalWrite {
                error: format!("{}; writing {path} failed: {reason}", self.why_beside()),
            };
            let mut suffix = self.beside_suffix.clone();
            // The files of a job can arrive twice, and the person can have
            // edited the first copy by then. So a copy that differs stays, and
            // this one gets the next number.
            for number in 2..=MAX_COPIES_BESIDE + 1 {
                let path = format!("{}{suffix}", self.paths[file.index]);
                let mut name = here.name.to_owned();
                name.push(&suffix);
                let placed = match Spot::look(here.directory, here.directory_path, &name) {
                    Ok(beside) if beside.existing.is_none() => {
                        match self.publish(file, staged, &beside, &|| false, true, record) {
                            Ok(()) => true,
                            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => false,
                            Err(error) => return Err(failed(&path, error.to_string())),
                        }
                    }
                    Ok(beside) if self.matches_existing(file, staged, &beside, record) => {
                        #[cfg(unix)]
                        if !self.disk_full {
                            self.allow_execution(file, &beside, record)
                                .map_err(|error| failed(&path, error.to_string()))?;
                        }
                        true
                    }
                    Ok(_) | Err(NotReturned::NotRegular) => false,
                    Err(NotReturned::LocalWrite { error }) => return Err(failed(&path, error)),
                    Err(other) => return Err(failed(&path, other.describe(0))),
                };
                if placed {
                    return Ok(Some(path));
                }
                suffix = format!("{}-{number}", self.beside_suffix);
            }
            Err(failed(
                &format!("{}{}", self.paths[file.index], self.beside_suffix),
                format!("{MAX_COPIES_BESIDE} other copies are there already"),
            ))
        }

        fn matches_existing(
            &self,
            _file: Verified,
            staged: &Staged,
            spot: &Spot<'_>,
            _record: &mut Recorder<'_>,
        ) -> bool {
            let Some(seen) = &spot.existing else {
                return false;
            };
            let Ok(existing) = placement::open_existing(spot.directory, spot.name) else {
                return false;
            };
            let Ok(opened) = placement::stat_file(&existing) else {
                return false;
            };
            if !opened.is_regular() || !opened.same_file(seen) {
                return false;
            }
            #[cfg(unix)]
            if self.disk_full && opened.mode() != self.publish_mode(_file, spot, _record) {
                return false;
            }
            same_bytes(&existing, &staged.file).unwrap_or(false)
        }

        #[cfg(unix)]
        fn publish_mode(&self, file: Verified, spot: &Spot<'_>, record: &mut Recorder<'_>) -> u32 {
            // Without a flag, keep the existing permissions or use 0644.
            let legacy_mode = spot.existing.as_ref().map_or(0o644, placement::Entry::mode);
            file.executable.map_or(legacy_mode, |executable| {
                self.flagged_mode(file.index, executable, &spot.path(), legacy_mode, record)
            })
        }

        /// Put the staged file at `spot`. Fails with `AlreadyExists` when
        /// `is_newer` says just before that the local file must stay, or when
        /// `only_new` is set and a file is there.
        fn publish(
            &self,
            file: Verified,
            staged: &Staged,
            spot: &Spot<'_>,
            is_newer: &dyn Fn() -> bool,
            only_new: bool,
            record: &mut Recorder<'_>,
        ) -> io::Result<()> {
            // Windows keeps no executable flag; there the name decides.
            #[cfg(windows)]
            let _ = file.executable;
            let placed = placement::publish(
                &Publication {
                    staged: &staged.file,
                    staged_name: &staged.name,
                    #[cfg(unix)]
                    private: &self.private,
                    directory: spot.directory,
                    directory_path: spot.directory_path,
                    name: spot.name,
                    #[cfg(windows)]
                    replaces: spot.existing.is_some(),
                    only_new,
                    is_newer,
                    #[cfg(unix)]
                    mode: self.publish_mode(file, spot, record),
                },
                record,
            )?;
            match placement::stat_at(spot.directory, spot.name)? {
                Some(entry) if entry.same_file(&placed) => Ok(()),
                _ => Err(io::Error::other(
                    "the file at this path changed while it was placed",
                )),
            }
        }

        /// Make a file that needs no writing executable for everybody who may
        /// read it, when the server's file is executable.
        #[cfg(unix)]
        fn allow_execution(
            &self,
            file: Verified,
            spot: &Spot<'_>,
            record: &mut Recorder<'_>,
        ) -> io::Result<()> {
            use std::os::unix::fs::PermissionsExt;
            let (Some(existing), Some(true)) = (&spot.existing, file.executable) else {
                return Ok(());
            };
            let (path, mode) = (spot.path(), existing.mode());
            let flagged = self.flagged_mode(file.index, true, &path, mode, record);
            let wanted = mode | (flagged & 0o111 & (mode >> 2));
            if wanted == mode {
                return Ok(());
            }
            // Through a handle, so that only the file seen here is changed.
            let open = fs::File::open(path)?;
            if placement::stat_file(&open)?.same_file(existing) {
                open.set_permissions(fs::Permissions::from_mode(wanted))?;
            }
            Ok(())
        }

        #[cfg(unix)]
        fn flagged_mode(
            &self,
            index: usize,
            executable: bool,
            destination: &Path,
            legacy_mode: u32,
            record: &mut Recorder<'_>,
        ) -> u32 {
            use crate::exec_remote::types::returned_file_mode;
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

        #[cfg(unix)]
        fn probe_mode(&self, record: &mut Recorder<'_>) -> io::Result<u32> {
            use std::os::unix::fs::PermissionsExt;
            // chmod ignores umask. Let the kernel apply it to an empty file
            // in the private folder without changing this process's umask.
            let name = OsString::from(staging_name(&self.task_id, self.paths.len()));
            record(&StagingRecord {
                files: vec![self.private.path().join(&name)],
                dirs: Vec::new(),
            })?;
            let directory = self.private.as_raw_fd();
            let file = placement::create_exclusive_at(directory, &name, 0o777)?;
            let mode = file
                .metadata()
                .map(|metadata| metadata.permissions().mode());
            placement::unlink_at(directory, &name)?;
            mode
        }

        /// Open the destination's directory from the project root, one
        /// component at a time and following no symlink, creating missing
        /// directories after recording them. Returns it, its path and the
        /// file name.
        fn open_destination_dir(
            &mut self,
            index: usize,
            record: &mut Recorder<'_>,
        ) -> Result<(Directory, PathBuf, OsString), NotReturned> {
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
            let mut directory = placement::open_directory(&self.root).map_err(local)?;
            for component in relative.components() {
                let Component::Normal(part) = component else {
                    return Err(NotReturned::OutsideProject);
                };
                directory =
                    placement::open_directory_at(&directory, part).map_err(not_a_directory)?;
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
                match placement::make_directory_at(&directory, part) {
                    Ok(()) => self.created_dirs.push(full),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(local(error)),
                }
                directory =
                    placement::open_directory_at(&directory, part).map_err(not_a_directory)?;
            }
            Ok((directory, path, parent.file_name))
        }

        fn discard(&mut self, index: usize) {
            if let Some(staged) = self.staged[index].take() {
                self.remove_staged(staged);
            }
        }

        fn remove_staged(&self, staged: Staged) {
            // Windows removes a name only once its last handle is closed.
            drop(staged.file);
            let _ = self.private.remove_file(&staged.name);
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

    /// A verified file on its way to its destination.
    pub(super) struct Publication<'a> {
        pub(super) staged: &'a fs::File,
        /// Its name in the private folder. A copy beside the destination,
        /// where one is needed, gets the same name.
        pub(super) staged_name: &'a OsStr,
        #[cfg(unix)]
        pub(super) private: &'a PinnedDir,
        pub(super) directory: &'a Directory,
        pub(super) directory_path: &'a Path,
        pub(super) name: &'a OsStr,
        /// Whether a file is at the destination already.
        #[cfg(windows)]
        pub(super) replaces: bool,
        /// Fail with `AlreadyExists` instead of replacing a file that appears
        /// at the destination.
        pub(super) only_new: bool,
        /// Whether the local file must stay after all, asked at the last moment.
        pub(super) is_newer: &'a dyn Fn() -> bool,
        /// Its permissions.
        #[cfg(unix)]
        pub(super) mode: u32,
    }

    impl Publication<'_> {
        /// Fail with `AlreadyExists` when a newer local file must stay.
        pub(super) fn check_local_file(&self) -> io::Result<()> {
            if (self.is_newer)() {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            Ok(())
        }
    }

    // A fixed buffer bounds memory even when a returned file spans filesystems.
    // Keep this loop shared with the short-read test rather than relying on a
    // platform-specific copy implementation's allocation behavior.
    pub(super) fn copy_staged(source: &mut impl Read, out: &mut impl Write) -> io::Result<u64> {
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
        if placement::not_a_folder(&error) {
            NotReturned::OutsideProject
        } else {
            local(error)
        }
    }

    #[cfg(test)]
    thread_local! {
        static COPY_FOR_TEST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        pub(crate) static COPY_READS_FOR_TEST: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[cfg(all(test, unix))]
    pub(super) fn copies_for_test() -> bool {
        COPY_FOR_TEST.with(std::cell::Cell::get)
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

    pub(super) fn before_publish_for_test(_temp: &Path) -> io::Result<()> {
        #[cfg(test)]
        if let Some(hook) = BEFORE_PUBLISH.with(|slot| slot.borrow_mut().take()) {
            let mut hook = hook;
            let result = hook(_temp);
            BEFORE_PUBLISH.with(|slot| *slot.borrow_mut() = Some(hook));
            return result;
        }
        Ok(())
    }

    pub(super) fn stopped_for_test(_error: &io::Error) -> bool {
        #[cfg(test)]
        return _error.to_string() == STOPPED_FOR_TEST;
        #[cfg(not(test))]
        false
    }
}

#[cfg(test)]
#[path = "return_files/release_0_75.rs"]
pub(crate) mod release_0_75;
#[cfg(test)]
#[path = "return_files_tests.rs"]
mod tests;
