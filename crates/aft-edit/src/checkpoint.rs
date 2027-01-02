use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aft_base::clock_pass::{begin_age_pass, Pass};
use aft_base::held_entry::{EntryKind, HeldEntry};
use aft_base::office_lock::{check_office_lock, OfficeWrite};
use serde::{Deserialize, Serialize};

use crate::backup::restore_files::rollback_created_dirs;
use crate::backup::{hash_session, BackupStore, CapturedRegularFile, DiskFileVersion};

mod approval;
use crate::error::AftError;
use crate::fs_lock;
pub use approval::{CheckpointApproval, RestorePreviewFile};

use crate::backup::namespace;

pub(crate) const CHECKPOINTS_DIR: &str = "checkpoints";
/// A sibling of the `checkpoints` directory that AFT 0.75.0 scans and trims.
pub const AUTOMATIC_CHECKPOINTS_DIR: &str = "automatic-checkpoints";
pub(crate) const CHECKPOINT_DIRS: [&str; 2] = [CHECKPOINTS_DIR, AUTOMATIC_CHECKPOINTS_DIR];

const CHECKPOINT_LOCK_TIMEOUT: Duration = Duration::from_secs(30);

/// Named checkpoints are deliberately bounded per session so a busy session
/// cannot grow an unbounded durable artifact store.
pub(crate) const MAX_NAMED_CHECKPOINTS_PER_SESSION: usize = 20;

/// Checkpoints that AFT makes itself, before an undo overwrites a changed file
/// or for the rollback of an operation, have a limit of their own. Otherwise
/// they would push out the ones that an agent or a person made on purpose.
const MAX_AUTOMATIC_CHECKPOINTS_PER_SESSION: usize = 20;

pub(crate) const MAX_CHECKPOINTS_PER_SESSION: usize =
    MAX_NAMED_CHECKPOINTS_PER_SESSION + MAX_AUTOMATIC_CHECKPOINTS_PER_SESSION;

/// Who asked for a checkpoint, and what it has to hold.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CheckpointRequest {
    /// An agent or a person named it.
    Named { explicit_files: bool },
    /// AFT can roll an operation back with it.
    Automatic,
    /// An undo is about to overwrite the files. It must hold all of them.
    BeforeUndo,
}

/// Whether AFT made the checkpoint `name` to save files before an undo. AFT
/// 0.75.0 didn't record that apart from the name `external-change-<file>-<time
/// in nanoseconds>`.
pub(crate) fn is_name_of_saved_change(name: &str) -> bool {
    name.strip_prefix("external-change-")
        .and_then(|rest| rest.rsplit_once('-'))
        .is_some_and(|(_, time)| {
            time.len() >= 19 && time.bytes().all(|digit| digit.is_ascii_digit())
        })
}

/// Characters of the first file's name in an automatic checkpoint's name.
const MAX_NAMED_FILE_CHARS: usize = 100;

/// Name used when an undo or restore saves content it would otherwise lose.
pub fn external_change_checkpoint_name(paths: &[PathBuf]) -> String {
    let file = paths
        .first()
        .and_then(|path| path.file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string())
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        // The name becomes a folder name, which most file systems limit to 255
        // bytes, and the file's own name may already have that length.
        .take(MAX_NAMED_FILE_CHARS)
        .collect::<String>();
    let more = match paths.len() {
        0 | 1 => String::new(),
        count => format!("-and-{}-more", count - 1),
    };
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    format!("external-change-{file}{more}-{nanos}")
}

// Status is a bounded observation, not hydration: it reads each checkpoint's
// `meta.json` and none of its saved files. Generous session budgets keep
// normal stores numeric. A larger or ambiguous store reports null on a push,
// and a requested status then asks `list`, the authoritative, unbounded
// recovery/mutation path.
const STATUS_DIRECTORY_ENTRIES: usize = 256;
const STATUS_PUSH_MANIFEST_BYTES: usize = 1024 * 1024;
const STATUS_REQUEST_MANIFEST_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
struct StatusFileVersion {
    identity: crate::file_identity::FileIdentity,
    modified: std::time::SystemTime,
    len: u64,
    #[cfg(unix)]
    change_time: (i64, i64),
}

impl StatusFileVersion {
    fn of_path(path: &Path) -> Option<Self> {
        let (meta, identity) = crate::file_identity::metadata(path).ok()?;
        Self::from_metadata(meta, identity)
    }

    fn of_file(file: &fs::File) -> Option<Self> {
        Self::from_metadata(
            file.metadata().ok()?,
            crate::file_identity::FileIdentity::of_file(file),
        )
    }

    fn from_metadata(
        meta: fs::Metadata,
        identity: crate::file_identity::FileIdentity,
    ) -> Option<Self> {
        if !matches!(identity, crate::file_identity::FileIdentity::Known { .. }) {
            return None;
        }
        Some(Self {
            identity,
            modified: meta.modified().ok()?,
            len: meta.len(),
            #[cfg(unix)]
            change_time: {
                use std::os::unix::fs::MetadataExt;
                (meta.ctime(), meta.ctime_nsec())
            },
        })
    }
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static STATUS_MUTATION_LOCKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static STATUS_SCAN_ENTRIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static STATUS_MANIFEST_OPENS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static STATUS_BLOB_OPENS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Take this thread's opens of index files and of saved files, by status
/// counts and by loading checkpoints.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn status_file_opens_for_test() -> (usize, usize) {
    (
        STATUS_MANIFEST_OPENS.with(|count| count.replace(0)),
        STATUS_BLOB_OPENS.with(|count| count.replace(0)),
    )
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn status_read_counters_for_test() -> (usize, usize) {
    (
        STATUS_MUTATION_LOCKS.with(|count| count.replace(0)),
        STATUS_SCAN_ENTRIES.with(|count| count.replace(0)),
    )
}
/// Durable named checkpoints keep decisions long enough to survive ordinary
/// work interruptions without becoming permanent storage.
const NAMED_CHECKPOINT_RETENTION_DAYS: u64 = 14;
const NAMED_CHECKPOINT_RETENTION_SECS: u64 = NAMED_CHECKPOINT_RETENTION_DAYS * 24 * 60 * 60;
const CHECKPOINT_SCHEMA_VERSION: u32 = 1;
const IMPORTED_CHECKPOINT_SCHEMA_VERSION: u32 = 2;
#[cfg(test)]
#[path = "checkpoint_limit_tests.rs"]
mod limit_tests;
mod link_targets;
#[cfg(test)]
#[path = "agent_data/ordinary_checkpoint_format_tests.rs"]
mod ordinary_format_tests;
#[path = "agent_data/checkpoint.rs"]
mod portable;
const UNBOUND_HARNESS_SEGMENT: &str = "unbound";

type CheckpointMaintenanceKey = (PathBuf, String, Option<String>);
static CHECKPOINT_MAINTENANCE_KEYS: LazyLock<Mutex<HashSet<CheckpointMaintenanceKey>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

/// User-visible explanation when no durable checkpoints were found after hydration.
pub const CHECKPOINT_RESTART_NOTICE: &str =
    "no durable checkpoints found on disk; in-memory checkpoints do not survive restarts";
/// User-visible explanation when a checkpoint list was hydrated from disk.
pub const CHECKPOINT_HYDRATED_NOTICE: &str =
    "durable checkpoints are hydrated from disk and survive restarts";

/// Describe the durable location for a successful checkpoint.
pub fn checkpoint_durability(storage_path: &Path) -> String {
    format!(
        "durable on disk at {}; survives restarts",
        storage_path.display()
    )
}

/// Metadata about a checkpoint, returned by list/create/restore.
#[derive(Debug, Clone)]
pub struct CheckpointInfo {
    pub name: String,
    pub file_count: usize,
    pub created_at: u64,
    /// Durable checkpoint directory, when the store has a storage namespace.
    pub storage_path: Option<PathBuf>,
    /// Older checkpoint names evicted to keep the per-session retention cap,
    /// also those that an interrupted creation had left over it.
    pub evicted: Vec<String>,
    /// Paths that could not be snapshotted (e.g. deleted since last edit),
    /// paired with the OS-level error that stopped us from reading them.
    /// Empty on successful round-trips. Populated only on `create()` — the
    /// `list()` / `restore()` paths leave it empty.
    pub skipped: Vec<(PathBuf, String)>,
    /// Files the operation covered, sorted: the snapshotted paths for
    /// `create()`, the written paths for a restore. Empty for `list()`.
    pub paths: Vec<PathBuf>,
    /// Restore only: the subset of `paths` whose on-disk state already matched
    /// the checkpoint, so restoring them changed nothing.
    pub unchanged: Vec<PathBuf>,
    /// Restore only: the automatic checkpoint holding the overwritten content.
    pub pre_restore_checkpoint: Option<String>,
}

/// What [`CheckpointStore::purge_paths`] changed in one session.
#[derive(Debug, Default)]
pub struct CheckpointPurge {
    /// Checkpoints rewritten without the purged files, with how many files
    /// each lost.
    pub pruned: Vec<(String, usize)>,
    /// Checkpoints removed whole because every file in them was purged.
    pub dropped: Vec<String>,
    /// Checkpoints that may still hold purged content because rewriting or
    /// removing them failed, with the error.
    pub failures: Vec<(String, String)>,
    /// Original paths whose saved bytes were removed, even if another removal failed.
    pub paths: Vec<PathBuf>,
}

/// A stored checkpoint: a snapshot of multiple file contents and metadata.
#[derive(Debug, Clone)]
struct Checkpoint {
    imported_guards: HashMap<PathBuf, crate::agent_data::ImportedGuard>,
    link_targets: HashMap<PathBuf, PathBuf>,
    name: String,
    file_contents: HashMap<PathBuf, CheckpointFile>,
    pending_purge: Vec<DiskCheckpointFileMeta>,
    created_at: u64,
    /// Nanosecond-resolution creation ordering prevents ties from making
    /// retention nondeterministic when callers create several checkpoints in a second.
    created_order: u64,
    /// AFT made it itself, so it counts towards the limit for those.
    automatic: bool,
    /// Old automatic checkpoints still live alongside named checkpoints.
    automatic_storage: bool,
}

#[derive(Debug, Clone)]
struct CachedCheckpoint {
    metadata_bytes: Vec<u8>,
    blobs: Vec<(PathBuf, DiskFileVersion)>,
    checkpoint: Checkpoint,
}

#[derive(Debug, Clone)]
struct CheckpointFile {
    /// Fresh in-memory checkpoints retain the platform metadata so restore keeps
    /// its existing behavior. Disk hydration rebuilds from the portable mode.
    metadata: Option<fs::Metadata>,
    mode: Option<u32>,
    kind: CheckpointFileKind,
}

#[derive(Debug, Serialize, Deserialize)]
struct DiskCheckpointMeta {
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    imported_guards: HashMap<PathBuf, crate::agent_data::ImportedGuard>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    link_targets: HashMap<PathBuf, PathBuf>,
    schema_version: u32,
    session_id: String,
    name: String,
    created_at: u64,
    created_order: u64,
    #[serde(default, skip_serializing_if = "is_false")]
    automatic: bool,
    files: Vec<DiskCheckpointFileMeta>,
    /// Keep the path-to-blob mapping until unlink succeeds, including across restarts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending_purge: Vec<DiskCheckpointFileMeta>,
    /// Distinguish an emptied checkpoint that still needs removal from one created empty.
    #[serde(default, skip_serializing_if = "is_false")]
    pending_drop: bool,
}

fn is_false(value: &bool) -> bool {
    !value
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DiskCheckpointFileMeta {
    original_path: String,
    blob: String,
    kind: DiskCheckpointFileKind,
    mode: Option<u32>,
    target_is_dir: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum DiskCheckpointFileKind {
    Regular,
    Symlink,
}

#[derive(Debug, Clone)]
enum CheckpointFileKind {
    Regular {
        bytes: Arc<[u8]>,
    },
    Symlink {
        target: PathBuf,
        target_is_dir: bool,
    },
}

impl CheckpointFile {
    fn read(path: &Path) -> io::Result<Self> {
        let metadata = fs::symlink_metadata(path)?;
        let file_type = metadata.file_type();
        if file_type.is_symlink() {
            let target = fs::read_link(path)?;
            let target_is_dir = fs::metadata(path)
                .map(|target_metadata| target_metadata.is_dir())
                .unwrap_or(false);
            return Ok(Self {
                mode: checkpoint_mode(&metadata),
                metadata: Some(metadata),
                kind: CheckpointFileKind::Symlink {
                    target,
                    target_is_dir,
                },
            });
        }

        if metadata.is_file() {
            let capture = CapturedRegularFile::read(path)?.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "file changed while being captured",
                )
            })?;
            return Ok(Self::from_fresh_capture(capture));
        }

        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file or symlink",
        ))
    }

    /// Build a checkpoint from bytes captured earlier in the command.
    ///
    /// Size and modification time are checked immediately before the bytes enter
    /// the checkpoint. If either changed, the capture is refreshed from disk so
    /// rollback and undo never preserve stale pre-edit content. This constructor
    /// is only for regular files; symlinks continue through [`Self::read`].
    fn from_captured(path: &Path, capture: &mut CapturedRegularFile) -> io::Result<Self> {
        capture.refresh_if_stale(path)?;
        let metadata = capture.metadata().clone();
        Ok(Self {
            mode: checkpoint_mode(&metadata),
            metadata: Some(metadata),
            kind: CheckpointFileKind::Regular {
                bytes: capture.shared_bytes(),
            },
        })
    }

    fn from_fresh_capture(capture: CapturedRegularFile) -> Self {
        let metadata = capture.metadata().clone();
        Self {
            mode: checkpoint_mode(&metadata),
            metadata: Some(metadata),
            kind: CheckpointFileKind::Regular {
                bytes: capture.shared_bytes(),
            },
        }
    }

    fn read_optional(path: &Path) -> io::Result<Option<Self>> {
        match Self::read(path) {
            Ok(snapshot) => Ok(Some(snapshot)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Whether this on-disk state is what restoring `stored` would produce:
    /// the same kind, the same bytes or link target, and (where the platform
    /// records one) the same mode.
    fn matches(&self, stored: &CheckpointFile) -> bool {
        let same_mode = stored.mode.is_none() || self.mode == stored.mode;
        match (&self.kind, &stored.kind) {
            (
                CheckpointFileKind::Regular { bytes: current },
                CheckpointFileKind::Regular { bytes: stored },
            ) => same_mode && current == stored,
            (
                CheckpointFileKind::Symlink {
                    target: current, ..
                },
                CheckpointFileKind::Symlink { target: stored, .. },
            ) => current == stored,
            _ => false,
        }
    }

    fn from_disk(meta: &DiskCheckpointFileMeta, bytes: Vec<u8>) -> Result<Self, String> {
        let kind = match &meta.kind {
            DiskCheckpointFileKind::Regular => CheckpointFileKind::Regular {
                bytes: bytes.into(),
            },
            DiskCheckpointFileKind::Symlink => {
                let target = String::from_utf8(bytes)
                    .map(PathBuf::from)
                    .map_err(|error| format!("checkpoint symlink target is not UTF-8: {error}"))?;
                CheckpointFileKind::Symlink {
                    target,
                    target_is_dir: meta.target_is_dir,
                }
            }
        };
        Ok(Self {
            metadata: None,
            mode: meta.mode,
            kind,
        })
    }
}

#[cfg(unix)]
fn checkpoint_mode(metadata: &fs::Metadata) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    Some(metadata.permissions().mode())
}

#[cfg(not(unix))]
fn checkpoint_mode(_metadata: &fs::Metadata) -> Option<u32> {
    None
}

/// Workspace-wide, per-session checkpoint store.
///
/// Partitioned by session: two sessions sharing one bridge can both create
/// checkpoints named `snap1` without collision, and restoring from one session
/// does not leak the other's file set. The durable disk tree is authoritative;
/// in-memory entries are rehydrated under the mutation lock before each read or
/// change that depends on them.
#[derive(Debug)]
pub struct CheckpointStore {
    portable_registry: Option<Arc<dyn crate::agent_data::ProjectRegistry>>,
    /// session -> name -> checkpoint, derived from the durable disk tree.
    checkpoints: HashMap<String, HashMap<String, Checkpoint>>,
    hydrated_checkpoints: Mutex<HashMap<PathBuf, CachedCheckpoint>>,
    lock_path: PathBuf,
    lock_timeout: Duration,
    storage_dir: Option<PathBuf>,
    storage_harness: Option<String>,
    configured_harness: Option<String>,
    blob_counter: AtomicU64,
    /// Namespace selected by configure but not yet applied; see
    /// [`CheckpointNamespaceRequest`].
    namespace_request: CheckpointNamespaceRequest,
    /// `(storage_dir, harness)` whose `unbound` checkpoints still need moving
    /// into the harness directory. Set when the store leaves the unbound
    /// namespace, cleared once the move ran under the mutation lock.
    pending_unbound_migration: Option<(PathBuf, String)>,
    #[cfg(test)]
    blob_reads: AtomicU64,
}

/// The durable namespace a configure selected for a [`CheckpointStore`],
/// handed over without touching the store's own mutex.
///
/// Configure runs before the bind reply and must not wait: the store's mutex
/// can be held by a checkpoint command that is itself waiting up to
/// `CHECKPOINT_LOCK_TIMEOUT` for the cross-process checkpoint file lock.
/// Configure therefore only records the request here (a short in-memory
/// critical section), and the store applies it at the start of its next
/// operation, before it reads or writes any checkpoint. The Local history
/// switch of the storage root is handed over here for the same reason.
#[derive(Debug, Clone, Default)]
pub struct CheckpointNamespaceRequest(Arc<Mutex<Selected>>);

#[derive(Debug, Default)]
struct Selected {
    namespace: Option<(PathBuf, String)>,
    boundary: Option<Arc<crate::backup::boundary::HistoryBoundary>>,
}

impl CheckpointNamespaceRequest {
    fn selected(&self) -> std::sync::MutexGuard<'_, Selected> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn use_history_boundary(&self, boundary: Arc<crate::backup::boundary::HistoryBoundary>) {
        self.selected().boundary = Some(boundary);
    }

    /// Ask the store to use `<dir>/<harness>/checkpoints`. A later request
    /// replaces an earlier one that has not been applied yet.
    pub fn request(&self, dir: PathBuf, harness: crate::harness::Harness) {
        self.selected().namespace = Some((dir, harness.storage_segment()));
    }

    fn take(&self) -> Option<(PathBuf, String)> {
        self.selected().namespace.take()
    }
}

/// Owns a checkpoint mutation lock and removes its project scope directory after
/// the filesystem lock has released. The directory scopes only the transient
/// lockfile; durable checkpoint bytes live under the harness namespace instead.
///
/// Releasing the lock leaves the scope directory in place. Removing it on
/// release deleted the directory other acquirers were blocked on, so with two
/// or more waiters one of them failed with NotFound. Empty scope directories
/// are reaped by `sweep_empty_scope_dirs` during cleanup instead.
struct CheckpointLockGuard {
    _guard: fs_lock::LockGuard,
}

/// Where to read one session's checkpoint count, and how many checkpoints this
/// process holds in memory. See [`CheckpointStore::status_count_source`].
#[doc(hidden)]
pub struct StatusCountSource {
    session: String,
    /// Empty for a store without durable storage: memory is all there is.
    dirs: Vec<PathBuf>,
    resident: usize,
    other_sessions: usize,
}

/// Checkpoint counts for a status reply.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatusCounts {
    /// Checkpoints of the asked session, as its durable folder holds them now.
    pub session: usize,
    /// `session` plus the checkpoints other sessions hold in memory.
    pub all_sessions: usize,
}

impl StatusCountSource {
    /// The counts for a push, which runs often and may answer "unknown".
    #[doc(hidden)]
    pub fn count_for_push(&self) -> Option<StatusCounts> {
        self.count(STATUS_PUSH_MANIFEST_BYTES)
    }

    /// The counts for a status somebody asked for.
    #[doc(hidden)]
    pub fn count_for_request(&self) -> Option<StatusCounts> {
        self.count(STATUS_REQUEST_MANIFEST_BYTES)
    }

    fn count(&self, manifest_bytes: usize) -> Option<StatusCounts> {
        let session = if self.dirs.is_empty() {
            self.resident
        } else {
            count_checkpoint_manifests(&self.dirs, &self.session, manifest_bytes)?
        };
        Some(StatusCounts {
            session,
            all_sessions: self.other_sessions + session,
        })
    }
}

/// A read-only, bounded observation of one durable session folder: the number
/// of checkpoints whose `meta.json` commits them. It opens no saved file, so a
/// checkpoint whose saved files were damaged still counts; `list` and restore
/// report that damage. Recovery, migration, retention or insufficient evidence
/// makes this observation unknown rather than repairing storage.
fn count_checkpoint_manifests(
    dirs: &[PathBuf],
    session: &str,
    manifest_bytes: usize,
) -> Option<usize> {
    use std::io::Read;
    // Commit records are published by replacement, so file identity detects a
    // concurrent publication on Windows too.
    let mut evidence = Vec::new();
    let mut missing = Vec::new();
    let mut entries = Vec::new();
    for dir in dirs {
        match crate::file_identity::metadata(dir) {
            Ok((meta, identity)) => {
                evidence.push((
                    dir.clone(),
                    StatusFileVersion::from_metadata(meta, identity)?,
                ));
                entries.push(fs::read_dir(dir).ok()?);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => missing.push(dir),
            Err(_) => return None,
        }
    }
    let mut bytes_left = manifest_bytes;
    let mut named = 0;
    let mut automatic = 0;
    let mut examined = 0;
    let mut names = HashSet::new();
    for entry in entries.into_iter().flatten().take(STATUS_DIRECTORY_ENTRIES) {
        examined += 1;
        #[cfg(any(test, feature = "test-support"))]
        STATUS_SCAN_ENTRIES.with(|count| count.set(count.get() + 1));
        let entry = entry.ok()?;
        if !entry.file_type().ok()?.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(REPLACED_CHECKPOINT_SUFFIX) {
            return None;
        }
        if !is_safe_checkpoint_name(&name) {
            continue;
        }
        let checkpoint_dir = entry.path();
        evidence.push((
            checkpoint_dir.clone(),
            StatusFileVersion::of_path(&checkpoint_dir)?,
        ));
        let meta_path = checkpoint_dir.join("meta.json");
        // A directory without its commit record may be a writer in flight.
        let mut file = fs::File::open(&meta_path).ok()?;
        #[cfg(any(test, feature = "test-support"))]
        STATUS_MANIFEST_OPENS.with(|count| count.set(count.get() + 1));
        let version = StatusFileVersion::of_file(&file)?;
        let len = usize::try_from(file.metadata().ok()?.len()).ok()?;
        bytes_left = bytes_left.checked_sub(len)?;
        let mut bytes = vec![0; len];
        file.read_exact(&mut bytes).ok()?;
        if file.read(&mut [0]).ok()? != 0 {
            return None;
        }
        evidence.push((meta_path, version));
        let Ok(meta) = serde_json::from_slice::<DiskCheckpointMeta>(&bytes) else {
            // Loading a session's checkpoints skips one with corrupt JSON and
            // keeps the others, so it doesn't count here either.
            continue;
        };
        if !names.insert(name.clone())
            || !matches!(
                meta.schema_version,
                CHECKPOINT_SCHEMA_VERSION | IMPORTED_CHECKPOINT_SCHEMA_VERSION
            )
            || meta.session_id != session
            || meta.name != name
            || meta.pending_drop
            || !meta.pending_purge.is_empty()
            || current_timestamp().saturating_sub(meta.created_at)
                >= NAMED_CHECKPOINT_RETENTION_SECS
        {
            return None;
        }
        if meta.automatic || is_name_of_saved_change(&name) {
            automatic += 1;
        } else {
            named += 1;
        }
        // More of a kind than its limit allows means that a cleanup is due.
        if named > MAX_NAMED_CHECKPOINTS_PER_SESSION
            || automatic > MAX_AUTOMATIC_CHECKPOINTS_PER_SESSION
        {
            return None;
        }
    }
    // Hitting the allowance is not evidence that the iterator ended.
    if examined == STATUS_DIRECTORY_ENTRIES {
        return None;
    }
    (missing.iter().all(|dir| matches!(fs::symlink_metadata(dir), Err(error) if error.kind() == io::ErrorKind::NotFound)) && evidence
        .iter()
        .all(|(path, version)| StatusFileVersion::of_path(path) == Some(*version)))
        .then_some(named + automatic)
}

impl CheckpointStore {
    pub fn new() -> Self {
        Self::for_storage(crate::storage_path::storage_dir(None))
    }

    #[doc(hidden)]
    pub fn for_storage(storage_dir: PathBuf) -> Self {
        let project_root = std::env::current_dir().unwrap_or_else(|_| std::env::temp_dir());
        let project_key = crate::path_identity::project_scope_key(&project_root);
        let lock_path = storage_dir
            .join("checkpoints")
            .join(project_key)
            .join("checkpoint.lock");
        let mut store = Self::with_lock_path(lock_path, CHECKPOINT_LOCK_TIMEOUT);
        // Commands received before configure still need an honest durable home.
        // Configure replaces this isolated namespace with the concrete harness.
        store.storage_dir = Some(storage_dir);
        store.storage_harness = Some(UNBOUND_HARNESS_SEGMENT.to_string());
        store.configured_harness = store.storage_harness.clone();
        store
    }

    /// A store in the state `new()` leaves it before configure (durable
    /// checkpoints under `<storage>/unbound/checkpoints`), but with `<storage>`
    /// a test-owned directory instead of the process-wide cache.
    #[doc(hidden)]
    pub fn unbound_in_for_test(storage_dir: &Path) -> Self {
        let lock_path = storage_dir
            .join("checkpoints")
            .join("test-project")
            .join("checkpoint.lock");
        let mut store = Self::with_lock_path(lock_path, CHECKPOINT_LOCK_TIMEOUT);
        store.storage_dir = Some(storage_dir.to_path_buf());
        store.storage_harness = Some(UNBOUND_HARNESS_SEGMENT.to_string());
        store.configured_harness = store.storage_harness.clone();
        store
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn lock_path_for_test(&self) -> &Path {
        &self.lock_path
    }

    /// Point this store's mutation lock at a private path. Tests use this for
    /// isolation instead of mutating the process-global `AFT_CACHE_DIR` env
    /// var, which races parallel lib tests that resolve storage paths.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn set_lock_path_for_test(&mut self, lock_path: PathBuf) {
        self.storage_dir = lock_path.parent().map(Path::to_path_buf);
        self.storage_harness = Some("test".to_string());
        self.configured_harness = self.storage_harness.clone();
        self.lock_path = lock_path;
    }

    /// Select the harness-scoped durable namespace and, when leaving the
    /// unbound namespace, move checkpoints saved before configure into it.
    /// Rebinding a different namespace drops only the derived in-memory cache;
    /// disk remains authoritative. This may wait for the checkpoint file lock,
    /// so it belongs in deferred maintenance, never before a bind reply; use
    /// [`CheckpointNamespaceRequest`] there instead.
    pub fn set_storage_dir_for_harness(&mut self, dir: PathBuf, harness: crate::harness::Harness) {
        self.configure_namespace(dir, harness.storage_segment());
        // Configure may have published a namespace request after the job that
        // called this was queued; the latest request wins.
        self.apply_namespace_request();
        if self.pending_unbound_migration.is_some() {
            match self.acquire_mutation_lock(None) {
                Ok(_lock) => self.run_pending_unbound_migration_locked(),
                // Left pending: the next operation retries under its own lock.
                Err(error) => crate::slog_warn!(
                    "could not migrate unbound durable checkpoints yet: {}",
                    error
                ),
            }
        }
    }

    /// Handle through which configure selects this store's namespace without
    /// taking the store's mutex.
    pub fn namespace_request(&self) -> CheckpointNamespaceRequest {
        self.namespace_request.clone()
    }

    /// Make this store read namespace requests from `request`, the handle the
    /// `AppContext` that now owns this store gives configure.
    #[doc(hidden)]
    pub fn use_namespace_request(&mut self, request: CheckpointNamespaceRequest) {
        self.namespace_request = request;
    }

    /// Switch the in-memory target directory. No I/O and no file lock; a move
    /// of unbound checkpoints is only recorded, for
    /// `run_pending_unbound_migration_locked`.
    fn select_namespace(&mut self, dir: PathBuf, harness: String) {
        if self.storage_dir.as_ref() == Some(&dir)
            && self.storage_harness.as_deref() == Some(harness.as_str())
        {
            return;
        }
        self.storage_dir = Some(dir);
        self.storage_harness = Some(harness);
        self.checkpoints.clear();
        self.hydrated_checkpoints
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    fn apply_namespace_request(&mut self) {
        if let Some((dir, harness)) = self.namespace_request.take() {
            self.configure_namespace(dir, harness);
        }
        // A root actor serves routes from several harnesses. Configure records
        // whichever one bound last, not necessarily the route issuing this
        // checkpoint operation. Use that route's namespace for both durable
        // lookup and creation, clearing the derived cache when it changes.
        if let (Some(dir), Some(harness)) = (
            self.storage_dir.clone(),
            crate::backup::request_harness_segment().or_else(|| self.configured_harness.clone()),
        ) {
            self.select_namespace(dir, harness);
        }
    }

    fn configure_namespace(&mut self, dir: PathBuf, harness: String) {
        if self.storage_dir.as_ref() == Some(&dir)
            && self.configured_harness.as_deref() == Some(UNBOUND_HARNESS_SEGMENT)
            && harness != UNBOUND_HARNESS_SEGMENT
        {
            self.pending_unbound_migration = Some((dir.clone(), harness.clone()));
        }
        self.configured_harness = Some(harness.clone());
        self.select_namespace(dir, harness);
    }

    /// Caller holds the checkpoint mutation lock.
    fn run_pending_unbound_migration_locked(&mut self) {
        if let Some((dir, harness)) = self.pending_unbound_migration.take() {
            migrate_unbound_checkpoint_namespace(&dir, &harness);
        }
    }

    fn with_lock_path(lock_path: PathBuf, lock_timeout: Duration) -> Self {
        CheckpointStore {
            portable_registry: None,
            checkpoints: HashMap::new(),
            hydrated_checkpoints: Mutex::new(HashMap::new()),
            lock_path,
            lock_timeout,
            storage_dir: None,
            storage_harness: None,
            configured_harness: None,
            blob_counter: AtomicU64::new(0),
            namespace_request: CheckpointNamespaceRequest::default(),
            pending_unbound_migration: None,
            #[cfg(test)]
            blob_reads: AtomicU64::new(0),
        }
    }

    pub fn use_history_boundary(
        &mut self,
        boundary: Arc<crate::backup::boundary::HistoryBoundary>,
    ) {
        self.namespace_request.use_history_boundary(boundary);
    }

    pub fn release_history_cache(&mut self) {
        if self.storage_dir.is_some() {
            self.checkpoints.clear();
            self.hydrated_checkpoints
                .get_mut()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clear();
        }
    }

    pub fn history_admission(&self) -> crate::backup::boundary::HistoryAdmission {
        use crate::backup::boundary::{admission_or, HistoryAdmission};
        admission_or(|| {
            self.namespace_request
                .selected()
                .boundary
                .as_ref()
                .map_or_else(
                    || HistoryAdmission::legacy(true),
                    |boundary| boundary.admit(true),
                )
        })
    }

    fn mutation_lock_path(&self, session: Option<&str>) -> PathBuf {
        use crate::backup::namespace::AGENT_SEGMENT;
        let harness =
            crate::backup::request_harness_segment().or_else(|| self.configured_harness.clone());
        if let Some((storage, session)) = self
            .storage_dir
            .as_ref()
            .filter(|_| harness.as_deref() == Some(AGENT_SEGMENT))
            .zip(session)
        {
            return agent_checkpoint_lock_path(storage, &hash_session(session));
        }
        self.lock_path.clone()
    }

    fn acquire_mutation_lock(
        &self,
        session: Option<&str>,
    ) -> Result<CheckpointLockGuard, AftError> {
        #[cfg(any(test, feature = "test-support"))]
        STATUS_MUTATION_LOCKS.with(|count| count.set(count.get() + 1));
        let lock_path = self.mutation_lock_path(session);
        let scope_dir = lock_path.parent();
        let deadline = Instant::now() + self.lock_timeout;
        let acquire_result = loop {
            if let Some(parent) = scope_dir {
                crate::backup::create_private_dir_all(parent).map_err(|error| {
                    AftError::IoError {
                        path: parent.display().to_string(),
                        message: format!("failed to create checkpoint lock directory: {error}"),
                    }
                })?;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            match fs_lock::try_acquire(&lock_path, remaining) {
                // The cleanup sweep may remove an empty scope directory between
                // our create_dir_all and the lock-file creation. Recreate it and
                // keep trying until the caller's deadline, however many times it
                // happens, instead of failing the waiter.
                Err(fs_lock::AcquireError::Io(error))
                    if error.kind() == io::ErrorKind::NotFound && Instant::now() < deadline =>
                {
                    continue;
                }
                result => break result,
            }
        };
        let guard = acquire_result.map_err(|error| match error {
            fs_lock::AcquireError::Timeout => AftError::IoError {
                path: lock_path.display().to_string(),
                message: "timed out acquiring checkpoint mutation lock".to_string(),
            },
            fs_lock::AcquireError::Io(error) => AftError::IoError {
                path: lock_path.display().to_string(),
                message: format!("failed to acquire checkpoint mutation lock: {error}"),
            },
        })?;

        Ok(CheckpointLockGuard { _guard: guard })
    }

    /// Create a checkpoint by reading the given files, scoped to `session`.
    ///
    /// If `files` is empty, snapshots all tracked files for **that session**
    /// from the BackupStore (other sessions' tracked files are not visible).
    /// Overwrites any existing checkpoint with the same name in this session.
    /// Incomplete tracked-file discovery fails before replacing that checkpoint.
    ///
    /// Unreadable paths (e.g. deleted since their last edit) are skipped with
    /// a warning instead of failing the whole checkpoint. The paths and their
    /// errors are returned via `CheckpointInfo::skipped` so callers can
    /// surface them. A checkpoint is only rejected outright when *every*
    /// requested path fails — that case still returns a `FileNotFound`
    /// error so callers can distinguish "partial success" from "nothing
    /// snapshotted at all".
    pub fn create(
        &mut self,
        session: &str,
        name: &str,
        files: Vec<PathBuf>,
        backup_store: &BackupStore,
    ) -> Result<CheckpointInfo, AftError> {
        let request = CheckpointRequest::Named {
            explicit_files: !files.is_empty(),
        };
        self.create_impl(
            session,
            name,
            files,
            Some(backup_store),
            None,
            request,
            HashMap::new(),
        )
    }

    /// Checkpoint exactly `files`, with no fallback to the backup store's
    /// tracked files.
    pub fn create_for_files(
        &mut self,
        session: &str,
        name: &str,
        files: Vec<PathBuf>,
    ) -> Result<CheckpointInfo, AftError> {
        self.create_for_files_with_link_targets(session, name, files, HashMap::new())
    }

    /// Save exactly `files` before an undo overwrites them, while the backup
    /// store is already borrowed for the restore. If one of them can't be read,
    /// nothing is saved and no other checkpoint goes. The result then names it
    /// in `skipped`, and the undo must not go on.
    pub fn create_before_undo(
        &mut self,
        session: &str,
        name: &str,
        files: Vec<PathBuf>,
    ) -> Result<CheckpointInfo, AftError> {
        let request = CheckpointRequest::BeforeUndo;
        self.create_impl(session, name, files, None, None, request, HashMap::new())
    }

    /// Snapshot a previously authorized tracked set without reacquiring the
    /// backup store. An all-unreadable tracked set still makes an empty checkpoint.
    #[doc(hidden)]
    pub fn create_for_tracked_files(
        &mut self,
        session: &str,
        name: &str,
        files: Vec<PathBuf>,
    ) -> Result<CheckpointInfo, AftError> {
        let request = CheckpointRequest::Named {
            explicit_files: false,
        };
        self.create_impl(session, name, files, None, None, request, HashMap::new())
    }

    /// Save files that AFT already read, for the rollback of an operation.
    #[doc(hidden)]
    pub fn create_from_captures(
        &mut self,
        session: &str,
        name: &str,
        files: Vec<PathBuf>,
        backup_store: &BackupStore,
        captures: &mut HashMap<PathBuf, CapturedRegularFile>,
    ) -> Result<CheckpointInfo, AftError> {
        self.create_impl(
            session,
            name,
            files,
            Some(backup_store),
            Some(captures),
            CheckpointRequest::Automatic,
            HashMap::new(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn create_impl(
        &mut self,
        session: &str,
        name: &str,
        files: Vec<PathBuf>,
        backup_store: Option<&BackupStore>,
        mut captures: Option<&mut HashMap<PathBuf, CapturedRegularFile>>,
        request: CheckpointRequest,
        link_targets: HashMap<PathBuf, PathBuf>,
    ) -> Result<CheckpointInfo, AftError> {
        let explicit_request = match request {
            CheckpointRequest::Named { explicit_files } => explicit_files,
            CheckpointRequest::Automatic | CheckpointRequest::BeforeUndo => !files.is_empty(),
        };
        let require = |admission: crate::backup::boundary::HistoryAdmission| match request {
            CheckpointRequest::Named {
                explicit_files: true,
            } => admission.require_named(),
            _ => admission.require_generation().map(|_| ()),
        };
        require(self.history_admission())?;
        if let Some(backup_store) = backup_store {
            require(backup_store.history_admission())?;
        }
        let file_list = match backup_store {
            Some(backup_store) if files.is_empty() => backup_store.try_tracked_files(session)?,
            _ => files,
        };
        let native_session = session;
        let session = &*namespace::request_session(native_session)?;
        let _mutation_lock = self.acquire_mutation_lock(Some(session))?;
        validate_checkpoint_name(name)?;
        self.run_process_maintenance_once_locked(session)?;
        let mut evicted = self.hydrate_session_locked(session)?;
        let mut file_contents = HashMap::new();
        let mut skipped: Vec<(PathBuf, String)> = Vec::new();
        for path in &file_list {
            let seeded = captures
                .as_deref_mut()
                .and_then(|captures| captures.get_mut(path))
                .map(|capture| CheckpointFile::from_captured(path, capture));
            let snapshot = match seeded {
                Some(Err(error)) if error.kind() == io::ErrorKind::InvalidInput => {
                    if let Some(captures) = captures.as_deref_mut() {
                        captures.remove(path);
                    }
                    CheckpointFile::read(path)
                }
                Some(result) => result,
                None => CheckpointFile::read(path),
            };
            match snapshot {
                Ok(snapshot) => {
                    file_contents.insert(path.clone(), snapshot);
                    crate::tool_progress::report();
                }
                Err(e) => {
                    crate::slog_warn!(
                        "checkpoint {}: skipping unreadable file {}: {}",
                        name,
                        path.display(),
                        e
                    );
                    skipped.push((path.clone(), e.to_string()));
                }
            }
        }

        // A caller that named files and got none of them has no checkpoint at
        // all; report that as an error rather than an empty success. Every
        // named path either lands in the checkpoint or in `skipped`, so the
        // first skip carries the reason. For empty `files` (tracked-file
        // fallback) with no readable files, the empty checkpoint is a
        // legitimate "nothing to snapshot" outcome and we keep it.
        if explicit_request && file_contents.is_empty() {
            let path = match skipped.first() {
                Some((path, err)) => format!("{}: {}", path.display(), err),
                None => "none of the requested files could be checkpointed".to_string(),
            };
            return Err(AftError::FileNotFound { path });
        }

        if request == CheckpointRequest::BeforeUndo && !skipped.is_empty() {
            return Ok(CheckpointInfo {
                name: name.to_string(),
                file_count: 0,
                created_at: current_timestamp(),
                storage_path: None,
                evicted,
                skipped,
                paths: Vec::new(),
                unchanged: Vec::new(),
                pre_restore_checkpoint: None,
            });
        }
        let mut info = self.publish_checkpoint_locked(
            session,
            name,
            file_contents,
            link_targets,
            !matches!(request, CheckpointRequest::Named { .. }),
            None,
        )?;
        evicted.append(&mut info.evicted);
        info.evicted = evicted;
        info.skipped = skipped;
        if info.skipped.is_empty() {
            crate::slog_info!("checkpoint created: {} ({} files)", name, info.file_count);
        } else {
            crate::slog_info!(
                "checkpoint created: {} ({} files, {} skipped)",
                name,
                info.file_count,
                info.skipped.len()
            );
        }
        Ok(info)
    }

    fn publish_checkpoint_locked(
        &mut self,
        session: &str,
        name: &str,
        file_contents: HashMap<PathBuf, CheckpointFile>,
        mut link_targets: HashMap<PathBuf, PathBuf>,
        automatic: bool,
        keep: Option<&str>,
    ) -> Result<CheckpointInfo, AftError> {
        let created_at = current_timestamp();
        let mut created_order = current_timestamp_nanos();
        if let Some(highest) = self
            .checkpoints
            .get(session)
            .into_iter()
            .flat_map(|held| held.values())
            .map(|checkpoint| checkpoint.created_order)
            .max()
        {
            let next = highest.checked_add(1).ok_or_else(|| AftError::IoError {
                path: name.to_owned(),
                message: "checkpoint order is exhausted".to_owned(),
            })?;
            created_order = created_order.max(next);
        }
        let file_count = file_contents.len();
        let mut captured_paths = file_contents.keys().cloned().collect::<Vec<_>>();
        captured_paths.sort();
        link_targets
            .retain(|link, target| Checkpoint::holds_link_and_target(&file_contents, link, target));
        let checkpoint = Checkpoint {
            pending_purge: Vec::new(),
            imported_guards: HashMap::new(),
            link_targets,
            name: name.to_string(),
            file_contents,
            created_at,
            created_order,
            automatic,
            automatic_storage: automatic,
        };
        let storage_path = self.checkpoint_storage_path(session, &checkpoint);

        self.persist_checkpoint_locked(session, &checkpoint)?;
        if let Some(old) = self
            .checkpoints
            .get(session)
            .and_then(|held| held.get(name))
        {
            if old.automatic_storage != checkpoint.automatic_storage {
                self.remove_checkpoint_from_disk_locked(session, name)?;
            }
        }
        self.checkpoints
            .entry(session.to_string())
            .or_default()
            .insert(name.to_string(), checkpoint);

        let evicted = self.evict_excess_checkpoints_locked(session, keep)?;

        Ok(CheckpointInfo {
            name: name.to_string(),
            file_count,
            created_at,
            storage_path,
            evicted,
            skipped: Vec::new(),
            paths: captured_paths,
            unchanged: Vec::new(),
            pre_restore_checkpoint: None,
        })
    }

    /// Restore a checkpoint by overwriting files with stored content.
    pub fn restore(&mut self, session: &str, name: &str) -> Result<CheckpointInfo, AftError> {
        self.history_admission().require_named()?;
        let session = &*crate::backup::namespace::request_session(session)?;
        let _mutation_lock = self.acquire_mutation_lock(Some(session))?;
        self.run_process_maintenance_once_locked(session)?;
        self.hydrate_session_locked(session)?;
        let checkpoint = self.get(session, name)?;
        let mut paths = checkpoint.file_contents.keys().cloned().collect::<Vec<_>>();
        paths.sort();

        self.restore_loaded(session, name, paths, None)
    }

    /// Restore a checkpoint using a caller-validated path list.
    pub fn restore_validated(
        &mut self,
        session: &str,
        name: &str,
        validated_paths: &[PathBuf],
    ) -> Result<CheckpointInfo, AftError> {
        self.restore_validated_impl(session, name, validated_paths, None)
            .map(|result| result.expect("restore without approval cannot go stale"))
    }

    fn restore_validated_impl(
        &mut self,
        session: &str,
        name: &str,
        validated_paths: &[PathBuf],
        expected: Option<(&CheckpointApproval, &dyn Fn() -> Result<(), AftError>)>,
    ) -> Result<Option<CheckpointInfo>, AftError> {
        self.history_admission().require_named()?;
        let session = &*crate::backup::namespace::request_session(session)?;
        let _mutation_lock = self.acquire_mutation_lock(Some(session))?;
        self.run_process_maintenance_once_locked(session)?;
        self.hydrate_session_locked(session)?;
        let checkpoint = match self.get(session, name) {
            Err(AftError::CheckpointNotFound { .. }) if expected.is_some() => return Ok(None),
            other => other?,
        };
        if expected.is_some_and(|(expected, _)| &CheckpointApproval::of(checkpoint) != expected) {
            return Ok(None);
        }

        for path in validated_paths {
            checkpoint
                .file_contents
                .get(path)
                .ok_or_else(|| AftError::FileNotFound {
                    path: path.display().to_string(),
                })?;
        }
        if !checkpoint.imported_guards.is_empty()
            && validated_paths.len() != checkpoint.file_contents.len()
        {
            return Err(AftError::IoError {
                path: name.to_string(),
                message: "imported checkpoint must restore as a complete group".into(),
            });
        }
        self.restore_loaded(
            session,
            name,
            validated_paths.to_vec(),
            expected.map(|(_, check)| check),
        )
        .map(Some)
    }

    fn restore_loaded(
        &mut self,
        session: &str,
        name: &str,
        paths: Vec<PathBuf>,
        still_current: Option<&dyn Fn() -> Result<(), AftError>>,
    ) -> Result<CheckpointInfo, AftError> {
        let storage_path = self.durable_checkpoint_dir(session, name);
        let checkpoint = self.get(session, name)?.clone();
        for (path, guard) in &checkpoint.imported_guards {
            guard.check(path, self.portable_registry.as_deref())?;
        }
        let mut pre_restore_checkpoint = None;
        let unchanged = restore_paths_atomically(&checkpoint, &paths, |preimages| {
            if let Some(check) = still_current {
                check()?;
            }
            if checkpoint.imported_guards.is_empty() {
                pre_restore_checkpoint =
                    self.save_before_restore_locked(session, name, &paths, preimages)?;
                // Publishing to disk takes time. Refuse rather than write over
                // content that wasn't in the snapshots we just saved.
                for (path, before) in preimages {
                    let current = read_pre_restore_file(path)?;
                    let matches = match (current.as_ref(), before.as_ref()) {
                        (None, None) => true,
                        (Some(current), Some(before)) => current.matches(before),
                        _ => false,
                    };
                    if !matches {
                        return Err(AftError::FileChangedSinceRead {
                            path: path.display().to_string(),
                        });
                    }
                }
            }
            Ok(())
        })?;
        crate::slog_info!("checkpoint restored: {}", name);

        Ok(CheckpointInfo {
            name: checkpoint.name.clone(),
            file_count: checkpoint.file_contents.len(),
            created_at: checkpoint.created_at,
            storage_path,
            evicted: Vec::new(),
            skipped: Vec::new(),
            paths,
            unchanged,
            pre_restore_checkpoint,
        })
    }

    fn save_before_restore_locked(
        &mut self,
        session: &str,
        source: &str,
        paths: &[PathBuf],
        preimages: &HashMap<PathBuf, Option<CheckpointFile>>,
    ) -> Result<Option<String>, AftError> {
        // Named checkpoints accept files that undo would not snapshot.
        // Reuse the preimages already read for rollback without applying undo's policy.
        let mut files = HashMap::new();
        let mut saved_paths = Vec::new();
        for path in paths {
            let Some(Some(file)) = preimages.get(path) else {
                // There is nothing to preserve if the path didn't exist or already matched.
                continue;
            };
            files.insert(path.clone(), file.clone());
            saved_paths.push(path.clone());
        }
        if saved_paths.is_empty() {
            return Ok(None);
        }

        let name = external_change_checkpoint_name(&saved_paths);
        if self.checkpoints[session].contains_key(&name) {
            return Err(AftError::IoError {
                path: name,
                message: "restore refused: the automatic checkpoint name is already in use; retry"
                    .to_string(),
            });
        }
        self.publish_checkpoint_locked(session, &name, files, HashMap::new(), true, Some(source))?;
        tracing::info!(name = %name, files = saved_paths.len(), "saved the files' newer content before restoring a checkpoint");
        Ok(Some(name))
    }

    /// Return the file paths stored for a checkpoint.
    pub fn file_paths(&mut self, session: &str, name: &str) -> Result<Vec<PathBuf>, AftError> {
        self.history_admission().require_named()?;
        let session = &*crate::backup::namespace::request_session(session)?;
        let _mutation_lock = self.acquire_mutation_lock(Some(session))?;
        self.hydrate_for_read(session)?;
        let checkpoint = self.get(session, name)?;
        Ok(checkpoint.file_contents.keys().cloned().collect())
    }

    /// Return absolute file paths stored for a checkpoint without restoring it.
    pub fn absolute_file_paths(
        &mut self,
        session: &str,
        name: &str,
    ) -> Result<Vec<PathBuf>, AftError> {
        let mut paths: Vec<PathBuf> = self
            .file_paths(session, name)?
            .into_iter()
            .map(absolute_checkpoint_path)
            .collect();
        paths.sort();
        Ok(paths)
    }

    /// Every file this session's checkpoints hold, as `(checkpoint name,
    /// absolute path)` pairs sorted by name then path, without changing any
    /// checkpoint. Purge selects from it, so it also answers while local
    /// history is off: turning it off keeps the earlier copies.
    pub fn session_file_paths(
        &mut self,
        session: &str,
    ) -> Result<Vec<(String, PathBuf)>, AftError> {
        let session = &*crate::backup::namespace::request_session(session)?;
        let _mutation_lock = self.acquire_mutation_lock(Some(session))?;
        self.hydrate_for_read(session)?;
        let mut paths = self
            .checkpoints
            .get(session)
            .map(|checkpoints| {
                checkpoints
                    .values()
                    .flat_map(|checkpoint| {
                        checkpoint
                            .file_contents
                            .keys()
                            .map(|path| {
                                (
                                    checkpoint.name.clone(),
                                    absolute_checkpoint_path(path.clone()),
                                )
                            })
                            .chain(checkpoint.pending_purge.iter().map(|file| {
                                (
                                    checkpoint.name.clone(),
                                    absolute_checkpoint_path(PathBuf::from(&file.original_path)),
                                )
                            }))
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        paths.sort();
        paths.dedup();
        Ok(paths)
    }

    /// Delete a checkpoint from a session. Returns true when a checkpoint was removed.
    pub fn delete(&mut self, session: &str, name: &str) -> bool {
        if self.history_admission().require_named().is_err() {
            return false;
        }
        match self.delete_from_history(session, name) {
            Ok(removed) => removed,
            Err(error) => {
                crate::slog_warn!("checkpoint delete failed for {name}: {error}");
                false
            }
        }
    }

    fn delete_from_history(&mut self, session: &str, name: &str) -> Result<bool, AftError> {
        let session = &*namespace::request_session(session)?;
        let _mutation_lock = self.acquire_mutation_lock(Some(session))?;
        self.run_process_maintenance_once_locked(session)?;
        self.hydrate_session_locked(session)?;
        if self
            .checkpoints
            .get(session)
            .is_none_or(|checkpoints| !checkpoints.contains_key(name))
        {
            return Ok(false);
        }
        self.remove_checkpoint_from_disk_locked(session, name)?;
        let Some(session_checkpoints) = self.checkpoints.get_mut(session) else {
            return Ok(false);
        };
        let removed = session_checkpoints.remove(name).is_some();
        if session_checkpoints.is_empty() {
            self.checkpoints.remove(session);
        }
        Ok(removed)
    }

    /// Permanently remove every file `matches` selects from this session's
    /// checkpoints, on disk and in memory. `matches` receives each stored path
    /// made absolute and normalized.
    ///
    /// A checkpoint that keeps other files is rewritten without the selected
    /// ones, and their blobs are deleted. A checkpoint left with no files is
    /// dropped. A failed rewrite keeps the checkpoint recoverable and reports
    /// an incomplete purge rather than deleting unrelated saved files. Other
    /// sessions' checkpoints are never read.
    pub fn purge_paths(
        &mut self,
        session: &str,
        matches: &dyn Fn(&Path) -> bool,
    ) -> Result<CheckpointPurge, AftError> {
        let session = &*crate::backup::namespace::request_session(session)?;
        let _mutation_lock = self.acquire_mutation_lock(Some(session))?;
        self.run_process_maintenance_once_locked(session)?;
        self.hydrate_session_locked(session)?;
        let mut names = self
            .checkpoints
            .get(session)
            .map(|checkpoints| checkpoints.keys().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        names.sort();

        let mut report = CheckpointPurge::default();
        for name in names {
            let Some(mut checkpoint) = self
                .checkpoints
                .get_mut(session)
                .and_then(|checkpoints| checkpoints.remove(&name))
            else {
                continue;
            };
            if let Some(dir) = self.checkpoint_storage_path(session, &checkpoint) {
                let file_count_before = checkpoint.file_contents.len();
                let had_pending_purge = !checkpoint.pending_purge.is_empty();
                let (paths, failures, pending_drop) =
                    self.purge_durable_checkpoint_locked(&dir, &mut checkpoint, matches);
                crate::tool_progress::report();
                let removed_checkpoint_entry = checkpoint.file_contents.len() < file_count_before;
                let finished_pending_purge =
                    had_pending_purge && checkpoint.pending_purge.is_empty();
                if !paths.is_empty() {
                    report.pruned.push((name.clone(), paths.len()));
                    report.paths.extend(paths);
                }
                report
                    .failures
                    .extend(failures.into_iter().map(|error| (name.clone(), error)));
                if checkpoint.file_contents.is_empty()
                    && checkpoint.pending_purge.is_empty()
                    && (pending_drop || removed_checkpoint_entry || finished_pending_purge)
                {
                    match self.remove_checkpoint_dir(&dir) {
                        Ok(()) => {
                            report.pruned.retain(|(pruned, _)| pruned != &name);
                            report.dropped.push(name);
                            continue;
                        }
                        Err(error) => report.failures.push((name.clone(), error.to_string())),
                    }
                }
                self.checkpoints
                    .entry(session.to_string())
                    .or_default()
                    .insert(name, checkpoint);
                continue;
            }
            let before = checkpoint.file_contents.len();
            checkpoint.file_contents.retain(|path, _| {
                let absolute = absolute_checkpoint_path(path.clone());
                crate::tool_progress::report();
                if matches(&absolute) {
                    report.paths.push(absolute);
                    false
                } else {
                    true
                }
            });
            let removed = before - checkpoint.file_contents.len();
            if removed == 0 {
                self.checkpoints
                    .entry(session.to_string())
                    .or_default()
                    .insert(name, checkpoint);
                continue;
            }

            if checkpoint.file_contents.is_empty() {
                report.dropped.push(name);
            } else {
                checkpoint.link_targets.retain(|link, target| {
                    Checkpoint::holds_link_and_target(&checkpoint.file_contents, link, target)
                });
                self.checkpoints
                    .entry(session.to_string())
                    .or_default()
                    .insert(name.clone(), checkpoint);
                report.pruned.push((name, removed));
            }
        }
        if self.checkpoints.get(session).is_some_and(HashMap::is_empty) {
            self.checkpoints.remove(session);
        }
        report.paths.sort();
        report.paths.dedup();
        Ok(report)
    }

    fn purge_durable_checkpoint_locked(
        &self,
        dir: &Path,
        checkpoint: &mut Checkpoint,
        matches: &dyn Fn(&Path) -> bool,
    ) -> (Vec<PathBuf>, Vec<String>, bool) {
        let meta_path = dir.join("meta.json");
        let io_error = |error: io::Error| format!("{}: {error}", meta_path.display());
        let mut meta = match fs::read(&meta_path).and_then(|bytes| {
            serde_json::from_slice::<DiskCheckpointMeta>(&bytes).map_err(io::Error::other)
        }) {
            Ok(meta) => meta,
            Err(error) => return (Vec::new(), vec![io_error(error)], false),
        };
        let mut retained = Vec::new();
        let before = meta.files.len();
        for file in std::mem::take(&mut meta.files) {
            if matches(&absolute_checkpoint_path(PathBuf::from(
                &file.original_path,
            ))) {
                meta.pending_purge.push(file);
            } else {
                retained.push(file);
            }
            crate::tool_progress::report();
        }
        let changed = retained.len() != before;
        meta.files = retained;
        // Publish deletion intent before unlinking. Surviving blobs are never
        // rewritten, so a failed metadata save cannot corrupt the old snapshot.
        if changed {
            meta.pending_drop = meta.files.is_empty();
            let retained_paths: HashSet<_> = meta
                .files
                .iter()
                .map(|file| Path::new(&file.original_path))
                .collect();
            meta.link_targets.retain(|link, target| {
                retained_paths.contains(link.as_path()) && retained_paths.contains(target.as_path())
            });
            if let Err(error) = save_checkpoint_meta(&dir, &meta) {
                return (Vec::new(), vec![io_error(error)], false);
            }
        }
        checkpoint.link_targets.clone_from(&meta.link_targets);
        checkpoint.pending_purge = meta.pending_purge.clone();
        let mut failures = Vec::new();
        let mut removed = Vec::new();
        let pending_before = meta.pending_purge.len();
        meta.pending_purge.retain(|file| {
            if !matches(&absolute_checkpoint_path(PathBuf::from(
                &file.original_path,
            ))) {
                return true;
            }
            let blob = dir.join(&file.blob);
            let existed = blob.exists();
            match remove_checkpoint_blob(&blob) {
                Ok(()) => {
                    crate::tool_progress::report();
                    if existed {
                        removed.push(absolute_checkpoint_path(PathBuf::from(&file.original_path)));
                    }
                    false
                }
                Err(error) => {
                    failures.push(format!(
                        "copy of {} remains at {}: {error}",
                        file.original_path,
                        blob.display()
                    ));
                    true
                }
            }
        });
        checkpoint.file_contents.retain(|path, _| {
            !matches(&absolute_checkpoint_path(path.clone()))
                || meta
                    .pending_purge
                    .iter()
                    .any(|file| Path::new(&file.original_path) == path)
        });
        // On a failed cleanup save the durable intent remains. Hydration restores
        // pending copies only while their blobs still exist; retry tolerates absence.
        if pending_before != meta.pending_purge.len() {
            if let Err(error) = save_checkpoint_meta(&dir, &meta) {
                failures.push(io_error(error));
            } else {
                checkpoint.pending_purge = meta.pending_purge.clone();
            }
        }
        let referenced = meta
            .files
            .iter()
            .chain(&meta.pending_purge)
            .cloned()
            .collect::<Vec<_>>();
        if let Err(error) = prune_unreferenced_checkpoint_blobs(&dir, &referenced) {
            failures.push(format!(
                "failed to remove leftover blobs in {}: {error}",
                dir.display()
            ));
        }
        (
            removed,
            failures,
            meta.pending_drop && meta.files.is_empty(),
        )
    }

    /// List all checkpoints for this session with metadata, hydrating from the
    /// authoritative durable tree before returning.
    pub fn list(&mut self, session: &str) -> Result<Vec<CheckpointInfo>, AftError> {
        self.history_admission().require_named()?;
        let newest_first =
            namespace::request_harness_segment().as_deref() == Some(namespace::AGENT_SEGMENT);
        let session = &*crate::backup::namespace::request_session(session)?;
        let _mutation_lock = self.acquire_mutation_lock(Some(session))?;
        self.hydrate_for_read(session)?;
        let mut list = self
            .checkpoints
            .get(session)
            .map(|checkpoints| {
                checkpoints
                    .values()
                    .map(|checkpoint| CheckpointInfo {
                        name: checkpoint.name.clone(),
                        file_count: checkpoint.file_contents.len(),
                        created_at: checkpoint.created_at,
                        storage_path: self.durable_checkpoint_dir(session, &checkpoint.name),
                        evicted: Vec::new(),
                        skipped: Vec::new(),
                        paths: Vec::new(),
                        unchanged: Vec::new(),
                        pre_restore_checkpoint: None,
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if newest_first {
            list.sort_by_key(|info| {
                std::cmp::Reverse(self.checkpoints[session][&info.name].created_order)
            });
        } else {
            list.sort_by(|left, right| left.name.cmp(&right.name));
        }
        Ok(list)
    }

    /// Total checkpoint count across all sessions already hydrated in this process.
    pub fn total_count(&self) -> usize {
        self.checkpoints
            .values()
            .map(|checkpoints| checkpoints.len())
            .sum()
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn resident_session_count(&self, session: &str) -> usize {
        self.checkpoints.get(session).map_or(0, HashMap::len)
    }

    /// What a status push needs to count `session`'s checkpoints, copied out
    /// so the caller can drop this store's mutex before any file is read.
    /// `None` while the durable folder this session belongs to is not settled.
    #[doc(hidden)]
    pub fn status_count_source(&self, session: &str) -> Option<StatusCountSource> {
        self.history_admission().require_named().ok()?;
        if self.namespace_request.0.lock().ok()?.namespace.is_some()
            || self.pending_unbound_migration.is_some()
            || crate::backup::request_harness_segment()
                .is_some_and(|harness| self.storage_harness.as_ref() != Some(&harness))
        {
            return None;
        }
        let resident = self.checkpoints.get(session).map_or(0, HashMap::len);
        Some(StatusCountSource {
            session: session.to_string(),
            dirs: self
                .durable_session_dirs(session)
                .map(|(_, dir)| dir)
                .collect(),
            resident,
            other_sessions: self.total_count() - resident,
        })
    }

    /// [`Self::status_count_source`] for a request on a bound route: selects
    /// that route's folder and session first, as `list` does.
    #[doc(hidden)]
    pub fn requested_status_count_source(&mut self, session: &str) -> Option<StatusCountSource> {
        self.history_admission().require_named().ok()?;
        let session = &*crate::backup::namespace::request_session(session).ok()?;
        self.apply_namespace_request();
        self.status_count_source(session)
    }

    #[cfg(all(test, unix))]
    fn status_count(&self, session: &str) -> Option<usize> {
        self.status_count_source(session)?
            .count_for_push()
            .map(|counts| counts.session)
    }

    /// Sweep checkpoints older than the fixed fourteen-day retention window.
    /// The limit is intentionally not configurable: named checkpoints protect
    /// irreplaceable decisions, while predictable retention keeps the store bounded.
    pub fn cleanup(&mut self) {
        let _mutation_lock = match self.acquire_mutation_lock(None) {
            Ok(lock) => lock,
            Err(error) => {
                Pass::Checkpoints.failed(error);
                return;
            }
        };
        self.apply_namespace_request();
        self.run_pending_unbound_migration_locked();
        if let Err(error) = self.cleanup_locked(None) {
            Pass::Checkpoints.failed(error);
        }
    }

    /// Sweep the shared agent directory even if no route uses checkpoints.
    /// Skip a busy store and let the next maintenance pass retry.
    pub fn sweep_agent_storage(storage: &Path) {
        Self::sweep_agent_storage_at(storage, SystemTime::now());
    }

    fn sweep_agent_storage_at(storage: &Path, wall: SystemTime) {
        use crate::backup::namespace::AGENT_SEGMENT;
        let Some(boundary) = crate::interrupted_storage::storage_child_dir(storage, AGENT_SEGMENT)
        else {
            return;
        };
        let pass = Pass::Checkpoints;
        let age = begin_age_pass(&storage.join(AGENT_SEGMENT), pass, wall);
        let mut failure = age.error.map(|error| {
            format!("checkpoint maintenance could not check or save the sweep clock: {error}")
        });
        if !age.may_delete {
            if let Some(error) = failure {
                crate::slog_warn!("{error}");
            }
            return;
        }
        let now = wall
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        for domain in CHECKPOINT_DIRS {
            let checkpoints = storage.join(AGENT_SEGMENT).join(domain);
            Self::sweep_agent_checkpoint_root(storage, &checkpoints, &boundary, now, &mut failure);
        }
        if let Some(error) = failure {
            crate::slog_warn!("{error}");
        } else {
            pass.succeeded(wall);
        }
    }

    fn sweep_agent_checkpoint_root(
        storage: &Path,
        checkpoints: &Path,
        boundary: &crate::walk_boundary::DeviceBoundary,
        now: u64,
        failure: &mut Option<String>,
    ) {
        if !checkpoint_sweep_directory(checkpoints)
            || !boundary.should_descend(checkpoints).unwrap_or(false)
        {
            return;
        }
        let entries = match fs::read_dir(checkpoints) {
            Ok(entries) => entries,
            Err(error) => {
                checkpoint_sweep_error(failure, checkpoints, error);
                return;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    checkpoint_sweep_error(failure, checkpoints, error);
                    continue;
                }
            };
            let session_dir = entry.path();
            let name = entry.file_name();
            let Some(hash) = name
                .to_str()
                .filter(|name| crate::interrupted_storage::hex_name(name, 16))
            else {
                continue;
            };
            let path = agent_checkpoint_lock_path(storage, hash);
            match try_checkpoint_fence(&path) {
                Ok(Some(_lock)) => {
                    sweep_expired_checkpoint_session(&session_dir, boundary, now, failure);
                }
                Ok(None) => {}
                Err(error) => checkpoint_sweep_error(failure, &path, error),
            }
        }
    }

    fn get(&self, session: &str, name: &str) -> Result<&Checkpoint, AftError> {
        self.checkpoints
            .get(session)
            .and_then(|checkpoints| checkpoints.get(name))
            .ok_or_else(|| AftError::CheckpointNotFound {
                name: name.to_string(),
            })
    }

    fn durable_root(&self, domain: &str) -> Option<PathBuf> {
        self.storage_dir
            .as_ref()
            .zip(self.storage_harness.as_ref())
            .map(|(storage_dir, harness)| storage_dir.join(harness).join(domain))
    }

    #[cfg(test)]
    fn durable_checkpoints_dir(&self) -> Option<PathBuf> {
        self.durable_root(CHECKPOINTS_DIR)
    }

    fn durable_session_dirs(&self, session: &str) -> impl Iterator<Item = (bool, PathBuf)> + use<> {
        let hash = hash_session(session);
        let [named, automatic] = CHECKPOINT_DIRS.map(|domain| self.durable_root(domain));
        [(false, named), (true, automatic)]
            .into_iter()
            .filter_map(move |(automatic, root)| Some((automatic, root?.join(&hash))))
    }

    #[cfg(test)]
    fn durable_session_dir(&self, session: &str) -> Option<PathBuf> {
        self.durable_root(CHECKPOINTS_DIR)
            .map(|checkpoints_dir| checkpoints_dir.join(hash_session(session)))
    }

    fn checkpoint_storage_path(&self, session: &str, checkpoint: &Checkpoint) -> Option<PathBuf> {
        self.durable_root(CHECKPOINT_DIRS[usize::from(checkpoint.automatic_storage)])
            .map(|root| root.join(hash_session(session)).join(&checkpoint.name))
    }

    fn durable_checkpoint_dir(&self, session: &str, name: &str) -> Option<PathBuf> {
        if let Some(checkpoint) = self
            .checkpoints
            .get(session)
            .and_then(|held| held.get(name))
        {
            return self.checkpoint_storage_path(session, checkpoint);
        }
        self.durable_root(CHECKPOINTS_DIR)
            .map(|root| root.join(hash_session(session)).join(name))
    }

    fn run_process_maintenance_once_locked(&mut self, session: &str) -> Result<(), AftError> {
        // Every operation passes through here right after taking the mutation
        // lock, so a namespace configure selected, and any move of unbound
        // checkpoints it implies, takes effect before this operation reads or
        // writes a checkpoint.
        self.apply_namespace_request();
        self.run_pending_unbound_migration_locked();
        let Some(storage_dir) = self.storage_dir.clone() else {
            return Ok(());
        };
        let Some(harness) = self.storage_harness.clone() else {
            return Ok(());
        };
        let agent_session = (harness == crate::backup::namespace::AGENT_SEGMENT).then_some(session);
        let key = (storage_dir, harness, agent_session.map(str::to_owned));
        if !CHECKPOINT_MAINTENANCE_KEYS
            .lock()
            .unwrap()
            .insert(key.clone())
        {
            return Ok(());
        }
        if !self.cleanup_locked(agent_session)? {
            CHECKPOINT_MAINTENANCE_KEYS.lock().unwrap().remove(&key);
        }
        self.tighten_permissions_locked();
        Ok(())
    }

    /// Protect the namespace boundary without visiting historical blobs.
    fn tighten_permissions_locked(&self) {
        if let Some(root) = self.storage_dir.as_deref() {
            crate::private_storage::tighten_root(root);
            for dir in CHECKPOINT_DIRS
                .into_iter()
                .filter_map(|domain| self.durable_root(domain))
            {
                crate::private_storage::tighten_open_dir(root, &dir);
            }
        }
    }

    fn cleanup_locked(&mut self, agent_session: Option<&str>) -> Result<bool, AftError> {
        self.cleanup_locked_at(agent_session, SystemTime::now())
    }

    fn cleanup_locked_at(
        &mut self,
        agent_session: Option<&str>,
        wall: SystemTime,
    ) -> Result<bool, AftError> {
        let mut failure = None;
        let pass = Pass::Checkpoints;
        if let Some(root) = self
            .storage_dir
            .as_deref()
            .zip(self.storage_harness.as_deref())
            .filter(|(_, harness)| *harness != namespace::AGENT_SEGMENT || agent_session.is_some())
            .map(|(storage, harness)| storage.join(harness))
            .filter(|root| !matches!(root.try_exists(), Ok(false)))
        {
            let age = begin_age_pass(&root, pass, wall);
            failure = age.error.map(|error| {
                format!("checkpoint maintenance could not check or save the sweep clock: {error}")
            });
            if !age.may_delete {
                if let Some(error) = failure {
                    crate::slog_warn!("{error}");
                }
                return Ok(false);
            }
        }
        self.hydrated_checkpoints
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        let now = wall
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        self.checkpoints.retain(|_, session_checkpoints| {
            session_checkpoints.retain(|_, checkpoint| {
                now.saturating_sub(checkpoint.created_at) < NAMED_CHECKPOINT_RETENTION_SECS
            });
            !session_checkpoints.is_empty()
        });

        let mut swept = true;
        if let Some((storage, harness)) = self
            .storage_dir
            .as_deref()
            .zip(self.storage_harness.as_deref())
        {
            if let Some(boundary) = crate::interrupted_storage::storage_child_dir(storage, harness)
            {
                for domain in CHECKPOINT_DIRS {
                    let checkpoints_dir = storage.join(harness).join(domain);
                    if !checkpoint_sweep_directory(&checkpoints_dir)
                        || !boundary.should_descend(&checkpoints_dir).unwrap_or(false)
                    {
                        continue;
                    }
                    if harness == crate::backup::namespace::AGENT_SEGMENT {
                        if let Some(session) = agent_session {
                            let dir = checkpoints_dir.join(hash_session(session));
                            sweep_expired_checkpoint_session(&dir, &boundary, now, &mut failure);
                        }
                    } else {
                        swept &= sweep_expired_durable_checkpoints_with_report(
                            &checkpoints_dir,
                            now,
                            &mut failure,
                        );
                    }
                }
            }
        }
        if let Some(checkpoints_root) = self.lock_path.parent().and_then(Path::parent) {
            // Fail-closed guard: the sweep root is DERIVED from lock_path depth, and a
            // caller with a nonstandard (shallower) lock path would resolve this to an
            // unrelated directory - in tests, the OS temp root itself, where removing
            // "empty scope dirs" deletes other processes' freshly created temp dirs.
            // Only a directory actually named `checkpoints` is a legitimate sweep root.
            if checkpoints_root.file_name() == Some(std::ffi::OsStr::new("checkpoints")) {
                sweep_empty_scope_dirs(checkpoints_root);
            }
        }
        if let Some(error) = failure {
            crate::slog_warn!("{error}");
        } else if swept {
            pass.succeeded(wall);
        }
        Ok(swept)
    }

    /// Returns the checkpoints that went because an interrupted creation had
    /// left more than the limit.
    fn hydrate_session_locked(&mut self, session: &str) -> Result<Vec<String>, AftError> {
        self.hydrate_session(session, true)
    }

    fn hydrate_for_read(&mut self, session: &str) -> Result<(), AftError> {
        if crate::backup::namespace::request_is_read_only() {
            self.apply_namespace_request();
            self.hydrate_session(session, false)?;
        } else {
            self.run_process_maintenance_once_locked(session)?;
            self.hydrate_session_locked(session)?;
        }
        Ok(())
    }

    fn hydrate_session(&mut self, session: &str, repair: bool) -> Result<Vec<String>, AftError> {
        let mut evicted = Vec::new();
        let dirs: Vec<_> = self.durable_session_dirs(session).collect();
        if dirs.is_empty() {
            return Ok(evicted);
        }
        let mut hydrated: HashMap<String, Checkpoint> = HashMap::new();
        for (automatic_storage, dir) in &dirs {
            for (name, checkpoint) in
                self.hydrate_session_dir(session, dir, *automatic_storage, repair)?
            {
                if let Some(other) = hydrated.get(&name) {
                    // Replacement across the two folders publishes the new copy
                    // before removing the old one. A restart can find both.
                    let (latest, stale) = if checkpoint.created_order > other.created_order {
                        (&checkpoint, other)
                    } else {
                        (other, &checkpoint)
                    };
                    if repair {
                        if let Some(path) = self.checkpoint_storage_path(session, stale) {
                            self.remove_checkpoint_dir(&path)?;
                        }
                    }
                    if latest.automatic_storage != *automatic_storage {
                        continue;
                    }
                }
                hydrated.insert(name, checkpoint);
            }
        }
        if hydrated.is_empty() {
            self.checkpoints.remove(session);
        } else {
            self.checkpoints.insert(session.to_string(), hydrated);
            if repair {
                evicted = self.evict_excess_checkpoints_locked(session, None)?;
            }
        }
        // Keep cache ownership bounded to paths still present in this session.
        let names = self.checkpoints.get(session);
        self.hydrated_checkpoints
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|path, _| {
                let Some((automatic, _)) = dirs
                    .iter()
                    .find(|(_, dir)| path.parent() == Some(dir.as_path()))
                else {
                    return true;
                };
                path.file_name()
                    .and_then(|name| names?.get(name.to_str()?))
                    .is_some_and(|checkpoint| checkpoint.automatic_storage == *automatic)
            });
        Ok(evicted)
    }

    fn hydrate_session_dir(
        &self,
        session: &str,
        session_dir: &Path,
        automatic_storage: bool,
        repair: bool,
    ) -> Result<HashMap<String, Checkpoint>, AftError> {
        if !session_dir.exists() {
            return Ok(HashMap::new());
        }

        if repair {
            recover_replaced_checkpoints(session_dir);
        }
        let entries = fs::read_dir(session_dir).map_err(|error| AftError::IoError {
            path: session_dir.display().to_string(),
            message: format!("failed to read durable checkpoint session: {error}"),
        })?;
        let mut hydrated = HashMap::new();
        for entry in entries {
            let entry = entry.map_err(|error| AftError::IoError {
                path: session_dir.display().to_string(),
                message: format!("failed to read durable checkpoint entry: {error}"),
            })?;
            let checkpoint_dir = entry.path();
            if !entry
                .file_type()
                .map_err(|error| AftError::IoError {
                    path: checkpoint_dir.display().to_string(),
                    message: format!("failed to inspect durable checkpoint entry: {error}"),
                })?
                .is_dir()
            {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if !is_safe_checkpoint_name(&name) || name.ends_with(REPLACED_CHECKPOINT_SUFFIX) {
                continue;
            }
            let meta_path = checkpoint_dir.join("meta.json");
            if !meta_path.exists() {
                continue;
            }
            let checkpoint = match read_checkpoint_from_disk(
                self,
                &checkpoint_dir,
                session,
                &name,
                automatic_storage,
            ) {
                Ok(checkpoint) => checkpoint,
                Err(AftError::IoError { path, message })
                    if message.starts_with("failed to parse durable checkpoint metadata:") =>
                {
                    // A torn metadata file damages one checkpoint, not its
                    // neighbours. Keep the bytes for diagnosis and report why
                    // this name was omitted; newer formats still fail closed.
                    crate::slog_warn!("checkpoint {name} skipped: reason=corrupt_metadata path={path} error={message}");
                    crate::durability::record(
                        crate::durability::EventKind::CorruptCheckpointSkipped,
                        &meta_path,
                    );
                    continue;
                }
                Err(error) => return Err(error),
            };
            hydrated.insert(name, checkpoint);
        }
        Ok(hydrated)
    }

    fn persist_checkpoint_locked(
        &self,
        session: &str,
        checkpoint: &Checkpoint,
    ) -> Result<(), AftError> {
        let Some(checkpoints_dir) =
            self.durable_root(CHECKPOINT_DIRS[usize::from(checkpoint.automatic_storage)])
        else {
            return Ok(());
        };
        let checkpoint_dir = checkpoints_dir
            .join(hash_session(session))
            .join(&checkpoint.name);
        let creation_error = |error| AftError::IoError {
            path: checkpoint_dir.display().to_string(),
            message: format!("failed to create durable checkpoint directory: {error}"),
        };
        let _namespace_writer = (self.storage_harness.as_deref()
            != Some(crate::backup::namespace::AGENT_SEGMENT))
        .then(|| lock_durable_checkpoint_writer(&checkpoints_dir))
        .transpose()
        .map_err(creation_error)?;
        crate::backup::create_private_durable_dir(&checkpoint_dir).map_err(creation_error)?;
        if let Some(root) = self.storage_dir.as_deref() {
            crate::private_storage::tighten_open_dir(root, &checkpoint_dir);
        }

        let mut files = Vec::with_capacity(checkpoint.file_contents.len());
        let mut ledger_bytes = 0_u64;
        for (index, (path, file)) in checkpoint.file_contents.iter().enumerate() {
            let blob = format!(
                "file_{}_{}_{}.blob",
                checkpoint.created_order,
                index,
                self.blob_counter.fetch_add(1, Ordering::Relaxed)
            );
            let bytes = checkpoint_file_bytes(file);
            #[cfg(test)]
            if let Cow::Owned(bytes) = &bytes {
                CHECKPOINT_COPIED_BYTES.with(|count| count.set(count.get() + bytes.len()));
            }
            write_temp_fsync_rename(&checkpoint_dir, &blob, &bytes).map_err(|error| {
                AftError::IoError {
                    path: checkpoint_dir.join(&blob).display().to_string(),
                    message: format!("failed to write durable checkpoint blob: {error}"),
                }
            })?;
            ledger_bytes = ledger_bytes.saturating_add(bytes.len() as u64);
            crate::tool_progress::report();
            files.push(DiskCheckpointFileMeta {
                original_path: path.display().to_string(),
                blob,
                kind: match &file.kind {
                    CheckpointFileKind::Regular { .. } => DiskCheckpointFileKind::Regular,
                    CheckpointFileKind::Symlink { .. } => DiskCheckpointFileKind::Symlink,
                },
                mode: file.mode,
                target_is_dir: matches!(
                    &file.kind,
                    CheckpointFileKind::Symlink {
                        target_is_dir: true,
                        ..
                    }
                ),
            });
        }

        let meta = DiskCheckpointMeta {
            schema_version: if checkpoint.imported_guards.is_empty() {
                CHECKPOINT_SCHEMA_VERSION
            } else {
                IMPORTED_CHECKPOINT_SCHEMA_VERSION
            },
            imported_guards: checkpoint.imported_guards.clone(),
            link_targets: checkpoint.durable_link_targets(),
            session_id: session.to_string(),
            name: checkpoint.name.clone(),
            created_at: checkpoint.created_at,
            created_order: checkpoint.created_order,
            automatic: checkpoint.automatic,
            files,
            pending_purge: checkpoint.pending_purge.clone(),
            pending_drop: false,
        };
        let bytes = serde_json::to_vec_pretty(&meta).map_err(|error| AftError::IoError {
            path: checkpoint_dir.join("meta.json").display().to_string(),
            message: format!("failed to serialize durable checkpoint metadata: {error}"),
        })?;
        write_temp_fsync_rename(&checkpoint_dir, "meta.json", &bytes).map_err(|error| {
            AftError::IoError {
                path: checkpoint_dir.join("meta.json").display().to_string(),
                message: format!("failed to write durable checkpoint metadata: {error}"),
            }
        })?;
        ledger_bytes = ledger_bytes.saturating_add(bytes.len() as u64);
        fsync_dir(&checkpoint_dir).map_err(|error| AftError::IoError {
            path: checkpoint_dir.display().to_string(),
            message: format!("failed to sync durable checkpoint metadata: {error}"),
        })?;
        prune_unreferenced_checkpoint_blobs(&checkpoint_dir, &meta.files).map_err(|error| {
            AftError::IoError {
                path: checkpoint_dir.display().to_string(),
                message: format!("failed to prune stale durable checkpoint blobs: {error}"),
            }
        })?;
        crate::write_ledger::credit(
            crate::write_ledger::Domain::Checkpoints,
            checkpoint_dir.display().to_string(),
            ledger_bytes,
            0,
        );
        Ok(())
    }

    fn remove_checkpoint_from_disk_locked(
        &self,
        session: &str,
        name: &str,
    ) -> Result<(), AftError> {
        let Some(checkpoint_dir) = self.durable_checkpoint_dir(session, name) else {
            return Ok(());
        };
        self.remove_checkpoint_dir(&checkpoint_dir)
    }

    fn remove_checkpoint_dir(&self, checkpoint_dir: &Path) -> Result<(), AftError> {
        self.hydrated_checkpoints
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(checkpoint_dir);
        #[cfg(test)]
        if CHECKPOINT_FAIL_DIRECTORY_REMOVE.with(|fail| fail.replace(false)) {
            return Err(AftError::IoError {
                path: checkpoint_dir.display().to_string(),
                message: "injected checkpoint directory deletion failure".to_string(),
            });
        }
        match fs::remove_dir_all(checkpoint_dir) {
            Ok(()) => {
                if let Some(session_dir) = checkpoint_dir.parent() {
                    let _ = fs::remove_dir(session_dir);
                }
                Ok(())
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(AftError::IoError {
                path: checkpoint_dir.display().to_string(),
                message: format!("failed to remove durable checkpoint: {error}"),
            }),
        }
    }

    fn evict_excess_checkpoints_locked(
        &mut self,
        session: &str,
        keep: Option<&str>,
    ) -> Result<Vec<String>, AftError> {
        let Some(checkpoints) = self.checkpoints.get(session) else {
            return Ok(Vec::new());
        };
        let mut evicted = Vec::new();
        for (automatic, limit) in [
            (false, MAX_NAMED_CHECKPOINTS_PER_SESSION),
            (true, MAX_AUTOMATIC_CHECKPOINTS_PER_SESSION),
        ] {
            let mut kind = checkpoints
                .values()
                .filter(|checkpoint| checkpoint.automatic == automatic)
                .map(|checkpoint| (checkpoint.created_order, checkpoint.name.clone()))
                .collect::<Vec<_>>();
            kind.sort();
            let overflow = kind.len().saturating_sub(limit);
            kind.retain(|(_, name)| Some(name.as_str()) != keep);
            evicted.extend(kind.into_iter().take(overflow).map(|(_, name)| name));
        }

        for name in &evicted {
            self.remove_checkpoint_from_disk_locked(session, name)?;
        }
        if let Some(checkpoints) = self.checkpoints.get_mut(session) {
            for name in &evicted {
                checkpoints.remove(name);
            }
        }
        Ok(evicted)
    }

    pub fn session_is_empty(&self, session: &str) -> bool {
        let Ok(session) = crate::backup::namespace::request_session(session) else {
            return true;
        };
        let session = &*session;
        self.checkpoints.get(session).is_none_or(HashMap::is_empty)
    }
}

fn migrate_unbound_checkpoint_namespace(storage_dir: &Path, harness: &str) {
    for domain in CHECKPOINT_DIRS {
        migrate_unbound_checkpoint_root(storage_dir, harness, domain);
    }
}

fn migrate_unbound_checkpoint_root(storage_dir: &Path, harness: &str, domain: &str) {
    let source = storage_dir.join(UNBOUND_HARNESS_SEGMENT).join(domain);
    if !source.exists() {
        return;
    }
    let target = storage_dir.join(harness).join(domain);
    if !target.exists() {
        if let Some(parent) = target.parent() {
            if let Err(error) = crate::backup::create_private_durable_dir(parent) {
                crate::slog_warn!(
                    "failed to create durable checkpoint harness directory {}: {}",
                    parent.display(),
                    error
                );
                return;
            }
        }
        if let Err(error) = rename_checkpoint_namespace(&source, &target) {
            crate::slog_warn!(
                "failed to move unbound durable checkpoints into {}: {}",
                target.display(),
                error
            );
        }
        return;
    }

    // A vanished mounted child can make ReadDir::drop panic after closedir
    // returns ENXIO, aborting the daemon. Keep namespace migration on its root
    // filesystem before opening session directories.
    let Ok(boundary) = crate::walk_boundary::DeviceBoundary::for_root(&source) else {
        crate::slog_warn!(
            "cannot establish filesystem boundary for checkpoint migration {}",
            source.display()
        );
        return;
    };
    let mut skipped_foreign_mounts = 0usize;
    let Ok(session_entries) = fs::read_dir(&source) else {
        return;
    };
    for session_entry in session_entries.flatten() {
        let source_session = session_entry.path();
        if !source_session.is_dir() {
            continue;
        }
        if !boundary.should_descend(&source_session).unwrap_or(false) {
            skipped_foreign_mounts += 1;
            continue;
        }
        let target_session = target.join(session_entry.file_name());
        if !target_session.exists() {
            if let Err(error) = rename_checkpoint_namespace(&source_session, &target_session) {
                crate::slog_warn!(
                    "failed to move unbound durable checkpoints into {}: {}",
                    target_session.display(),
                    error
                );
            }
            continue;
        }
        let Ok(checkpoint_entries) = fs::read_dir(&source_session) else {
            continue;
        };
        for checkpoint_entry in checkpoint_entries.flatten() {
            let source_checkpoint = checkpoint_entry.path();
            let target_checkpoint = target_session.join(checkpoint_entry.file_name());
            if !target_checkpoint.exists() {
                if let Err(error) =
                    rename_checkpoint_namespace(&source_checkpoint, &target_checkpoint)
                {
                    crate::slog_warn!(
                        "failed to move unbound durable checkpoints into {}: {}",
                        target_checkpoint.display(),
                        error
                    );
                }
                continue;
            }
            // `<storage>/unbound/checkpoints` (written before configure) and
            // `<storage>/<harness>/checkpoints` both hold a checkpoint with this
            // name for this session. Saving under an existing name replaces it,
            // so the newer one is the checkpoint the session last asked for.
            // Keeping the harness copy regardless let an older snapshot answer
            // the next restore.
            let source_order = durable_checkpoint_created_order(&source_checkpoint);
            let target_order = durable_checkpoint_created_order(&target_checkpoint);
            let source_is_newer = match (source_order, target_order) {
                (Some(source), Some(target)) => source > target,
                (Some(_), None) => true,
                (None, _) => false,
            };
            if !source_is_newer {
                continue;
            }
            if let Err(error) = replace_checkpoint_dir(&source_checkpoint, &target_checkpoint) {
                crate::slog_warn!(
                    "failed to replace durable checkpoint {} with the newer unbound one: {}",
                    target_checkpoint.display(),
                    error
                );
            }
        }
        let _ = fs::remove_dir(&source_session);
    }
    let _ = fs::remove_dir(&source);
    if skipped_foreign_mounts > 0 {
        crate::slog_warn!(
            "checkpoint migration skipped {} foreign filesystem mount(s) below {}",
            skipped_foreign_mounts,
            source.display()
        );
    }
}

/// Creation order recorded in a durable checkpoint's metadata, or `None` when
/// the metadata is missing or unreadable.
fn durable_checkpoint_created_order(checkpoint_dir: &Path) -> Option<u64> {
    let bytes = fs::read(checkpoint_dir.join("meta.json")).ok()?;
    serde_json::from_slice::<DiskCheckpointMeta>(&bytes)
        .ok()
        .map(|meta| meta.created_order)
}

/// Suffix of the name a checkpoint directory is moved to while
/// `replace_checkpoint_dir` swaps a newer copy into its place. Names with it
/// are not checkpoints: hydration restores or removes them, and
/// `validate_checkpoint_name` refuses them.
const REPLACED_CHECKPOINT_SUFFIX: &str = ".aft-replaced";

fn replaced_checkpoint_path(target: &Path) -> PathBuf {
    let mut name = target.file_name().unwrap_or_default().to_os_string();
    name.push(REPLACED_CHECKPOINT_SUFFIX);
    target.with_file_name(name)
}

/// Replace the checkpoint directory `target` with `source` so that a failure
/// or crash at any step leaves one complete copy under `target`'s name, or
/// under its `.aft-replaced` name for `recover_replaced_checkpoints` to put
/// back. `target` is moved aside first, `source` moved into place, and only
/// then is the old copy deleted; if the move into place fails, the old copy is
/// moved back.
fn replace_checkpoint_dir(source: &Path, target: &Path) -> io::Result<()> {
    replace_checkpoint_dir_with(source, target, rename_checkpoint_namespace)
}

fn rename_checkpoint_namespace(source: &Path, target: &Path) -> io::Result<()> {
    fs::rename(source, target)?;
    if let Some(parent) = source.parent() {
        crate::durability::sync_dir(parent)?;
    }
    if target.parent() != source.parent() {
        if let Some(parent) = target.parent() {
            crate::durability::sync_dir(parent)?;
        }
    }
    Ok(())
}

fn replace_checkpoint_dir_with(
    source: &Path,
    target: &Path,
    rename: impl Fn(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    let aside = replaced_checkpoint_path(target);
    // A `.aft-replaced` copy left by an earlier replacement of this same
    // checkpoint that finished but could not delete it. `target` exists and is
    // the newer copy, so this one is superseded.
    if aside.exists() {
        fs::remove_dir_all(&aside)?;
    }
    rename(target, &aside)?;
    if let Err(error) = rename(source, target) {
        if let Err(restore_error) = rename(&aside, target) {
            return Err(io::Error::new(
                error.kind(),
                format!(
                    "{error}; moving the previous checkpoint back from {} also failed: {restore_error}",
                    aside.display()
                ),
            ));
        }
        return Err(error);
    }
    if let Err(error) = fs::remove_dir_all(&aside) {
        crate::slog_warn!(
            "replaced durable checkpoint {} but could not delete the previous copy {}: {}",
            target.display(),
            aside.display(),
            error
        );
    }
    Ok(())
}

/// Finish any `replace_checkpoint_dir` a crash interrupted in `session_dir`:
/// a `<name>.aft-replaced` directory goes back to `<name>` when nothing took
/// its place, and is deleted when the newer copy did.
fn recover_replaced_checkpoints(session_dir: &Path) {
    let Ok(entries) = fs::read_dir(session_dir) else {
        return;
    };
    let leftovers = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let original = name.strip_suffix(REPLACED_CHECKPOINT_SUFFIX)?.to_string();
            Some((entry.path(), session_dir.join(original)))
        })
        .collect::<Vec<_>>();
    for (aside, original) in leftovers {
        let result = if original.exists() {
            fs::remove_dir_all(&aside)
        } else {
            fs::rename(&aside, &original)
        };
        if let Err(error) = result {
            crate::slog_warn!(
                "failed to recover interrupted checkpoint replacement {}: {}",
                aside.display(),
                error
            );
        }
    }
}

fn validate_checkpoint_name(name: &str) -> Result<(), AftError> {
    if name.ends_with(REPLACED_CHECKPOINT_SUFFIX) {
        return Err(AftError::InvalidRequest {
            message: format!(
                "checkpoint names ending in '{REPLACED_CHECKPOINT_SUFFIX}' are reserved"
            ),
        });
    }
    if is_safe_checkpoint_name(name) {
        Ok(())
    } else {
        Err(AftError::InvalidRequest {
            message: "checkpoint name must be a single non-empty path component".to_string(),
        })
    }
}

fn is_safe_checkpoint_name(name: &str) -> bool {
    matches!(
        Path::new(name).components().collect::<Vec<_>>().as_slice(),
        [std::path::Component::Normal(_)]
    ) && !name.chars().any(|character| {
        character.is_control()
            || matches!(character, '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
    })
}

fn is_safe_blob_name(name: &str) -> bool {
    is_safe_checkpoint_name(name) && name.starts_with("file_") && name.ends_with(".blob")
}

fn read_checkpoint_from_disk(
    store: &CheckpointStore,
    checkpoint_dir: &Path,
    session: &str,
    expected_name: &str,
    automatic_storage: bool,
) -> Result<Checkpoint, AftError> {
    let meta_path = checkpoint_dir.join("meta.json");
    let bytes = fs::read(&meta_path).map_err(|error| AftError::IoError {
        path: meta_path.display().to_string(),
        message: format!("failed to read durable checkpoint metadata: {error}"),
    })?;
    #[cfg(any(test, feature = "test-support"))]
    STATUS_MANIFEST_OPENS.with(|count| count.set(count.get() + 1));
    let meta = serde_json::from_slice::<DiskCheckpointMeta>(&bytes).map_err(|error| {
        AftError::IoError {
            path: meta_path.display().to_string(),
            message: format!("failed to parse durable checkpoint metadata: {error}"),
        }
    })?;
    if !matches!(
        meta.schema_version,
        CHECKPOINT_SCHEMA_VERSION | IMPORTED_CHECKPOINT_SCHEMA_VERSION
    ) {
        return Err(AftError::IoError {
            path: meta_path.display().to_string(),
            message: format!(
                "unsupported durable checkpoint metadata schema {}",
                meta.schema_version
            ),
        });
    }
    if meta.session_id != session
        || meta.name != expected_name
        || !is_safe_checkpoint_name(&meta.name)
    {
        return Err(AftError::IoError {
            path: meta_path.display().to_string(),
            message: "durable checkpoint metadata does not match its session or directory"
                .to_string(),
        });
    }

    let mut referenced = meta
        .files
        .iter()
        .map(|file| file.blob.as_str())
        .collect::<HashSet<_>>();
    for file in &meta.pending_purge {
        if !is_safe_blob_name(&file.blob) || !referenced.insert(&file.blob) {
            return Err(AftError::IoError {
                path: meta_path.display().to_string(),
                message: format!("invalid or shared pending purge blob {}", file.blob),
            });
        }
    }

    {
        let cache = store
            .hydrated_checkpoints
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cached) = cache.get(checkpoint_dir) {
            if cached.metadata_bytes == bytes
                && cached
                    .blobs
                    .iter()
                    .all(|(path, version)| DiskFileVersion::of_path(path) == Some(*version))
            {
                return Ok(cached.checkpoint.clone());
            }
        }
    }
    let mut file_contents = HashMap::with_capacity(meta.files.len());
    let mut versions = Vec::with_capacity(meta.files.len());
    let mut cacheable = cfg!(unix);
    for (file, pending) in meta
        .files
        .iter()
        .map(|file| (file, false))
        .chain(meta.pending_purge.iter().map(|file| (file, true)))
    {
        if !is_safe_blob_name(&file.blob) {
            return Err(AftError::IoError {
                path: meta_path.display().to_string(),
                message: format!("invalid durable checkpoint blob name {}", file.blob),
            });
        }
        let blob_path = checkpoint_dir.join(&file.blob);
        let version = DiskFileVersion::of_path(&blob_path);
        #[cfg(test)]
        store.blob_reads.fetch_add(1, Ordering::Relaxed);
        let blob = match fs::read(&blob_path) {
            Ok(blob) => blob,
            Err(error) if pending && error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(AftError::IoError {
                    path: blob_path.display().to_string(),
                    message: format!("failed to read durable checkpoint blob: {error}"),
                })
            }
        };
        #[cfg(any(test, feature = "test-support"))]
        STATUS_BLOB_OPENS.with(|count| count.set(count.get() + 1));
        if let Some(version) =
            version.filter(|version| DiskFileVersion::of_path(&blob_path) == Some(*version))
        {
            versions.push((blob_path.clone(), version));
        } else {
            cacheable = false;
        }
        let path = PathBuf::from(&file.original_path);
        let checkpoint_file =
            CheckpointFile::from_disk(file, blob).map_err(|message| AftError::IoError {
                path: blob_path.display().to_string(),
                message,
            })?;
        if file_contents
            .insert(path.clone(), checkpoint_file)
            .is_some()
        {
            return Err(AftError::IoError {
                path: meta_path.display().to_string(),
                message: format!("duplicate durable checkpoint path {}", path.display()),
            });
        }
    }

    let checkpoint = Checkpoint {
        automatic: automatic_storage || meta.automatic || is_name_of_saved_change(&meta.name),
        automatic_storage,
        name: meta.name,
        imported_guards: meta.imported_guards,
        link_targets: meta.link_targets,
        file_contents,
        pending_purge: meta.pending_purge,
        created_at: meta.created_at,
        created_order: meta.created_order,
    };
    if cacheable {
        store
            .hydrated_checkpoints
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                checkpoint_dir.to_path_buf(),
                CachedCheckpoint {
                    metadata_bytes: bytes,
                    blobs: versions,
                    checkpoint: checkpoint.clone(),
                },
            );
    }
    Ok(checkpoint)
}

fn checkpoint_file_bytes(file: &CheckpointFile) -> Cow<'_, [u8]> {
    match &file.kind {
        CheckpointFileKind::Regular { bytes } => Cow::Borrowed(bytes),
        CheckpointFileKind::Symlink { target, .. } => {
            Cow::Owned(target.as_os_str().to_string_lossy().as_bytes().to_vec())
        }
    }
}

#[cfg(test)]
thread_local! {
    static CHECKPOINT_COPIED_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static CHECKPOINT_FAIL_METADATA_WRITE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static CHECKPOINT_FAIL_METADATA_WRITE_AFTER: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    static CHECKPOINT_FAIL_METADATA_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static CHECKPOINT_FAIL_BLOB_DELETE: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
    static CHECKPOINT_FAIL_DIRECTORY_REMOVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn remove_checkpoint_blob(path: &Path) -> io::Result<()> {
    #[cfg(test)]
    if CHECKPOINT_FAIL_BLOB_DELETE.with(|fail| {
        let mut fail = fail.borrow_mut();
        if fail.as_deref() == Some(path) {
            fail.take();
            true
        } else {
            false
        }
    }) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "injected checkpoint blob deletion failure",
        ));
    }
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn save_checkpoint_meta(dir: &Path, meta: &DiskCheckpointMeta) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(meta).map_err(io::Error::other)?;
    write_temp_fsync_rename(dir, "meta.json", &bytes)?;
    #[cfg(test)]
    if CHECKPOINT_FAIL_METADATA_SYNC.with(|fail| fail.replace(false)) {
        return Err(io::Error::other(
            "injected checkpoint metadata sync failure",
        ));
    }
    fsync_dir(dir)
}

fn write_temp_fsync_rename(dir: &Path, final_name: &str, bytes: &[u8]) -> io::Result<()> {
    #[cfg(test)]
    if final_name == "meta.json"
        && (CHECKPOINT_FAIL_METADATA_WRITE.with(|fail| fail.replace(false))
            || CHECKPOINT_FAIL_METADATA_WRITE_AFTER.with(|fail| match fail.get() {
                Some(0) => {
                    fail.set(None);
                    true
                }
                Some(remaining) => {
                    fail.set(Some(remaining - 1));
                    false
                }
                None => false,
            }))
    {
        return Err(io::Error::other(
            "injected checkpoint metadata write failure: disk full",
        ));
    }
    let final_path = dir.join(final_name);
    crate::durability::atomic_write(
        &final_path,
        bytes,
        crate::durability::AtomicWriteDurability::File,
    )
}

#[cfg(unix)]
fn fsync_dir(path: &Path) -> io::Result<()> {
    crate::durability::sync_dir(path)
}

#[cfg(not(unix))]
fn fsync_dir(_path: &Path) -> io::Result<()> {
    Ok(())
}

fn prune_unreferenced_checkpoint_blobs(
    checkpoint_dir: &Path,
    files: &[DiskCheckpointFileMeta],
) -> io::Result<()> {
    let referenced = files
        .iter()
        .map(|file| file.blob.as_str())
        .collect::<HashSet<_>>();
    for entry in fs::read_dir(checkpoint_dir)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if (name.starts_with("file_") && name.ends_with(".blob") && !referenced.contains(name))
            || name.contains(".tmp.")
            || name.ends_with(".tmp")
        {
            remove_checkpoint_blob(&path).map_err(|error| {
                io::Error::new(error.kind(), format!("{}: {error}", path.display()))
            })?;
        }
    }
    Ok(())
}

fn agent_checkpoint_lock_path(storage: &Path, hash: &str) -> PathBuf {
    // Keep the lock outside the data directory so expiry cannot remove it.
    storage
        .join(crate::backup::namespace::AGENT_SEGMENT)
        .join(".checkpoint-locks")
        .join(hash)
}

fn try_checkpoint_fence(lock_path: &Path) -> Result<Option<fs_lock::LockGuard>, String> {
    let parent = lock_path.parent().ok_or("invalid checkpoint lock path")?;
    crate::backup::create_private_dir_all(parent).map_err(|error| error.to_string())?;
    match fs_lock::try_acquire_until(lock_path, Instant::now()) {
        Ok(guard) => Ok(Some(guard)),
        Err(fs_lock::AcquireError::Timeout) => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

fn open_checkpoint_namespace_lock(checkpoints_dir: &Path) -> io::Result<fs::File> {
    // Keep the coordination inode next to the namespace so migration can
    // rename the checkpoint directory without moving the lock with it.
    let path = checkpoints_dir.with_file_name(".aft-checkpoint-writers.lock");
    crate::production_storage::refuse_write(&path)?;
    let mut options = crate::private_storage::options();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let lock = options.open(&path)?;
    if !lock.metadata()?.is_file() || !crate::interrupted_storage::owned_metadata(&path)?.is_file()
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(lock)
}

fn lock_durable_checkpoint_writer(checkpoints_dir: &Path) -> io::Result<fs::File> {
    crate::backup::create_private_durable_dir(checkpoints_dir)?;
    let lock = open_checkpoint_namespace_lock(checkpoints_dir)?;
    lock.lock_shared()?;
    Ok(lock)
}

fn checkpoint_sweep_error(
    failure: &mut Option<String>,
    path: &Path,
    error: impl std::fmt::Display,
) {
    failure.get_or_insert_with(|| {
        format!(
            "checkpoint maintenance failed for {}: {error}",
            path.display()
        )
    });
}

#[cfg(all(test, unix))]
fn sweep_expired_durable_checkpoints(checkpoints_dir: &Path, now: u64) -> bool {
    let mut failure = None;
    let swept = sweep_expired_durable_checkpoints_with_report(checkpoints_dir, now, &mut failure);
    if let Some(error) = failure {
        crate::slog_warn!("{error}");
    }
    swept
}

fn sweep_expired_durable_checkpoints_with_report(
    checkpoints_dir: &Path,
    now: u64,
    failure: &mut Option<String>,
) -> bool {
    // A vanished mounted child can make ReadDir::drop panic after closedir
    // returns ENXIO, aborting the daemon. This background sweep must not open
    // checkpoint directories on a different filesystem.
    let boundary = match crate::walk_boundary::DeviceBoundary::for_root(checkpoints_dir) {
        Ok(boundary) => boundary,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return true,
        Err(_) => {
            failure.get_or_insert_with(|| {
                format!(
                    "cannot establish filesystem boundary for checkpoint sweep {}",
                    checkpoints_dir.display()
                )
            });
            return true;
        }
    };
    // Different project mutation locks can share this durable namespace. An
    // unpublished checkpoint is not an orphan while any writer can publish it.
    let namespace = match open_checkpoint_namespace_lock(checkpoints_dir) {
        Ok(namespace) => namespace,
        Err(error) => {
            checkpoint_sweep_error(failure, checkpoints_dir, error);
            return false;
        }
    };
    if namespace.try_lock().is_err() {
        return false;
    }
    let mut skipped_foreign_mounts = 0usize;
    let session_entries = match fs::read_dir(checkpoints_dir) {
        Ok(entries) => entries,
        Err(error) => {
            checkpoint_sweep_error(failure, checkpoints_dir, error);
            return false;
        }
    };
    for session_entry in session_entries {
        match session_entry {
            Ok(entry) => {
                skipped_foreign_mounts +=
                    sweep_expired_checkpoint_session(&entry.path(), &boundary, now, failure)
            }
            Err(error) => checkpoint_sweep_error(failure, checkpoints_dir, error),
        }
    }
    if skipped_foreign_mounts > 0 {
        checkpoint_sweep_error(
            failure,
            checkpoints_dir,
            format_args!(
                "checkpoint sweep skipped {skipped_foreign_mounts} foreign filesystem mount(s)"
            ),
        );
    }
    true
}

fn sweep_expired_checkpoint_session(
    session_dir: &Path,
    boundary: &crate::walk_boundary::DeviceBoundary,
    now: u64,
    failure: &mut Option<String>,
) -> usize {
    if !checkpoint_sweep_directory(session_dir) {
        return 0;
    }
    if !boundary.should_descend(session_dir).unwrap_or(false) {
        return 1;
    }
    let checkpoint_entries = match fs::read_dir(session_dir) {
        Ok(entries) => entries,
        Err(error) => {
            checkpoint_sweep_error(failure, session_dir, error);
            return 0;
        }
    };
    let mut skipped_foreign_mounts = 0;
    for checkpoint_entry in checkpoint_entries {
        let checkpoint_dir = match checkpoint_entry {
            Ok(entry) => entry.path(),
            Err(error) => {
                checkpoint_sweep_error(failure, session_dir, error);
                continue;
            }
        };
        if !checkpoint_sweep_directory(&checkpoint_dir) {
            continue;
        }
        if !boundary.should_descend(&checkpoint_dir).unwrap_or(false) {
            skipped_foreign_mounts += 1;
            continue;
        }
        let meta_path = checkpoint_dir.join("meta.json");
        let expired = match fs::read(&meta_path) {
            Ok(bytes) => serde_json::from_slice::<DiskCheckpointMeta>(&bytes).is_ok_and(|meta| {
                now.saturating_sub(meta.created_at) >= NAMED_CHECKPOINT_RETENTION_SECS
            }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                incomplete_checkpoint_expired(&checkpoint_dir, &meta_path, boundary, now)
            }
            Err(error) => {
                checkpoint_sweep_error(failure, &meta_path, error);
                false
            }
        };
        if expired {
            if let Err(error) = fs::remove_dir_all(&checkpoint_dir) {
                checkpoint_sweep_error(
                    failure,
                    &checkpoint_dir,
                    format_args!("failed to remove expired durable checkpoint: {error}"),
                );
            }
        }
    }
    let _ = fs::remove_dir(session_dir);
    skipped_foreign_mounts
}

fn checkpoint_sweep_directory(path: &Path) -> bool {
    crate::interrupted_storage::owned_metadata(path).is_ok_and(|meta| meta.is_dir())
}

fn incomplete_checkpoint_expired(
    checkpoint: &Path,
    meta_path: &Path,
    boundary: &crate::walk_boundary::DeviceBoundary,
    now: u64,
) -> bool {
    use crate::interrupted_storage::{hex_name, owned_metadata};
    // A broken metadata symlink also makes read return NotFound. Treat only
    // actual absence as an interrupted first publication.
    matches!(fs::symlink_metadata(meta_path), Err(error) if error.kind() == io::ErrorKind::NotFound)
        && checkpoint.parent().and_then(Path::file_name).and_then(|name| name.to_str())
            .is_some_and(|name| hex_name(name, 16))
        && checkpoint.file_name().and_then(|name| name.to_str())
            .is_some_and(|name| validate_checkpoint_name(name).is_ok())
        && owned_metadata(checkpoint).is_ok_and(|meta| checkpoint_mtime_expired(&meta, now))
        // Before recursively removing an unpublished checkpoint, verify that
        // its only contents are old files produced by the checkpoint writer.
        && fs::read_dir(checkpoint).is_ok_and(|mut entries| entries.all(|entry| {
            entry.is_ok_and(|entry| {
                entry.file_name().to_str().is_some_and(checkpoint_sweep_artifact_name)
                    && owned_metadata(&entry.path()).is_ok_and(|meta| {
                        meta.is_file() && checkpoint_mtime_expired(&meta, now)
                    })
                    && boundary.should_descend(&entry.path()).unwrap_or(false)
            })
        }))
}

fn checkpoint_mtime_expired(meta: &fs::Metadata, now: u64) -> bool {
    meta.modified()
        .ok()
        .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
        .is_some_and(|modified| {
            now.saturating_sub(modified.as_secs()) >= NAMED_CHECKPOINT_RETENTION_SECS
        })
}

fn checkpoint_sweep_artifact_name(name: &str) -> bool {
    if let Some(id) = name
        .strip_prefix(".aft-")
        .and_then(|name| name.strip_suffix(".tmp"))
    {
        return crate::interrupted_storage::hex_name(id, 32);
    }
    let Some(blob) = name
        .strip_prefix("file_")
        .and_then(|name| name.strip_suffix(".blob"))
    else {
        return false;
    };
    let mut parts = blob.split('_');
    (0..3).all(|_| parts.next().is_some_and(|part| part.parse::<u64>().is_ok()))
        && parts.next().is_none()
}

fn absolute_checkpoint_path(path: PathBuf) -> PathBuf {
    if path.is_absolute() {
        return normalize_checkpoint_path(&path);
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    normalize_checkpoint_path(&cwd.join(path))
}

fn normalize_checkpoint_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push(component.as_os_str());
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

/// Restore `paths` from `checkpoint`, all or nothing. Returns the paths whose
/// on-disk state already matched the checkpoint, so callers can tell a restore
/// that changed files from one that found them already in place.
fn restore_paths_atomically(
    checkpoint: &Checkpoint,
    paths: &[PathBuf],
    before_write: impl FnOnce(&HashMap<PathBuf, Option<CheckpointFile>>) -> Result<(), AftError>,
) -> Result<Vec<PathBuf>, AftError> {
    let mut pre_restore_snapshot: HashMap<PathBuf, Option<CheckpointFile>> = HashMap::new();
    let mut versions = HashMap::new();
    let mut linked = HashMap::<_, Vec<&Path>>::new();
    let mut unchanged = Vec::new();
    for path in paths {
        check_office_lock(path, OfficeWrite::Restore)?;
        let stored = checkpoint
            .file_contents
            .get(path)
            .ok_or_else(|| AftError::FileNotFound {
                path: path.display().to_string(),
            })?;
        let version = restore_version(path)?;
        let current = read_pre_restore_file(path)?;
        check_restore_version(path, &version)?;
        if current
            .as_ref()
            .is_some_and(|file| matches!(file.kind, CheckpointFileKind::Regular { .. }))
        {
            if let Some((_, identity)) = &version {
                if *identity != aft_base::file_identity::FileIdentity::Unavailable {
                    linked.entry(*identity).or_default().push(path.as_path());
                }
            }
        }
        versions.insert(path.as_path(), version);
        if current
            .as_ref()
            .is_some_and(|current| current.matches(stored))
        {
            unchanged.push(path.clone());
            crate::tool_progress::report();
            continue;
        }
        pre_restore_snapshot.insert(path.clone(), current);
        crate::tool_progress::report();
    }

    let (link_checks, linked_duplicates) = plan_linked_restores(checkpoint, linked)?;
    for (primary, others) in &link_checks {
        for path in std::iter::once(primary).chain(others) {
            check_restore_version(path, &versions[path])?;
        }
    }
    before_write(&pre_restore_snapshot)?;

    let mut restored_paths: Vec<PathBuf> = Vec::new();
    let mut created_dirs: Vec<PathBuf> = Vec::new();
    for path in paths.iter().filter(|path| {
        pre_restore_snapshot.contains_key(*path) && !linked_duplicates.contains(path.as_path())
    }) {
        let snapshot = &checkpoint.file_contents[path];
        let look = || {
            check_restore_version(path, &versions[path.as_path()])?;
            for other in link_checks.get(path.as_path()).into_iter().flatten() {
                check_restore_version(other, &versions[other])?;
            }
            Ok(())
        };
        let check_ready = || {
            check_office_lock(path, OfficeWrite::Restore)?;
            for other in link_checks.get(path.as_path()).into_iter().flatten() {
                check_office_lock(other, OfficeWrite::Restore)?;
            }
            Ok(())
        };
        let mut write = RestoreWrite::Untouched;
        if let Err(e) = write_restored_file(
            path,
            snapshot,
            &mut created_dirs,
            &look,
            &check_ready,
            &mut write,
        ) {
            let mut rollback_errors = Vec::new();
            if write != RestoreWrite::Untouched {
                let before = &pre_restore_snapshot[path];
                if let Err(rollback_error) =
                    roll_back_restored_file(path, before.as_ref(), snapshot, write)
                {
                    rollback_errors.push(format!("{}: {}", path.display(), rollback_error));
                }
            }
            for restored_path in restored_paths.iter().rev() {
                if let (Some(before), Some(restored)) = (
                    pre_restore_snapshot.get(restored_path),
                    checkpoint.file_contents.get(restored_path),
                ) {
                    if let Err(rollback_error) = roll_back_restored_file(
                        restored_path,
                        before.as_ref(),
                        restored,
                        RestoreWrite::Installed,
                    ) {
                        rollback_errors.push(format!(
                            "{}: {}",
                            restored_path.display(),
                            rollback_error
                        ));
                    }
                    crate::tool_progress::report();
                }
            }
            let dirs_rollback_ok = rollback_created_dirs(&created_dirs);
            if rollback_errors.is_empty() && dirs_rollback_ok {
                return Err(e);
            }
            return Err(AftError::IoError {
                path: path.display().to_string(),
                message: format!(
                    "{}; restore_checkpoint rollback_succeeded: {}; rollback_errors: {}",
                    e,
                    rollback_errors.is_empty() && dirs_rollback_ok,
                    if rollback_errors.is_empty() {
                        "none".to_string()
                    } else {
                        rollback_errors.join("; ")
                    }
                ),
            });
        }
        restored_paths.push(path.clone());
        crate::tool_progress::report();
    }

    Ok(unchanged)
}

type RestoreVersion = Option<(fs::Metadata, aft_base::file_identity::FileIdentity)>;

fn restore_version(path: &Path) -> Result<RestoreVersion, AftError> {
    match aft_base::file_identity::symlink_metadata(path) {
        Ok(version) => Ok(Some(version)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(AftError::IoError {
            path: path.display().to_string(),
            message: format!("failed to snapshot pre-restore file metadata: {error}"),
        }),
    }
}

fn check_restore_version(path: &Path, seen: &RestoreVersion) -> Result<(), AftError> {
    let same = match (seen, restore_version(path)) {
        (None, Ok(None)) => true,
        (Some((seen, identity)), Ok(Some((now, current)))) => {
            *identity == current
                && seen.file_type() == now.file_type()
                && seen.len() == now.len()
                && seen.modified().ok() == now.modified().ok()
                && same_restore_metadata(seen, &now)
        }
        _ => false,
    };
    if same {
        Ok(())
    } else {
        Err(AftError::FileChangedSinceRead {
            path: path.display().to_string(),
        })
    }
}

fn same_restore_metadata(seen: &fs::Metadata, now: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (seen.mode(), seen.ctime(), seen.ctime_nsec())
            == (now.mode(), now.ctime(), now.ctime_nsec())
    }
    #[cfg(not(unix))]
    {
        seen.permissions().readonly() == now.permissions().readonly()
    }
}

type LinkedRestores<'a> = (HashMap<&'a Path, Vec<&'a Path>>, HashSet<&'a Path>);

fn plan_linked_restores<'a>(
    checkpoint: &Checkpoint,
    linked: HashMap<aft_base::file_identity::FileIdentity, Vec<&'a Path>>,
) -> Result<LinkedRestores<'a>, AftError> {
    let mut checks = HashMap::new();
    let mut duplicates = HashSet::new();
    for mut group in linked.into_values().filter(|group| group.len() > 1) {
        // Write compatible snapshots just once. A second write through another
        // name would see the version installed by the first, not its preimage.
        group.sort_unstable();
        let primary = group
            .iter()
            .position(|path| checkpoint.file_contents[*path].mode.is_some())
            .unwrap_or(0);
        let first = &checkpoint.file_contents[group[primary]];
        if !matches!(first.kind, CheckpointFileKind::Regular { .. })
            || group
                .iter()
                .any(|path| !first.matches(&checkpoint.file_contents[*path]))
        {
            return Err(AftError::FileChangedSinceRead {
                path: group
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", "),
            });
        }
        let primary = group.remove(primary);
        duplicates.extend(group.iter().copied());
        checks.insert(primary, group);
    }
    Ok((checks, duplicates))
}

fn read_pre_restore_file(path: &Path) -> Result<Option<CheckpointFile>, AftError> {
    CheckpointFile::read_optional(path).map_err(|error| AftError::IoError {
        path: path.display().to_string(),
        message: format!("failed to snapshot pre-restore file metadata: {error}"),
    })
}

/// Put back what `path` held `before` a restore that failed at this file or a
/// later one, unless someone else has changed it since the restore wrote
/// `restored` there.
fn roll_back_restored_file(
    path: &Path,
    before: Option<&CheckpointFile>,
    restored: &CheckpointFile,
    write: RestoreWrite,
) -> Result<(), AftError> {
    let error = |message: String| AftError::IoError {
        path: path.display().to_string(),
        message,
    };
    let changed = || checkpoint_rollback_conflict(path);
    crate::edit::mutation::before_check(path);
    let version = restore_version(path)?;
    let now = CheckpointFile::read_optional(path)
        .map_err(|read| error(format!("failed to read file during rollback: {read}")))?;
    if now
        .as_ref()
        .zip(before)
        .is_some_and(|(now, before)| now.matches(before))
    {
        return Ok(());
    }
    match (write, &now) {
        (RestoreWrite::Removed, None) => {}
        (RestoreWrite::Installed, Some(now)) => {
            // The restore can have failed before it set the mode.
            let restored = CheckpointFile {
                mode: None,
                ..restored.clone()
            };
            if !now.matches(&restored) {
                return Err(changed());
            }
        }
        _ => return Err(changed()),
    }
    let still_ours = || check_restore_version(path, &version).map_err(|_| changed());
    if let Some(snapshot) = before {
        return write_restored_file(
            path,
            snapshot,
            &mut Vec::new(),
            &still_ours,
            &|| Ok(()),
            &mut RestoreWrite::Untouched,
        );
    }
    let entry = match HeldEntry::of(path) {
        Ok(entry) => entry,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(error(format!(
                "failed to remove file during checkpoint restore rollback: {err}"
            )))
        }
    };
    crate::edit::guarded::last_look(path, still_ours)?;
    remove_entry_if_exists(&entry).map(|_| ()).map_err(|err| {
        error(format!(
            "failed to remove file during checkpoint restore rollback: {err}"
        ))
    })
}

fn checkpoint_rollback_conflict(path: &Path) -> AftError {
    AftError::IoError {
        path: path.display().to_string(),
        message: "it no longer holds what the restore wrote, so it was left as it is".to_string(),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RestoreWrite {
    Untouched,
    Removed,
    Installed,
}

fn write_restored_file(
    path: &Path,
    snapshot: &CheckpointFile,
    created_dirs: &mut Vec<PathBuf>,
    look: &dyn Fn() -> Result<(), AftError>,
    check_ready: &dyn Fn() -> Result<(), AftError>,
    write: &mut RestoreWrite,
) -> Result<(), AftError> {
    let entry = HeldEntry::with_folders(path, created_dirs).map_err(|error| AftError::IoError {
        path: path.parent().unwrap_or(path).display().to_string(),
        message: format!("failed to create checkpoint restore parent directories: {error}"),
    })?;

    let unchanged = || {
        look()?;
        check_ready()
    };
    let look = &unchanged;
    let missing = || {
        check_restore_version(path, &None)?;
        check_ready()
    };
    match &snapshot.kind {
        CheckpointFileKind::Regular { bytes } => {
            let look = if matches!(entry.kind(), Ok(Some(EntryKind::Link))) {
                crate::edit::guarded::last_look(path, look)?;
                if remove_entry_if_exists(&entry).map_err(|error| AftError::IoError {
                    path: path.display().to_string(),
                    message: format!("failed to replace symlink with regular file: {error}"),
                })? {
                    *write = RestoreWrite::Removed;
                }
                &missing as &dyn Fn() -> Result<(), AftError>
            } else {
                look
            };
            let mode = snapshot
                .metadata
                .as_ref()
                .and_then(checkpoint_mode)
                .or(snapshot.mode);
            use crate::edit::guarded::{self, ReplaceError};
            let outcome =
                guarded::restore_if(path, bytes, mode, look).map_err(|error| match error {
                    ReplaceError::Changed(error) => error,
                    ReplaceError::Failed(error) => AftError::IoError {
                        path: path.display().to_string(),
                        message: format!("failed to restore checkpoint file: {error}"),
                    },
                })?;
            *write = RestoreWrite::Installed;
            for warning in outcome.warnings {
                crate::slog_warn!("checkpoint restore {}: {warning}", path.display());
            }
            #[cfg(not(unix))]
            if let Some(metadata) = &snapshot.metadata {
                fs::set_permissions(entry.location(), metadata.permissions()).map_err(|error| {
                    AftError::IoError {
                        path: path.display().to_string(),
                        message: format!("failed to restore checkpoint file permissions: {error}"),
                    }
                })?;
            }
            Ok(())
        }
        CheckpointFileKind::Symlink {
            target,
            target_is_dir,
        } => {
            crate::edit::guarded::last_look(path, look)?;
            if remove_entry_if_exists(&entry).map_err(|error| AftError::IoError {
                path: path.display().to_string(),
                message: format!("failed to replace file with checkpoint symlink: {error}"),
            })? {
                *write = RestoreWrite::Removed;
            }
            check_ready()?;
            entry
                .create_link(target, *target_is_dir)
                .map_err(|error| AftError::IoError {
                    path: path.display().to_string(),
                    message: format!("failed to restore checkpoint symlink: {error}"),
                })?;
            *write = RestoreWrite::Installed;
            Ok(())
        }
    }
}

fn remove_entry_if_exists(entry: &HeldEntry) -> io::Result<bool> {
    match entry.remove_file() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        result => result.map(|()| true),
    }
}

/// Remove one project scope directory without ever deleting its contents.
/// Another process may acquire the lock or create a file between inspection and
/// removal, so every failure is intentionally ignored.
fn remove_empty_scope_dir(scope_dir: &Path) {
    let _ = fs::remove_dir(scope_dir);
}

/// Sweep only the direct children of the checkpoints root. Scope directories
/// contain lockfiles, not durable checkpoint data, so an empty one is safe to
/// remove while a non-empty one is left untouched by `remove_dir`.
fn sweep_empty_scope_dirs(checkpoints_root: &Path) {
    let entries = match fs::read_dir(checkpoints_root) {
        Ok(entries) => entries,
        Err(_) => return,
    };

    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            remove_empty_scope_dir(&entry.path());
        }
    }
}

fn current_timestamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn current_timestamp_nanos() -> u64 {
    #[cfg(test)]
    if let Some(now) = tests::CHECKPOINT_CLOCK_NS.with(std::cell::Cell::get) {
        return now;
    }
    u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
    )
    .unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    thread_local! {
        pub(super) static CHECKPOINT_CLOCK_NS: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
    }

    #[test]
    fn an_automatic_checkpoint_name_fits_a_folder_name_for_the_longest_file_names() {
        let paths = vec![super::PathBuf::from("n".repeat(255)); 1_000];
        assert!(super::external_change_checkpoint_name(&paths).len() <= 255);
    }

    #[test]
    fn clock_rollback_orders_checkpoint_after_both_durable_domains() {
        let storage = tempfile::tempdir().unwrap();
        let (file, _project) = temp_file("file.txt", "before");
        let mut store = fresh_checkpoint_store(storage.path());
        CHECKPOINT_CLOCK_NS.with(|clock| clock.set(Some(500)));
        store
            .create_before_undo("s", "saved-before-undo", vec![file.clone()])
            .unwrap();
        drop(store);
        let mut store = fresh_checkpoint_store(storage.path());
        CHECKPOINT_CLOCK_NS.with(|clock| clock.set(Some(100)));
        store.create_for_files("s", "latest", vec![file]).unwrap();
        CHECKPOINT_CLOCK_NS.with(|clock| clock.set(None));
        assert_eq!(
            store.checkpoints["s"]["saved-before-undo"].created_order,
            500
        );
        assert_eq!(store.checkpoints["s"]["latest"].created_order, 501);
    }

    #[test]
    fn clock_pass_checkpoint_sweep_skips_a_large_jump_then_resumes() {
        let storage = tempfile::tempdir().unwrap();
        let (file, _project) = temp_file("file.txt", "before");
        let mut store = CheckpointStore::for_portable_history(storage.path().to_owned(), "agent");
        let path = store
            .create_for_files("s", "saved", vec![file])
            .unwrap()
            .storage_path
            .unwrap();
        let meta = path.join("meta.json");
        let mut row: DiskCheckpointMeta =
            serde_json::from_slice(&fs::read(&meta).unwrap()).unwrap();
        let baseline = 100 * 86_400;
        row.created_at = baseline;
        fs::write(&meta, serde_json::to_vec(&row).unwrap()).unwrap();
        let sweep = |secs| {
            CheckpointStore::sweep_agent_storage_at(
                storage.path(),
                UNIX_EPOCH + Duration::from_secs(secs),
            )
        };
        sweep(baseline);
        assert!(path.exists());
        let future = baseline + 31 * 86_400;
        sweep(future);
        assert!(path.exists());
        sweep(future);
        assert!(!path.exists());
    }
    #[cfg(unix)]
    #[test]
    fn checkpoint_namespace_moves_sync_both_affected_parents() {
        for layout in ["namespace", "session", "checkpoint"] {
            let storage = tempfile::tempdir().unwrap();
            let source = storage
                .path()
                .join(UNBOUND_HARNESS_SEGMENT)
                .join("checkpoints");
            let target = storage.path().join("harness/checkpoints");
            fs::create_dir_all(source.join("session/good")).unwrap();
            fs::write(source.join("session/good/payload"), b"durable").unwrap();
            if layout != "namespace" {
                fs::create_dir_all(&target).unwrap();
            }
            if layout == "checkpoint" {
                fs::create_dir_all(target.join("session")).unwrap();
            }
            let (from, to) = match layout {
                "namespace" => (source.clone(), target.clone()),
                "session" => (source.join("session"), target.join("session")),
                _ => (source.join("session/good"), target.join("session/good")),
            };
            crate::durability::take();
            migrate_unbound_checkpoint_namespace(storage.path(), "harness");
            let events = crate::durability::take();
            assert!(to.exists());
            for parent in [from.parent().unwrap(), to.parent().unwrap()] {
                assert!(
                    events.contains(&(
                        crate::durability::EventKind::DirectorySync,
                        parent.to_path_buf()
                    )),
                    "rename did not sync {}: {events:?}",
                    parent.display()
                );
            }
        }
    }
    #[test]
    fn failed_checkpoint_atomic_replace_cleans_temporary() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("destination")).unwrap();
        assert!(super::write_temp_fsync_rename(dir.path(), "destination", b"private").is_err());
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("destination")]);
    }
    use super::*;
    use crate::protocol::DEFAULT_SESSION_ID;
    use std::fs;

    fn temp_file(name: &str, content: &str) -> (PathBuf, tempfile::TempDir) {
        let dir = tempfile::Builder::new()
            .prefix("aft_checkpoint_tests_")
            .tempdir()
            .expect("create checkpoint temp dir");
        let path = dir.path().join(name);
        fs::write(&path, content).unwrap();
        (path, dir)
    }

    fn fresh_checkpoint_store(storage: &Path) -> CheckpointStore {
        let lock_path = storage
            .join("checkpoints")
            .join("test-project")
            .join("checkpoint.lock");
        let mut store = CheckpointStore::with_lock_path(lock_path, CHECKPOINT_LOCK_TIMEOUT);
        store.set_storage_dir_for_harness(storage.to_path_buf(), crate::harness::Harness::Opencode);
        store
    }

    fn checkpoint_store() -> (CheckpointStore, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        (fresh_checkpoint_store(dir.path()), dir)
    }

    #[test]
    fn checkpoint_paths_follows_issuing_route_harness_after_rebind_and_restart() {
        use crate::backup::with_request_harness;
        use crate::harness::Harness;

        for (owner, sibling) in [
            (Harness::Pi, Harness::Opencode),
            (Harness::Opencode, Harness::Pi),
        ] {
            let storage = tempfile::tempdir().unwrap();
            let (file, _files) = temp_file("target.txt", "original");
            let session = "9924a47a-71d9-bd7f-0578-33f9c3ed9926";
            let mut store = fresh_checkpoint_store(storage.path());
            store.set_storage_dir_for_harness(storage.path().to_path_buf(), owner.clone());
            let created = with_request_harness(&owner.wire_label(), || {
                store.create_for_files(session, "proof", vec![file.clone()])
            })
            .unwrap();
            assert!(created.storage_path.unwrap().join("meta.json").is_file());

            // Another harness binds the same root after creation. Configure
            // selects its namespace, but the existing owner's route is still live.
            store
                .namespace_request()
                .request(storage.path().to_path_buf(), sibling.clone());
            fs::write(&file, "modified").unwrap();
            let paths = with_request_harness(&owner.wire_label(), || {
                store.absolute_file_paths(session, "proof")
            })
            .expect("owner checkpoint_paths after sibling bind");
            assert_eq!(paths, vec![file.clone()]);
            assert_eq!(
                fs::read_to_string(&file).unwrap(),
                "modified",
                "preview must not restore"
            );
            with_request_harness(&owner.wire_label(), || store.restore(session, "proof")).unwrap();
            assert_eq!(fs::read_to_string(&file).unwrap(), "original");

            assert!(
                with_request_harness(&sibling.wire_label(), || {
                    store.absolute_file_paths(session, "proof")
                })
                .is_err(),
                "same session must not cross harness namespaces"
            );
            drop(store);

            // A fresh actor after restart has no in-memory checkpoints, and
            // may have been configured by the sibling harness first.
            let mut restarted = fresh_checkpoint_store(storage.path());
            restarted.set_storage_dir_for_harness(storage.path().to_path_buf(), sibling);
            fs::write(&file, "after restart").unwrap();
            let paths = with_request_harness(&owner.wire_label(), || {
                restarted.absolute_file_paths(session, "proof")
            })
            .expect("owner checkpoint_paths in fresh actor");
            assert_eq!(paths, vec![file.clone()]);
            with_request_harness(&owner.wire_label(), || {
                restarted.restore_validated(session, "proof", &paths)
            })
            .unwrap();
            assert_eq!(fs::read_to_string(&file).unwrap(), "original");
            assert!(
                with_request_harness(&owner.wire_label(), || {
                    restarted.absolute_file_paths("other-session", "proof")
                })
                .is_err(),
                "different sessions must remain isolated"
            );
        }
    }

    #[test]
    fn durability_checkpoint_create_list_restore_counts() {
        let (path, _files) = temp_file("durability.txt", "original");
        let (mut store, _storage) = checkpoint_store();
        crate::durability::take();
        store
            .create_for_files(DEFAULT_SESSION_ID, "snap", vec![path.clone()])
            .unwrap();
        let events = crate::durability::take();
        // Two data syncs, one directory commit and four first-use directories.
        assert_eq!(
            events
                .iter()
                .filter(|e| e.0 == crate::durability::EventKind::DirectoryCreated)
                .count(),
            4
        );
        assert_eq!(
            crate::durability::sync_count(&events),
            if cfg!(unix) { 7 } else { 2 },
            "{events:?}"
        );
        // Replacing an existing checkpoint needs no new-directory flush.
        store
            .create_for_files(DEFAULT_SESSION_ID, "snap", vec![path.clone()])
            .unwrap();
        let events = crate::durability::take();
        assert_eq!(
            crate::durability::sync_count(&events),
            if cfg!(unix) { 3 } else { 2 },
            "{events:?}"
        );
        assert_eq!(store.list(DEFAULT_SESSION_ID).unwrap().len(), 1);
        assert_eq!(crate::durability::sync_count(&crate::durability::take()), 0);
        fs::write(&path, "edited").unwrap();
        store.restore(DEFAULT_SESSION_ID, "snap").unwrap();
        let events = crate::durability::take();
        // Sync the automatic checkpoint before syncing the restored source
        // and, on Unix, its parent directory after the rename.
        assert_eq!(
            crate::durability::sync_count(&events),
            if cfg!(unix) { 8 } else { 3 },
            "{events:?}"
        );
        assert_eq!(fs::read_to_string(path).unwrap(), "original");
    }

    #[cfg(unix)]
    #[test]
    fn durability_checkpoint_parent_order() {
        use crate::durability::EventKind;
        let (path, _files) = temp_file("durability.txt", "original");
        let (mut store, _storage) = checkpoint_store();
        crate::durability::take();
        let info = store
            .create_for_files(DEFAULT_SESSION_ID, "snap", vec![path])
            .unwrap();
        let events = crate::durability::take();
        let dir = info.storage_path.unwrap();
        let created = events
            .iter()
            .position(|e| *e == (EventKind::DirectoryCreated, dir.clone()))
            .unwrap();
        let parent = events
            .iter()
            .position(|e| {
                *e == (
                    EventKind::DirectorySync,
                    dir.parent().unwrap().to_path_buf(),
                )
            })
            .unwrap();
        let meta = events
            .iter()
            .position(|e| *e == (EventKind::FileSync, dir.join("meta.json")))
            .unwrap();
        assert!(created < parent && parent < meta, "{events:?}");
    }

    #[test]
    fn durability_corrupt_checkpoint_does_not_poison_session() {
        let (path, _files) = temp_file("durability.txt", "original");
        let (mut store, storage) = checkpoint_store();
        let good = store
            .create_for_files(DEFAULT_SESSION_ID, "good", vec![path.clone()])
            .unwrap();
        let bad = store
            .create_for_files(DEFAULT_SESSION_ID, "bad", vec![path.clone()])
            .unwrap();
        for bytes in [&b"{"[..], &b""[..]] {
            fs::write(bad.storage_path.as_ref().unwrap().join("meta.json"), bytes).unwrap();
            let mut restarted = fresh_checkpoint_store(storage.path());
            crate::durability::take();
            let names: Vec<_> = restarted
                .list(DEFAULT_SESSION_ID)
                .unwrap()
                .into_iter()
                .map(|i| i.name)
                .collect();
            assert_eq!(names, vec!["good"]);
            assert!(crate::durability::take().iter().any(|e| *e
                == (
                    crate::durability::EventKind::CorruptCheckpointSkipped,
                    bad.storage_path.as_ref().unwrap().join("meta.json")
                )));
            fs::write(&path, "changed").unwrap();
            let restored = restarted.restore(DEFAULT_SESSION_ID, "good").unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), "original");
            assert!(restarted.delete(
                DEFAULT_SESSION_ID,
                &restored.pre_restore_checkpoint.unwrap()
            ));
            restarted
                .create_for_files(DEFAULT_SESSION_ID, "another", vec![path.clone()])
                .unwrap();
            assert!(restarted.delete(DEFAULT_SESSION_ID, "another"));
            assert!(good
                .storage_path
                .as_ref()
                .unwrap()
                .join("meta.json")
                .is_file());
            assert_eq!(
                fs::read(bad.storage_path.as_ref().unwrap().join("meta.json")).unwrap(),
                bytes
            );
        }
    }

    /// A regular-file checkpoint entry built in memory, the shape a durable
    /// checkpoint has after loading from disk (no captured metadata or mode).
    ///
    /// It deliberately touches no filesystem. Round-tripping through a scratch
    /// file in the shared system temp directory made unrelated tests fail on
    /// Windows CI whenever creating that file was refused with "Access is
    /// denied", which happens there transiently, before any checkpoint code
    /// runs.
    fn checkpoint_file(content: &str) -> CheckpointFile {
        CheckpointFile {
            metadata: None,
            mode: None,
            kind: CheckpointFileKind::Regular {
                bytes: content.as_bytes().into(),
            },
        }
    }

    #[cfg(unix)]
    #[test]
    fn checkpoint_operations_read_only_uncached_blobs() {
        let (mut store, _storage) = checkpoint_store();
        let files = tempfile::tempdir().unwrap();
        let paths = (0..8)
            .map(|i| files.path().join(format!("file{i}.bin")))
            .collect::<Vec<_>>();
        let bytes = vec![0xff; 256 * 1024];
        for path in &paths {
            fs::write(path, &bytes).unwrap();
        }
        for i in 0..20 {
            store
                .create_for_files("blob-work-count", &format!("cp{i:02}"), paths.clone())
                .unwrap();
        }
        // The newest checkpoint has not yet been hydrated. Prime it once.
        let before = store.list("blob-work-count").unwrap();
        store.blob_reads.store(0, Ordering::Relaxed);
        let after = store.list("blob-work-count").unwrap();
        store.file_paths("blob-work-count", "cp19").unwrap();
        assert!(store.delete("blob-work-count", "cp00"));
        for path in &paths {
            fs::write(path, b"edited").unwrap();
        }
        store.restore("blob-work-count", "cp19").unwrap();
        assert_eq!(
            store.blob_reads.load(Ordering::Relaxed),
            0,
            "warm checkpoint blob reads"
        );
        assert_eq!(
            before
                .iter()
                .map(|cp| (&cp.name, cp.file_count, cp.created_at))
                .collect::<Vec<_>>(),
            after
                .iter()
                .map(|cp| (&cp.name, cp.file_count, cp.created_at))
                .collect::<Vec<_>>()
        );
        for path in paths {
            assert_eq!(fs::read(path).unwrap(), bytes);
        }
    }

    #[test]
    fn checkpoint_persistence_borrows_regular_file_bytes() {
        let (mut store, _storage) = checkpoint_store();
        let files = tempfile::tempdir().unwrap();
        let path = files.path().join("large.bin");
        let bytes = vec![0xff; 2 * 1024 * 1024];
        fs::write(&path, &bytes).unwrap();
        CHECKPOINT_COPIED_BYTES.with(|count| count.set(0));
        store
            .create_for_files("copy-work-count", "cp", vec![path.clone()])
            .unwrap();
        assert_eq!(
            CHECKPOINT_COPIED_BYTES.with(|count| count.get()),
            0,
            "regular blob serialization copied bytes"
        );
        fs::write(&path, b"edited").unwrap();
        store.restore("copy-work-count", "cp").unwrap();
        assert_eq!(fs::read(path).unwrap(), bytes);
    }

    #[cfg(unix)]
    #[test]
    fn cached_checkpoint_reloads_blob_and_metadata_changes() {
        let (mut store, _storage) = checkpoint_store();
        let files = tempfile::tempdir().unwrap();
        let path = files.path().join("file.bin");
        fs::write(&path, b"old").unwrap();
        store
            .create_for_files("cache-change", "cp", vec![path.clone()])
            .unwrap();
        store.list("cache-change").unwrap();
        let dir = store.durable_checkpoint_dir("cache-change", "cp").unwrap();
        let meta_path = dir.join("meta.json");
        let mut meta: DiskCheckpointMeta =
            serde_json::from_slice(&fs::read(&meta_path).unwrap()).unwrap();
        let blob = dir.join(&meta.files[0].blob);
        let mtime = filetime::FileTime::from_last_modification_time(&fs::metadata(&blob).unwrap());
        fs::write(&blob, b"new").unwrap();
        filetime::set_file_mtime(&blob, mtime).unwrap();
        store.restore("cache-change", "cp").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        meta.created_at -= 1;
        fs::write(&meta_path, serde_json::to_vec_pretty(&meta).unwrap()).unwrap();
        assert_eq!(
            store.list("cache-change").unwrap()[0].created_at,
            meta.created_at
        );
        fs::remove_file(blob).unwrap();
        assert!(store.list("cache-change").is_err());
    }

    #[test]
    fn create_and_restore_round_trip() {
        let (path1, _dir1) = temp_file("cp_rt1.txt", "hello");
        let (path2, _dir2) = temp_file("cp_rt2.txt", "world");

        let backup_store = BackupStore::new();
        let (mut store, storage) = checkpoint_store();

        let info = store
            .create(
                DEFAULT_SESSION_ID,
                "snap1",
                vec![path1.clone(), path2.clone()],
                &backup_store,
            )
            .unwrap();
        assert_eq!(info.name, "snap1");
        assert_eq!(info.file_count, 2);

        // Modify files
        fs::write(&path1, "changed1").unwrap();
        fs::write(&path2, "changed2").unwrap();

        // Restore
        let info = store.restore(DEFAULT_SESSION_ID, "snap1").unwrap();
        assert_eq!(info.file_count, 2);
        assert_eq!(fs::read_to_string(&path1).unwrap(), "hello");
        assert_eq!(fs::read_to_string(&path2).unwrap(), "world");

        let saved = info.pre_restore_checkpoint.unwrap();
        drop(store);
        let mut restarted = fresh_checkpoint_store(storage.path());
        restarted.restore(DEFAULT_SESSION_ID, &saved).unwrap();
        assert_eq!(fs::read_to_string(&path1).unwrap(), "changed1");
        assert_eq!(fs::read_to_string(&path2).unwrap(), "changed2");
    }

    #[cfg(unix)]
    #[test]
    fn durable_checkpoint_hydrates_after_restart_with_bytes_and_mode() {
        use std::os::unix::fs::PermissionsExt;

        let files = tempfile::tempdir().unwrap();
        let path = files.path().join("durable-mode.bin");
        let original = b"draft decision\n\0byte exact\n";
        fs::write(&path, original).unwrap();
        let mut mode = fs::metadata(&path).unwrap().permissions();
        mode.set_mode(0o600);
        fs::set_permissions(&path, mode).unwrap();

        let backup_store = BackupStore::new();
        let (mut first, storage) = checkpoint_store();
        let info = first
            .create(
                DEFAULT_SESSION_ID,
                "restart-mode",
                vec![path.clone()],
                &backup_store,
            )
            .unwrap();
        let durable_path = info.storage_path.expect("durable checkpoint path");
        assert!(durable_path.join("meta.json").is_file());
        assert!(
            fs::read_dir(&durable_path)
                .unwrap()
                .flatten()
                .any(|entry| entry.path().extension().is_some_and(|ext| ext == "blob")),
            "checkpoint must persist one or more file blobs"
        );

        fs::write(&path, b"mutated\n").unwrap();
        let mut changed_mode = fs::metadata(&path).unwrap().permissions();
        changed_mode.set_mode(0o644);
        fs::set_permissions(&path, changed_mode).unwrap();
        drop(first);

        let mut restarted = fresh_checkpoint_store(storage.path());
        let listed = restarted.list(DEFAULT_SESSION_ID).unwrap();
        assert_eq!(
            listed.len(),
            1,
            "fresh store must hydrate durable checkpoint"
        );
        assert_eq!(listed[0].name, "restart-mode");
        let restored = restarted
            .restore(DEFAULT_SESSION_ID, "restart-mode")
            .unwrap();

        assert_eq!(fs::read(&path).unwrap(), original);
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let saved = restored.pre_restore_checkpoint.unwrap();
        fresh_checkpoint_store(storage.path())
            .restore(DEFAULT_SESSION_ID, &saved)
            .unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"mutated\n");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o644
        );
    }

    #[cfg(unix)]
    #[test]
    fn durable_checkpoint_hydrates_symlink_without_following_target() {
        let files = tempfile::tempdir().unwrap();
        let target = files.path().join("target.txt");
        let link = files.path().join("link.txt");
        fs::write(&target, "target content").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let backup_store = BackupStore::new();
        let (mut first, storage) = checkpoint_store();
        first
            .create(
                DEFAULT_SESSION_ID,
                "restart-symlink",
                vec![link.clone()],
                &backup_store,
            )
            .unwrap();
        fs::remove_file(&link).unwrap();
        fs::write(&link, "plain replacement").unwrap();
        drop(first);

        let mut restarted = fresh_checkpoint_store(storage.path());
        restarted
            .restore(DEFAULT_SESSION_ID, "restart-symlink")
            .unwrap();
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read_link(&link).unwrap(), target);
        assert_eq!(fs::read_to_string(&target).unwrap(), "target content");
    }

    #[test]
    fn checkpoint_retention_evicts_oldest_name_from_memory_and_disk() {
        let (path, _files) = temp_file("retention.txt", "version-0");
        let backup_store = BackupStore::new();
        let (mut store, storage) = checkpoint_store();

        for index in 0..=MAX_NAMED_CHECKPOINTS_PER_SESSION {
            fs::write(&path, format!("version-{index}")).unwrap();
            let info = store
                .create(
                    DEFAULT_SESSION_ID,
                    &format!("checkpoint-{index:02}"),
                    vec![path.clone()],
                    &backup_store,
                )
                .unwrap();
            if index == MAX_NAMED_CHECKPOINTS_PER_SESSION {
                assert_eq!(info.evicted, vec!["checkpoint-00"]);
            } else {
                assert!(info.evicted.is_empty());
            }
        }

        let listed = store.list(DEFAULT_SESSION_ID).unwrap();
        assert_eq!(listed.len(), MAX_NAMED_CHECKPOINTS_PER_SESSION);
        assert!(listed.iter().all(|info| info.name != "checkpoint-00"));
        let old_dir = storage
            .path()
            .join("opencode")
            .join("checkpoints")
            .join(hash_session(DEFAULT_SESSION_ID))
            .join("checkpoint-00");
        assert!(!old_dir.exists(), "evicted checkpoint must leave disk too");
    }

    #[test]
    fn hydration_finishes_retention_after_interrupted_create() {
        let (path, _files) = temp_file("interrupted-retention.txt", "checkpoint content");
        let backup_store = BackupStore::new();
        let (mut first, storage) = checkpoint_store();

        for index in 0..MAX_NAMED_CHECKPOINTS_PER_SESSION {
            first
                .create(
                    DEFAULT_SESSION_ID,
                    &format!("checkpoint-{index:02}"),
                    vec![path.clone()],
                    &backup_store,
                )
                .unwrap();
        }

        // The create path persists the new checkpoint before evicting older
        // checkpoints. Write only the durable checkpoint here to simulate the
        // process exiting after persistence but before retention eviction.
        let checkpoint = Checkpoint {
            pending_purge: Vec::new(),
            imported_guards: HashMap::new(),
            link_targets: HashMap::new(),
            name: "checkpoint-20".to_string(),
            file_contents: HashMap::from([(path, checkpoint_file("newest"))]),
            created_at: current_timestamp(),
            created_order: u64::MAX,
            automatic: false,
            automatic_storage: false,
        };
        {
            let _lock = first.acquire_mutation_lock(None).unwrap();
            first
                .persist_checkpoint_locked(DEFAULT_SESSION_ID, &checkpoint)
                .unwrap();
        }
        drop(first);

        let session_dir = storage
            .path()
            .join("opencode")
            .join("checkpoints")
            .join(hash_session(DEFAULT_SESSION_ID));
        assert_eq!(fs::read_dir(&session_dir).unwrap().count(), 21);

        let mut restarted = fresh_checkpoint_store(storage.path());
        let listed = restarted.list(DEFAULT_SESSION_ID).unwrap();
        assert_eq!(listed.len(), MAX_NAMED_CHECKPOINTS_PER_SESSION);
        assert!(listed.iter().all(|info| info.name != "checkpoint-00"));
        assert!(
            !session_dir.join("checkpoint-00").exists(),
            "hydration must finish interrupted retention on disk"
        );
    }

    #[test]
    fn cleanup_refuses_to_sweep_scope_dirs_outside_a_checkpoints_root() {
        // Regression: edit_match tests set lock_path = <TempDir>/checkpoint.lock, so
        // lock_path.parent().parent() is the OS TEMP ROOT. Before the named-root guard,
        // cleanup_locked swept empty sibling directories there and deleted other tests'
        // freshly created TempDirs (observed live: read.rs fixture writes failing with
        // NotFound under the parallel suite). Mutation control: drop the file_name()
        // guard in cleanup_locked and this test fails.
        let temp_root = tempfile::tempdir().expect("temp root");
        // lock_path.parent().parent() == temp_root, which is NOT named `checkpoints`,
        // so the guard must refuse the sweep and the empty sibling must survive.
        let victim = temp_root.path().join("innocent-empty-sibling");
        fs::create_dir(&victim).expect("victim dir");
        let scope_dir = temp_root.path().join("scope");
        fs::create_dir(&scope_dir).expect("scope dir");
        let lock_path = scope_dir.join("checkpoint.lock");
        let mut store = CheckpointStore::with_lock_path(lock_path, CHECKPOINT_LOCK_TIMEOUT);
        store.cleanup_locked(None).expect("cleanup");
        assert!(
            victim.exists(),
            "cleanup must not sweep empty dirs outside a `checkpoints` root"
        );
    }

    #[test]
    fn interrupted_run_cleanup_expires_only_old_unpublished_checkpoint_artifacts() {
        let (mut store, _storage) = checkpoint_store();
        let old = filetime::FileTime::from_unix_time(
            (current_timestamp() - NAMED_CHECKPOINT_RETENTION_SECS - 60) as i64,
            0,
        );
        let create = |name: &str, artifact: &str, aged: bool| {
            let dir = store
                .durable_checkpoint_dir(DEFAULT_SESSION_ID, name)
                .unwrap();
            fs::create_dir_all(&dir).unwrap();
            let file = dir.join(artifact);
            fs::write(&file, "written before first publication").unwrap();
            if aged {
                filetime::set_file_mtime(file, old).unwrap();
                filetime::set_file_mtime(&dir, old).unwrap();
            }
            dir
        };
        let expired = create("expired", "file_1_0_2.blob", true);
        let fresh = create("fresh", "file_2_0_3.blob", false);
        let unreadable_metadata = create("not-absent", "meta.json", true);
        let unrelated = create("unrelated", "not-a-checkpoint-artifact", true);
        let replaced = create("interrupted.aft-replaced", "file_1_0_2.blob", true);
        #[cfg(unix)]
        let broken_metadata = {
            let dir = create("broken-metadata", "file_1_0_2.blob", true);
            std::os::unix::fs::symlink("missing", dir.join("meta.json")).unwrap();
            filetime::set_file_mtime(&dir, old).unwrap();
            dir
        };

        store.cleanup();

        assert!(!expired.exists());
        for preserved in [fresh, unreadable_metadata, unrelated, replaced] {
            assert!(preserved.is_dir(), "{} was swept", preserved.display());
        }
        #[cfg(unix)]
        assert!(broken_metadata.is_dir());
    }

    #[test]
    fn interrupted_run_cleanup_defers_to_a_different_projects_checkpoint_writer() {
        let (mut sweeper, storage) = checkpoint_store();
        let mut writer = CheckpointStore::with_lock_path(
            storage
                .path()
                .join("checkpoints/other-project/checkpoint.lock"),
            CHECKPOINT_LOCK_TIMEOUT,
        );
        writer.set_storage_dir_for_harness(
            storage.path().to_path_buf(),
            crate::harness::Harness::Opencode,
        );
        let namespace = writer.durable_checkpoints_dir().unwrap();
        assert_eq!(sweeper.durable_checkpoints_dir().as_ref(), Some(&namespace));
        assert_ne!(sweeper.lock_path, writer.lock_path);
        let project_lock = writer.acquire_mutation_lock(None).unwrap();
        let namespace_lock = lock_durable_checkpoint_writer(&namespace).unwrap();
        let dir = writer
            .durable_checkpoint_dir(DEFAULT_SESSION_ID, "interrupted")
            .unwrap();
        fs::create_dir_all(&dir).unwrap();
        let blob = dir.join("file_1_0_1.blob");
        fs::write(&blob, "partial checkpoint").unwrap();
        let old = filetime::FileTime::from_unix_time(
            (current_timestamp() - NAMED_CHECKPOINT_RETENTION_SECS - 60) as i64,
            0,
        );
        filetime::set_file_mtime(blob, old).unwrap();
        filetime::set_file_mtime(&dir, old).unwrap();

        let mutation_lock = sweeper.acquire_mutation_lock(None).unwrap();
        assert!(
            !sweeper.cleanup_locked(None).unwrap(),
            "the sweep should not wait for a different project's writer"
        );
        assert!(dir.is_dir());
        drop(mutation_lock);
        drop(namespace_lock);
        drop(project_lock);
        sweeper.cleanup();
        assert!(!dir.exists());
    }

    #[cfg(unix)]
    #[test]
    fn checkpoint_sweep_boundary_missing_root_is_quiet_but_other_errors_warn() {
        let storage = tempfile::tempdir().unwrap();
        let missing = storage.path().join("checkpoints");
        let (_, lines) = crate::logging::capture_log_lines(|| {
            sweep_expired_durable_checkpoints(&missing, 0);
        });
        assert!(lines.is_empty(), "{lines:?}");

        let loop_path = storage.path().join("loop");
        std::os::unix::fs::symlink(&loop_path, &loop_path).unwrap();
        let error = fs::metadata(&loop_path).unwrap_err();
        assert_ne!(error.kind(), io::ErrorKind::NotFound);
        let (_, lines) = crate::logging::capture_log_lines(|| {
            sweep_expired_durable_checkpoints(&loop_path, 0);
        });
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(
            lines[0],
            format!(
                "WARN cannot establish filesystem boundary for checkpoint sweep {}",
                loop_path.display()
            )
        );
    }

    #[test]
    fn cleanup_sweeps_durable_checkpoints_older_than_fourteen_days() {
        let (path, _files) = temp_file("durable-gc.txt", "original");
        let backup_store = BackupStore::new();
        let (mut store, _storage) = checkpoint_store();
        let info = store
            .create(
                DEFAULT_SESSION_ID,
                "expired-durable",
                vec![path],
                &backup_store,
            )
            .unwrap();
        let durable_path = info.storage_path.unwrap();
        let meta_path = durable_path.join("meta.json");
        let mut meta: DiskCheckpointMeta =
            serde_json::from_slice(&fs::read(&meta_path).unwrap()).unwrap();
        meta.created_at = current_timestamp()
            .saturating_sub(NAMED_CHECKPOINT_RETENTION_SECS)
            .saturating_sub(1);
        fs::write(&meta_path, serde_json::to_vec_pretty(&meta).unwrap()).unwrap();

        store.cleanup();
        assert!(
            !durable_path.exists(),
            "fourteen-day cleanup must remove the durable checkpoint directory"
        );
    }

    #[test]
    fn agent_checkpoints_do_not_wait_for_another_agent_lock() {
        let (path, _files) = temp_file("independent-agent-checkpoints.txt", "content");
        let storage = tempfile::tempdir().unwrap();
        let holder = CheckpointStore::for_portable_history(storage.path().to_owned(), "agent");
        let mut other = CheckpointStore::for_portable_history(storage.path().to_owned(), "agent");
        other.lock_timeout = Duration::ZERO;
        let held = holder.acquire_mutation_lock(Some("agent-a")).unwrap();
        assert!(other
            .try_copy_checkpoint_fence("agent-a")
            .unwrap()
            .is_none());
        assert!(other
            .try_copy_checkpoint_fence("agent-b")
            .unwrap()
            .is_some());
        assert!(other.list("agent-b").unwrap().is_empty());
        other
            .create_for_files("agent-b", "saved", vec![path])
            .unwrap();
        assert_eq!(other.list("agent-b").unwrap()[0].name, "saved");
        drop(held);
    }

    #[test]
    fn agent_checkpoints_expire_on_a_later_maintenance_pass() {
        let (path, _files) = temp_file("agent-checkpoint-gc.txt", "content");
        let storage = tempfile::tempdir().unwrap();
        let mut store = CheckpointStore::for_portable_history(storage.path().to_owned(), "agent");
        let durable = store
            .create_for_files("agent-1", "saved", vec![path])
            .unwrap()
            .storage_path
            .unwrap();
        CheckpointStore::sweep_agent_storage(storage.path());
        assert!(durable.is_dir(), "a fresh checkpoint survives maintenance");
        let meta = durable.join("meta.json");
        let mut value: DiskCheckpointMeta =
            serde_json::from_slice(&fs::read(&meta).unwrap()).unwrap();
        value.created_at = current_timestamp() - NAMED_CHECKPOINT_RETENTION_SECS;
        fs::write(&meta, serde_json::to_vec(&value).unwrap()).unwrap();
        let held = store.try_copy_checkpoint_fence("agent-1").unwrap().unwrap();
        CheckpointStore::sweep_agent_storage(storage.path());
        assert!(durable.is_dir(), "maintenance leaves a locked agent alone");
        drop(held);
        CheckpointStore::sweep_agent_storage(storage.path());
        assert!(
            !durable.exists(),
            "a later pass expires the same checkpoint"
        );
    }

    #[test]
    fn durable_hydration_fails_when_a_referenced_blob_is_missing() {
        let (path, _files) = temp_file("hydration-control.txt", "original");
        let backup_store = BackupStore::new();
        let (mut first, storage) = checkpoint_store();
        let info = first
            .create(
                DEFAULT_SESSION_ID,
                "hydration-control",
                vec![path],
                &backup_store,
            )
            .unwrap();
        let durable_path = info.storage_path.unwrap();
        let meta: DiskCheckpointMeta =
            serde_json::from_slice(&fs::read(durable_path.join("meta.json")).unwrap()).unwrap();
        fs::remove_file(durable_path.join(&meta.files[0].blob)).unwrap();
        drop(first);

        let mut restarted = fresh_checkpoint_store(storage.path());
        let error = restarted.list(DEFAULT_SESSION_ID).unwrap_err();
        match error {
            AftError::IoError { message, .. } => {
                assert!(message.contains("failed to read durable checkpoint blob"));
            }
            other => panic!("expected durable hydration I/O error, got {other:?}"),
        }
    }

    #[test]
    fn binding_the_harness_keeps_the_newer_of_two_same_name_checkpoints() {
        let storage = tempfile::tempdir().unwrap();
        let (older_file, _older_dir) = temp_file("older.txt", "older");
        let (newer_file, _newer_dir) = temp_file("newer.txt", "newer");
        let backup_store = BackupStore::new();

        // `<storage>/opencode/checkpoints` already holds `snap` (older.txt).
        let mut harness_store = fresh_checkpoint_store(storage.path());
        harness_store
            .create(
                DEFAULT_SESSION_ID,
                "snap",
                vec![older_file.clone()],
                &backup_store,
            )
            .unwrap();
        drop(harness_store);

        // A store that has not been configured yet saves a newer `snap`
        // (newer.txt) under `<storage>/unbound/checkpoints`.
        let mut store = CheckpointStore::unbound_in_for_test(storage.path());
        store
            .create(
                DEFAULT_SESSION_ID,
                "snap",
                vec![newer_file.clone()],
                &backup_store,
            )
            .unwrap();
        store.set_storage_dir_for_harness(
            storage.path().to_path_buf(),
            crate::harness::Harness::Opencode,
        );

        fs::write(&older_file, "older changed").unwrap();
        fs::write(&newer_file, "newer changed").unwrap();
        let info = store.restore(DEFAULT_SESSION_ID, "snap").unwrap();
        assert_eq!(info.file_count, 1);
        assert_eq!(fs::read_to_string(&newer_file).unwrap(), "newer");
        assert_eq!(fs::read_to_string(&older_file).unwrap(), "older changed");
    }

    #[test]
    fn binding_the_harness_keeps_a_newer_harness_checkpoint_over_an_older_unbound_one() {
        let storage = tempfile::tempdir().unwrap();
        let (older_file, _older_dir) = temp_file("older.txt", "older");
        let (newer_file, _newer_dir) = temp_file("newer.txt", "newer");
        let backup_store = BackupStore::new();

        let mut store = CheckpointStore::unbound_in_for_test(storage.path());
        store
            .create(
                DEFAULT_SESSION_ID,
                "snap",
                vec![older_file.clone()],
                &backup_store,
            )
            .unwrap();
        let mut harness_store = fresh_checkpoint_store(storage.path());
        harness_store
            .create(
                DEFAULT_SESSION_ID,
                "snap",
                vec![newer_file.clone()],
                &backup_store,
            )
            .unwrap();
        drop(harness_store);
        store.set_storage_dir_for_harness(
            storage.path().to_path_buf(),
            crate::harness::Harness::Opencode,
        );

        fs::write(&older_file, "older changed").unwrap();
        fs::write(&newer_file, "newer changed").unwrap();
        store.restore(DEFAULT_SESSION_ID, "snap").unwrap();
        assert_eq!(fs::read_to_string(&newer_file).unwrap(), "newer");
        assert_eq!(fs::read_to_string(&older_file).unwrap(), "older changed");
    }

    #[test]
    fn restore_reports_files_that_already_matched_the_checkpoint() {
        let (edited, _edited_dir) = temp_file("edited.txt", "original");
        let (untouched, _untouched_dir) = temp_file("untouched.txt", "same");
        let backup_store = BackupStore::new();
        let (mut store, _store_dir) = checkpoint_store();
        store
            .create(
                DEFAULT_SESSION_ID,
                "snap",
                vec![edited.clone(), untouched.clone()],
                &backup_store,
            )
            .unwrap();

        fs::write(&edited, "changed").unwrap();
        let info = store.restore(DEFAULT_SESSION_ID, "snap").unwrap();
        let mut expected_paths = vec![edited.clone(), untouched.clone()];
        expected_paths.sort();
        assert_eq!(info.paths, expected_paths);
        assert_eq!(info.unchanged, vec![untouched.clone()]);
        assert_eq!(fs::read_to_string(&edited).unwrap(), "original");
        assert_eq!(
            store
                .file_paths(
                    DEFAULT_SESSION_ID,
                    info.pre_restore_checkpoint.as_deref().unwrap()
                )
                .unwrap(),
            [edited],
        );

        let again = store.restore(DEFAULT_SESSION_ID, "snap").unwrap();
        assert_eq!(again.unchanged, expected_paths);
        assert!(again.pre_restore_checkpoint.is_none());
        assert_eq!(store.list(DEFAULT_SESSION_ID).unwrap().len(), 2);
    }

    #[test]
    fn restore_refuses_to_change_any_file_when_the_automatic_checkpoint_write_fails() {
        let (first, _first_dir) = temp_file("first.txt", "original");
        let (second, _second_dir) = temp_file("second.txt", "original");
        let (mut store, storage) = checkpoint_store();
        store
            .create_for_files(
                DEFAULT_SESSION_ID,
                "snap",
                vec![first.clone(), second.clone()],
            )
            .unwrap();
        for path in [&first, &second] {
            fs::write(path, "newer").unwrap();
        }

        CHECKPOINT_FAIL_METADATA_WRITE.with(|fail| fail.set(true));
        let result = store.restore(DEFAULT_SESSION_ID, "snap");
        CHECKPOINT_FAIL_METADATA_WRITE.with(|fail| fail.set(false));
        let error = result.unwrap_err().to_string();
        assert!(
            error.contains("failed to write durable checkpoint metadata"),
            "{error}"
        );
        for path in [&first, &second] {
            assert_eq!(fs::read_to_string(path).unwrap(), "newer");
        }
        let listed = fresh_checkpoint_store(storage.path())
            .list(DEFAULT_SESSION_ID)
            .unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "snap");
    }

    fn checkpoint_dir_with_meta(parent: &Path, name: &str, marker: &str) -> PathBuf {
        let dir = parent.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("meta.json"), marker).unwrap();
        dir
    }

    #[test]
    fn replacing_a_checkpoint_dir_keeps_the_original_when_the_move_into_place_fails() {
        let root = tempfile::tempdir().unwrap();
        let source = checkpoint_dir_with_meta(&root.path().join("unbound"), "snap", "newer");
        let target = checkpoint_dir_with_meta(&root.path().join("harness"), "snap", "older");

        let result = replace_checkpoint_dir_with(&source, &target, |from, to| {
            if from == source.as_path() {
                Err(io::Error::other("injected failure moving the newer copy"))
            } else {
                fs::rename(from, to)
            }
        });

        assert!(result.is_err());
        assert_eq!(
            fs::read_to_string(target.join("meta.json")).unwrap(),
            "older"
        );
        assert!(!replaced_checkpoint_path(&target).exists());
        assert_eq!(
            fs::read_to_string(source.join("meta.json")).unwrap(),
            "newer"
        );
    }

    #[test]
    fn replacing_a_checkpoint_dir_swaps_in_the_new_copy_and_drops_the_old_one() {
        let root = tempfile::tempdir().unwrap();
        let source = checkpoint_dir_with_meta(&root.path().join("unbound"), "snap", "newer");
        let target = checkpoint_dir_with_meta(&root.path().join("harness"), "snap", "older");

        replace_checkpoint_dir(&source, &target).unwrap();

        assert_eq!(
            fs::read_to_string(target.join("meta.json")).unwrap(),
            "newer"
        );
        assert!(!replaced_checkpoint_path(&target).exists());
        assert!(!source.exists());
    }

    #[test]
    fn hydration_puts_back_a_checkpoint_a_crash_left_moved_aside() {
        let (file, _file_dir) = temp_file("aside.txt", "original");
        let backup_store = BackupStore::new();
        let (mut store, _store_dir) = checkpoint_store();
        let info = store
            .create(
                DEFAULT_SESSION_ID,
                "snap",
                vec![file.clone()],
                &backup_store,
            )
            .unwrap();
        // A crash between moving the old copy aside and moving the new copy
        // into place leaves only `snap.aft-replaced`.
        let checkpoint_dir = info.storage_path.unwrap();
        fs::rename(&checkpoint_dir, replaced_checkpoint_path(&checkpoint_dir)).unwrap();

        fs::write(&file, "changed").unwrap();
        let restored = store.restore(DEFAULT_SESSION_ID, "snap").unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "original");
        assert!(!replaced_checkpoint_path(&checkpoint_dir).exists());
        let names = store
            .list(DEFAULT_SESSION_ID)
            .unwrap()
            .into_iter()
            .map(|info| info.name)
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            [restored.pre_restore_checkpoint.unwrap(), "snap".to_string()]
        );
    }

    #[test]
    fn checkpoint_names_with_the_reserved_suffix_are_refused() {
        let (file, _file_dir) = temp_file("reserved.txt", "x");
        let (mut store, _store_dir) = checkpoint_store();
        let error = store
            .create(
                DEFAULT_SESSION_ID,
                "snap.aft-replaced",
                vec![file],
                &BackupStore::new(),
            )
            .unwrap_err();
        assert!(error.to_string().contains("reserved"), "{error}");
    }

    #[test]
    fn overwrite_existing_name() {
        let (path, _dir) = temp_file("cp_overwrite.txt", "v1");
        let backup_store = BackupStore::new();
        let (mut store, _store_dir) = checkpoint_store();

        store
            .create(DEFAULT_SESSION_ID, "dup", vec![path.clone()], &backup_store)
            .unwrap();
        fs::write(&path, "v2").unwrap();
        store
            .create(DEFAULT_SESSION_ID, "dup", vec![path.clone()], &backup_store)
            .unwrap();

        // Restore should give v2 (the overwritten checkpoint)
        fs::write(&path, "v3").unwrap();
        store.restore(DEFAULT_SESSION_ID, "dup").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "v2");
    }

    #[test]
    fn list_returns_metadata_scoped_to_session() {
        let (path, _dir) = temp_file("cp_list.txt", "data");
        let backup_store = BackupStore::new();
        let (mut store, _store_dir) = checkpoint_store();

        store
            .create(DEFAULT_SESSION_ID, "a", vec![path.clone()], &backup_store)
            .unwrap();
        store
            .create(DEFAULT_SESSION_ID, "b", vec![path.clone()], &backup_store)
            .unwrap();
        store
            .create("other_session", "c", vec![path.clone()], &backup_store)
            .unwrap();

        let default_list = store.list(DEFAULT_SESSION_ID).unwrap();
        assert_eq!(default_list.len(), 2);
        let names: Vec<&str> = default_list.iter().map(|i| i.name.as_str()).collect();
        assert!(names.contains(&"a"));
        assert!(names.contains(&"b"));

        let other_list = store.list("other_session").unwrap();
        assert_eq!(other_list.len(), 1);
        assert_eq!(other_list[0].name, "c");
    }

    #[test]
    fn sessions_isolate_checkpoint_names() {
        // Same checkpoint name in two sessions does not collide on restore.
        let (path_a, _dir_a) = temp_file("cp_isolated_a.txt", "a-original");
        let (path_b, _dir_b) = temp_file("cp_isolated_b.txt", "b-original");
        let backup_store = BackupStore::new();
        let (mut store, _store_dir) = checkpoint_store();

        // Both sessions create a checkpoint with the same name but different files.
        store
            .create("session_a", "snap", vec![path_a.clone()], &backup_store)
            .unwrap();
        store
            .create("session_b", "snap", vec![path_b.clone()], &backup_store)
            .unwrap();

        fs::write(&path_a, "a-modified").unwrap();
        fs::write(&path_b, "b-modified").unwrap();

        // Restoring session A's "snap" only touches path_a.
        store.restore("session_a", "snap").unwrap();
        assert_eq!(fs::read_to_string(&path_a).unwrap(), "a-original");
        assert_eq!(fs::read_to_string(&path_b).unwrap(), "b-modified");

        // Restoring session B's "snap" only touches path_b.
        fs::write(&path_a, "a-modified").unwrap();
        store.restore("session_b", "snap").unwrap();
        assert_eq!(fs::read_to_string(&path_a).unwrap(), "a-modified");
        assert_eq!(fs::read_to_string(&path_b).unwrap(), "b-original");
    }

    #[test]
    fn checkpoint_lock_scope_stays_after_release() {
        let dir = tempfile::tempdir().unwrap();
        let scope_dir = dir.path().join("checkpoints").join("project-scope");
        let lock_path = scope_dir.join("checkpoint.lock");
        let path = dir.path().join("checkpoint.txt");
        fs::write(&path, "data").unwrap();
        let backup_store = BackupStore::new();
        let mut store = CheckpointStore::with_lock_path(lock_path.clone(), CHECKPOINT_LOCK_TIMEOUT);

        store
            .create(DEFAULT_SESSION_ID, "released", vec![path], &backup_store)
            .unwrap();

        // Blocked acquirers poll for the lock file inside this directory, so a
        // release must not remove it; empty scopes are reaped by cleanup.
        assert!(scope_dir.is_dir(), "released lock scope must stay");
        assert!(!lock_path.exists(), "the lock file itself is released");
    }

    /// Reproduces issue #342: a holder releases while several waiters are
    /// blocked on the same scope. When the release removed the scope
    /// directory, one waiter's lock-file creation failed with NotFound
    /// (20 of 20 trials failed with five waiters). Every waiter must acquire.
    #[test]
    fn every_waiter_acquires_after_a_contended_release() {
        for _ in 0..3 {
            let dir = tempfile::tempdir().unwrap();
            let lock_path = dir
                .path()
                .join("checkpoints")
                .join("scope")
                .join("checkpoint.lock");
            let holder =
                CheckpointStore::with_lock_path(lock_path.clone(), CHECKPOINT_LOCK_TIMEOUT);
            let held = holder.acquire_mutation_lock(None).unwrap();
            let waiters: Vec<_> = (0..5)
                .map(|_| {
                    let path = lock_path.clone();
                    std::thread::spawn(move || {
                        let store = CheckpointStore::with_lock_path(path, CHECKPOINT_LOCK_TIMEOUT);
                        store.acquire_mutation_lock(None).map(|guard| {
                            std::thread::sleep(Duration::from_millis(50));
                            drop(guard);
                        })
                    })
                })
                .collect();
            std::thread::sleep(Duration::from_millis(150));
            drop(held);
            for waiter in waiters {
                if let Err(error) = waiter.join().unwrap() {
                    panic!("a waiter lost the contended release: {error:?}");
                }
            }
        }
    }

    #[test]
    fn cleanup_removes_expired_across_sessions() {
        let (path, _dir) = temp_file("cp_cleanup.txt", "data");
        let backup_store = BackupStore::new();
        let (mut store, _store_dir) = checkpoint_store();

        store
            .create(
                DEFAULT_SESSION_ID,
                "recent",
                vec![path.clone()],
                &backup_store,
            )
            .unwrap();

        // Manually insert an expired checkpoint in another session.
        store
            .checkpoints
            .entry("other".to_string())
            .or_default()
            .insert(
                "old".to_string(),
                Checkpoint {
                    pending_purge: Vec::new(),
                    imported_guards: HashMap::new(),
                    link_targets: HashMap::new(),
                    name: "old".to_string(),
                    file_contents: HashMap::new(),
                    created_at: 1000, // far in the past
                    created_order: 1000,
                    automatic: false,
                    automatic_storage: false,
                },
            );

        assert_eq!(store.total_count(), 2);
        store.cleanup();
        assert_eq!(store.total_count(), 1);
        assert_eq!(store.list(DEFAULT_SESSION_ID).unwrap()[0].name, "recent");
        assert!(store.list("other").unwrap().is_empty());
    }

    #[test]
    fn cleanup_sweeps_empty_scope_dirs_but_keeps_live_lock_scope() {
        let dir = tempfile::tempdir().unwrap();
        let checkpoints_root = dir.path().join("checkpoints");
        let empty_a = checkpoints_root.join("empty-a");
        let empty_b = checkpoints_root.join("empty-b");
        let live_scope = checkpoints_root.join("live-scope");
        fs::create_dir_all(&empty_a).unwrap();
        fs::create_dir_all(&empty_b).unwrap();
        fs::create_dir_all(&live_scope).unwrap();
        fs::write(live_scope.join("checkpoint.lock"), "live lock").unwrap();

        let lock_path = checkpoints_root
            .join("current-scope")
            .join("checkpoint.lock");
        let mut store = CheckpointStore::with_lock_path(lock_path, CHECKPOINT_LOCK_TIMEOUT);
        store.cleanup();

        assert!(!empty_a.exists());
        assert!(!empty_b.exists());
        assert!(live_scope.is_dir());
        assert!(live_scope.join("checkpoint.lock").is_file());
    }

    #[test]
    fn cleanup_ignores_non_empty_scope_dir_removal_failure() {
        let dir = tempfile::tempdir().unwrap();
        let checkpoints_root = dir.path().join("checkpoints");
        let scope_dir = checkpoints_root.join("racing-scope");
        fs::create_dir_all(&scope_dir).unwrap();
        // Model the post-race state where a concurrent lock acquisition adds
        // this file after the root readdir but before remove_dir.
        fs::write(scope_dir.join("checkpoint.lock"), "lock appeared").unwrap();

        let lock_path = checkpoints_root
            .join("current-scope")
            .join("checkpoint.lock");
        let mut store = CheckpointStore::with_lock_path(lock_path, CHECKPOINT_LOCK_TIMEOUT);
        store.cleanup();

        assert!(scope_dir.is_dir());
        assert!(scope_dir.join("checkpoint.lock").is_file());
    }

    #[test]
    fn restore_nonexistent_returns_error() {
        let (mut store, _store_dir) = checkpoint_store();
        let result = store.restore(DEFAULT_SESSION_ID, "nope");
        assert!(result.is_err());
        match result.unwrap_err() {
            AftError::CheckpointNotFound { name } => {
                assert_eq!(name, "nope");
            }
            other => panic!("expected CheckpointNotFound, got: {:?}", other),
        }
    }

    #[test]
    fn restore_nonexistent_in_other_session_returns_error() {
        // A "snap" that exists in session A must NOT be visible from session B.
        let (path, _dir) = temp_file("cp_cross_session.txt", "data");
        let backup_store = BackupStore::new();
        let (mut store, _store_dir) = checkpoint_store();
        store
            .create("session_a", "only_a", vec![path], &backup_store)
            .unwrap();
        assert!(store.restore("session_b", "only_a").is_err());
    }

    #[test]
    fn create_skips_missing_files_from_backup_tracked_set() {
        // Simulate the reported issue #15-follow-up: an agent deletes a
        // previously-edited file, then calls checkpoint with no explicit
        // file list. Before the fix, the stale backup-tracked entry caused
        // the whole checkpoint to fail on the missing path. Now the checkpoint
        // succeeds with the readable file and reports the skipped one.
        let (readable, _readable_dir) = temp_file("cp_skip_readable.txt", "still_here");
        let (deleted, _deleted_dir) = temp_file("cp_skip_deleted.txt", "about_to_vanish");

        // Backup store canonicalizes keys, so the skipped path in the
        // checkpoint result is the canonical form, not the raw temp path.
        let deleted_canonical = fs::canonicalize(&deleted).unwrap();

        let mut backup_store = BackupStore::new();
        backup_store
            .snapshot(DEFAULT_SESSION_ID, &readable, "auto")
            .unwrap();
        backup_store
            .snapshot(DEFAULT_SESSION_ID, &deleted, "auto")
            .unwrap();

        fs::remove_file(&deleted).unwrap();

        let (mut store, _store_dir) = checkpoint_store();
        let info = store
            .create(DEFAULT_SESSION_ID, "partial", vec![], &backup_store)
            .expect("checkpoint should succeed despite one missing file");
        assert_eq!(info.file_count, 1);
        assert_eq!(info.skipped.len(), 1);
        assert_eq!(info.skipped[0].0, deleted_canonical);
        assert!(!info.skipped[0].1.is_empty());
    }

    #[test]
    fn create_with_explicit_single_missing_file_errors() {
        // When the caller names a single file explicitly and it can't be read,
        // fail loudly — an empty checkpoint isn't what the caller asked for.
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("cp_explicit_missing_does_not_exist.txt");

        let backup_store = BackupStore::new();
        let (mut store, _store_dir) = checkpoint_store();
        let result = store.create(
            DEFAULT_SESSION_ID,
            "explicit",
            vec![missing.clone()],
            &backup_store,
        );

        assert!(result.is_err());
        match result.unwrap_err() {
            AftError::FileNotFound { path } => {
                assert!(path.contains(&missing.display().to_string()));
            }
            other => panic!("expected FileNotFound, got: {:?}", other),
        }
    }

    #[test]
    fn create_with_explicit_mixed_files_keeps_readable_and_reports_skipped() {
        // Explicit file list with one readable + one missing: keep the
        // readable one in the checkpoint, report the missing one under
        // `skipped` instead of failing outright.
        let (good, _good_dir) = temp_file("cp_mixed_good.txt", "ok");
        let missing_dir = tempfile::tempdir().unwrap();
        let missing = missing_dir.path().join("cp_mixed_missing.txt");

        let backup_store = BackupStore::new();
        let (mut store, _store_dir) = checkpoint_store();
        let info = store
            .create(
                DEFAULT_SESSION_ID,
                "mixed",
                vec![good.clone(), missing.clone()],
                &backup_store,
            )
            .expect("mixed checkpoint should succeed when any file is readable");
        assert_eq!(info.file_count, 1);
        assert_eq!(info.skipped.len(), 1);
        assert_eq!(info.skipped[0].0, missing);
    }

    #[test]
    fn create_with_empty_files_uses_backup_tracked() {
        let (path, _dir) = temp_file("cp_tracked.txt", "tracked_content");
        let mut backup_store = BackupStore::new();
        backup_store
            .snapshot(DEFAULT_SESSION_ID, &path, "auto")
            .unwrap();

        let (mut store, _store_dir) = checkpoint_store();
        let info = store
            .create(DEFAULT_SESSION_ID, "from_tracked", vec![], &backup_store)
            .unwrap();
        assert!(info.file_count >= 1);

        // Modify and restore
        fs::write(&path, "modified").unwrap();
        store.restore(DEFAULT_SESSION_ID, "from_tracked").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "tracked_content");
    }

    fn assert_incomplete_backup_discovery_preserves_checkpoint(expired: bool) {
        let storage = tempfile::tempdir().unwrap();
        let path = storage.path().join("tracked.txt");
        fs::write(&path, b"restore me").unwrap();
        let mut backup = BackupStore::new();
        backup.set_storage_dir(storage.path().join("backup"));
        backup
            .snapshot(DEFAULT_SESSION_ID, &path, "before edit")
            .unwrap();
        let checkpoint_storage = storage.path().join("checkpoints");
        let mut checkpoints = fresh_checkpoint_store(&checkpoint_storage);
        checkpoints
            .create(DEFAULT_SESSION_ID, "useful", vec![path.clone()], &backup)
            .unwrap();
        fs::write(&path, b"changed").unwrap();
        backup.release_memory();
        if expired {
            backup.expire_discovery_for_tests();
        } else {
            backup.set_discovery_entry_limit_for_tests(0);
        }
        let error = checkpoints
            .create(DEFAULT_SESSION_ID, "useful", vec![], &backup)
            .unwrap_err();
        assert!(matches!(error, AftError::IoError { .. }), "{error:?}");
        assert!(
            error
                .to_string()
                .contains(if expired { "deadline" } else { "entry limit" }),
            "{error}"
        );
        drop(checkpoints);
        let mut restarted = fresh_checkpoint_store(&checkpoint_storage);
        let restored = restarted.restore(DEFAULT_SESSION_ID, "useful").unwrap();
        assert_eq!(restored.file_count, 1);
        assert_eq!(fs::read(&path).unwrap(), b"restore me");
    }

    #[test]
    fn backup_checkpoint_discovery_cap_preserves_existing_checkpoint() {
        assert_incomplete_backup_discovery_preserves_checkpoint(false);
    }

    #[test]
    fn backup_checkpoint_discovery_deadline_preserves_existing_checkpoint() {
        assert_incomplete_backup_discovery_preserves_checkpoint(true);
    }

    #[test]
    fn backup_memory_checkpoints_find_released_and_restarted_backup_paths() {
        let storage = tempfile::tempdir().unwrap();
        let path = storage.path().join("binary.bin");
        let bytes = [0, 255, 128, b'\r', b'\n'];
        for restart in [false, true] {
            fs::write(&path, bytes).unwrap();
            let backup_storage = storage.path().join("backup");
            let mut backup = BackupStore::new();
            backup.set_storage_dir(backup_storage.clone());
            backup
                .snapshot(DEFAULT_SESSION_ID, &path, "tracked")
                .unwrap();
            backup.release_memory();
            if restart {
                backup = BackupStore::new();
                backup.set_storage_dir(backup_storage);
            }
            let checkpoint_storage = storage.path().join(format!("checkpoint-{restart}"));
            let mut checkpoints = fresh_checkpoint_store(&checkpoint_storage);
            let info = checkpoints
                .create(DEFAULT_SESSION_ID, "tracked", vec![], &backup)
                .unwrap();
            assert_eq!(info.file_count, 1);
            fs::write(&path, b"changed").unwrap();
            drop(checkpoints);
            let mut restarted = fresh_checkpoint_store(&checkpoint_storage);
            restarted.restore(DEFAULT_SESSION_ID, "tracked").unwrap();
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
    }

    #[test]
    fn restore_recreates_missing_parent_directories() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("deeper").join("file.txt");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "original nested content").unwrap();

        let backup_store = BackupStore::new();
        let (mut store, _store_dir) = checkpoint_store();
        store
            .create(
                DEFAULT_SESSION_ID,
                "nested",
                vec![path.clone()],
                &backup_store,
            )
            .unwrap();

        fs::remove_dir_all(dir.path().join("nested")).unwrap();

        let info = store.restore(DEFAULT_SESSION_ID, "nested").unwrap();
        assert!(info.pre_restore_checkpoint.is_none());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "original nested content"
        );
    }

    #[cfg(unix)]
    #[test]
    fn checkpoint_restore_rolls_back_on_partial_failure() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path_a = dir.path().join("a.txt");
        let path_b = dir.path().join("b.txt");
        fs::write(&path_a, "checkpoint-a").unwrap();
        fs::write(&path_b, "checkpoint-b").unwrap();

        let backup_store = BackupStore::new();
        let (mut store, _store_dir) = checkpoint_store();
        store
            .create(
                DEFAULT_SESSION_ID,
                "partial_failure",
                vec![path_a.clone(), path_b.clone()],
                &backup_store,
            )
            .unwrap();

        fs::write(&path_a, "pre-restore-a").unwrap();
        fs::write(&path_b, "pre-restore-b").unwrap();
        let mut readonly = fs::metadata(&path_b).unwrap().permissions();
        readonly.set_mode(0o444);
        fs::set_permissions(&path_b, readonly).unwrap();

        let result = store.restore(DEFAULT_SESSION_ID, "partial_failure");
        let mut writable = fs::metadata(&path_b).unwrap().permissions();
        writable.set_mode(0o644);
        fs::set_permissions(&path_b, writable).unwrap();

        assert!(result.is_err(), "restore should surface write failure");
        assert_eq!(fs::read_to_string(&path_a).unwrap(), "pre-restore-a");
        assert_eq!(fs::read_to_string(&path_b).unwrap(), "pre-restore-b");
    }

    /// The last file can't be restored, so the ones before it are put back. The
    /// person has saved two of those by then.
    #[test]
    fn a_failed_restore_keeps_files_that_were_saved_after_it_wrote_them() {
        checkpoint_rollback_with_save(crate::edit::mutation::set_before_check, false);
    }

    #[test]
    fn last_moment_save_survives_checkpoint_rollback() {
        checkpoint_rollback_with_save(crate::edit::mutation::set_before_last_look, true);
    }

    fn checkpoint_rollback_with_save(
        set_hook: fn(&Path, Option<Arc<dyn Fn() + Send + Sync>>),
        skip_forward_look: bool,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let [existed, created, untouched] =
            ["a.txt", "b.txt", "c.txt"].map(|name| dir.path().join(name));
        for path in [&existed, &untouched] {
            fs::write(path, "before").unwrap();
        }
        // A file "folder" can't be restored, because restoring "folder/d.txt"
        // has made a folder of that name just before.
        let blocked = dir.path().join("folder");
        let nested = blocked.join("d.txt");
        let paths = [&existed, &created, &untouched, &nested, &blocked].map(PathBuf::clone);
        let checkpoint = Checkpoint {
            pending_purge: Vec::new(),
            imported_guards: HashMap::new(),
            link_targets: HashMap::new(),
            name: "saved-meanwhile".to_string(),
            file_contents: paths
                .iter()
                .map(|path| (path.clone(), checkpoint_file("checkpoint")))
                .collect(),
            created_at: current_timestamp(),
            created_order: current_timestamp_nanos(),
            automatic: false,
            automatic_storage: false,
        };
        for path in [&existed, &created] {
            let saved = path.clone();
            // The final-look hook also runs on the forward write. Simulate
            // the editor save only when the restore tries to roll it back.
            let skip = std::sync::atomic::AtomicBool::new(skip_forward_look);
            set_hook(
                path,
                Some(Arc::new(move || {
                    if !skip.swap(false, Ordering::SeqCst) {
                        fs::write(&saved, "saved meanwhile").unwrap()
                    }
                })),
            );
        }
        let error = restore_paths_atomically(&checkpoint, &paths, |_| Ok(()))
            .unwrap_err()
            .to_string();
        for path in [&existed, &created] {
            set_hook(path, None);
            assert_eq!(fs::read_to_string(path).unwrap(), "saved meanwhile");
        }
        assert_eq!(fs::read_to_string(&untouched).unwrap(), "before");
        assert!(!nested.exists());
        assert!(error.contains("rollback_succeeded: false"), "{error}");
        let left = "it no longer holds what the restore wrote, so it was left as it is";
        assert_eq!(error.matches(left).count(), 2, "{error}");
    }

    #[test]
    fn checkpoint_create_and_restore_use_mutation_lock() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("locks").join("checkpoint.lock");
        fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
        let mut store =
            CheckpointStore::with_lock_path(lock_path.clone(), Duration::from_millis(50));
        let backup_store = BackupStore::new();
        let path = dir.path().join("locked.txt");
        fs::write(&path, "original").unwrap();

        let held_lock =
            fs_lock::try_acquire(&lock_path, Duration::from_secs(1)).expect("hold checkpoint lock");
        let create_result = store.create(
            DEFAULT_SESSION_ID,
            "locked",
            vec![path.clone()],
            &backup_store,
        );
        assert!(matches!(create_result, Err(AftError::IoError { .. })));
        drop(held_lock);

        store
            .create(
                DEFAULT_SESSION_ID,
                "locked",
                vec![path.clone()],
                &backup_store,
            )
            .unwrap();
        fs::write(&path, "changed").unwrap();

        fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
        let held_lock =
            fs_lock::try_acquire(&lock_path, Duration::from_secs(1)).expect("hold checkpoint lock");
        let restore_result = store.restore(DEFAULT_SESSION_ID, "locked");
        assert!(matches!(restore_result, Err(AftError::IoError { .. })));
        drop(held_lock);

        store.restore(DEFAULT_SESSION_ID, "locked").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "original");
    }

    #[cfg(unix)]
    #[test]
    fn checkpoint_restore_preserves_regular_file_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mode.txt");
        fs::write(&path, "original").unwrap();
        let mut original_permissions = fs::metadata(&path).unwrap().permissions();
        original_permissions.set_mode(0o600);
        fs::set_permissions(&path, original_permissions).unwrap();

        let backup_store = BackupStore::new();
        let (mut store, _store_dir) = checkpoint_store();
        store
            .create(
                DEFAULT_SESSION_ID,
                "mode",
                vec![path.clone()],
                &backup_store,
            )
            .unwrap();

        fs::write(&path, "changed").unwrap();
        let mut changed_permissions = fs::metadata(&path).unwrap().permissions();
        changed_permissions.set_mode(0o644);
        fs::set_permissions(&path, changed_permissions).unwrap();

        store.restore(DEFAULT_SESSION_ID, "mode").unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "original");
        let restored_mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(restored_mode, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn checkpoint_restore_recreates_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.txt");
        let link = dir.path().join("link.txt");
        fs::write(&target, "target content").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let backup_store = BackupStore::new();
        let (mut store, _store_dir) = checkpoint_store();
        store
            .create(
                DEFAULT_SESSION_ID,
                "symlink",
                vec![link.clone()],
                &backup_store,
            )
            .unwrap();

        fs::remove_file(&link).unwrap();
        fs::write(&link, "plain file").unwrap();

        let restored = store.restore(DEFAULT_SESSION_ID, "symlink").unwrap();

        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read_link(&link).unwrap(), target);
        assert_eq!(fs::read_to_string(&link).unwrap(), "target content");

        let restored = store
            .restore(
                DEFAULT_SESSION_ID,
                &restored.pre_restore_checkpoint.unwrap(),
            )
            .unwrap();
        assert_eq!(fs::read_to_string(&link).unwrap(), "plain file");
        store
            .restore(
                DEFAULT_SESSION_ID,
                &restored.pre_restore_checkpoint.unwrap(),
            )
            .unwrap();
        assert_eq!(fs::read_link(&link).unwrap(), target);
        assert_eq!(fs::read_to_string(&target).unwrap(), "target content");
    }

    #[test]
    fn captured_regular_file_is_shared_by_checkpoint_and_backup() {
        let (path, _dir) = temp_file("shared-capture.txt", "original bytes");
        crate::backup::reset_capture_read_count(&path);
        let mut capture = CapturedRegularFile::read(&path).unwrap().unwrap();
        assert_eq!(crate::backup::capture_read_count(&path), 1);

        let checkpoint = CheckpointFile::from_captured(&path, &mut capture).unwrap();
        let mut backup = BackupStore::new();
        backup
            .snapshot_with_op_from_capture(
                DEFAULT_SESSION_ID,
                &path,
                "shared capture",
                Some("shared-op"),
                &capture,
            )
            .unwrap();

        let history = backup.try_history(DEFAULT_SESSION_ID, &path).unwrap();
        let CheckpointFileKind::Regular { bytes } = checkpoint.kind else {
            panic!("regular capture must create a regular checkpoint");
        };
        assert_eq!(bytes.as_ref(), b"original bytes");
        assert_eq!(
            history[0].content_bytes().unwrap().as_ref(),
            b"original bytes"
        );
        assert!(Arc::ptr_eq(&bytes, &history[0].content_bytes().unwrap()));
        assert_eq!(crate::backup::capture_read_count(&path), 1);
    }

    #[test]
    fn stale_capture_refreshes_before_checkpoint_and_backup() {
        let (path, _dir) = temp_file("stale-capture.txt", "old");
        crate::backup::reset_capture_read_count(&path);
        let mut capture = CapturedRegularFile::read(&path).unwrap().unwrap();
        fs::write(&path, "fresh disk truth").unwrap();

        let checkpoint = CheckpointFile::from_captured(&path, &mut capture).unwrap();
        let mut backup = BackupStore::new();
        backup
            .snapshot_with_op_from_capture(
                DEFAULT_SESSION_ID,
                &path,
                "freshened capture",
                Some("fresh-op"),
                &capture,
            )
            .unwrap();

        let history = backup.try_history(DEFAULT_SESSION_ID, &path).unwrap();
        let CheckpointFileKind::Regular { bytes } = checkpoint.kind else {
            panic!("regular capture must create a regular checkpoint");
        };
        assert_eq!(bytes.as_ref(), b"fresh disk truth");
        assert_eq!(
            history[0].content_bytes().unwrap().as_ref(),
            b"fresh disk truth"
        );
        assert!(Arc::ptr_eq(&bytes, &history[0].content_bytes().unwrap()));
        assert_eq!(crate::backup::capture_read_count(&path), 2);
    }

    #[test]
    fn checkpoint_restore_failure_removes_created_parent_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let missing_root = dir.path().join("created");
        let nested = missing_root.join("nested");
        let path_a = nested.join("a.txt");
        // Neither path exists when the restore snapshots the current state, so
        // both snapshots succeed and the restore starts writing. Restoring
        // `path_a` creates `nested` as its parent directory; restoring `path_b`
        // then fails because `path_b` is that same `nested`, now a directory,
        // and a regular file cannot be written over it. A directory that
        // already blocks a path would not do: the pre-restore snapshot refuses
        // it before anything is written, so no rollback would run at all.
        let path_b = nested.clone();

        let checkpoint = Checkpoint {
            pending_purge: Vec::new(),
            imported_guards: HashMap::new(),
            link_targets: HashMap::new(),
            name: "dir-cleanup".to_string(),
            file_contents: HashMap::from([
                (path_a.clone(), checkpoint_file("checkpoint-a")),
                (path_b.clone(), checkpoint_file("checkpoint-b")),
            ]),
            created_at: current_timestamp(),
            created_order: current_timestamp_nanos(),
            automatic: false,
            automatic_storage: false,
        };

        let result =
            restore_paths_atomically(&checkpoint, &[path_a.clone(), path_b.clone()], |_| Ok(()));

        assert!(
            result.is_err(),
            "restoring a regular file over a directory must fail"
        );
        assert!(!path_a.exists(), "restored file should be rolled back");
        assert!(
            !missing_root.exists(),
            "new parent directories should be removed on rollback"
        );
        assert!(
            dir.path().is_dir(),
            "a parent directory that existed before the restore remains"
        );
    }

    #[cfg(unix)]
    #[test]
    fn durable_checkpoints_are_owner_only_and_old_history_is_shielded_without_a_walk() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        // A world-readable storage directory: checkpoints must not rely on it.
        let storage = temp.path().join("storage");
        fs::create_dir(&storage).unwrap();
        fs::set_permissions(&storage, fs::Permissions::from_mode(0o755)).unwrap();
        let checkpoints_dir = storage.join("opencode").join("checkpoints");

        // A checkpoint left by an older version: 0755 directories, 0644 files.
        let old_dir = checkpoints_dir.join("old-session").join("old-checkpoint");
        fs::create_dir_all(&old_dir).unwrap();
        let old_blob = old_dir.join("file_1_0_0.blob");
        fs::write(&old_blob, "old secret").unwrap();
        fs::set_permissions(&old_blob, fs::Permissions::from_mode(0o644)).unwrap();
        for dir in [
            checkpoints_dir.as_path(),
            old_dir.parent().unwrap(),
            old_dir.as_path(),
        ] {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let source = temp.path().join("auth.json");
        fs::write(&source, "secret-token").unwrap();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o644)).unwrap();

        let backup_store = BackupStore::new();
        let mut store = fresh_checkpoint_store(&storage);
        let info = store
            .create(
                DEFAULT_SESSION_ID,
                "snap",
                vec![source.clone()],
                &backup_store,
            )
            .unwrap();
        let durable = info.storage_path.expect("durable checkpoint path");

        let mode_of =
            |path: &Path| fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777;
        let mut new_files = 0;
        for entry in fs::read_dir(&durable).unwrap() {
            let path = entry.unwrap().path();
            assert_eq!(
                mode_of(&path),
                0o600,
                "{} is not owner-only",
                path.display()
            );
            new_files += 1;
        }
        assert!(new_files >= 2, "expected a blob and meta.json");
        assert_eq!(mode_of(&durable), 0o700);
        assert_eq!(mode_of(durable.parent().unwrap()), 0o700);
        // The lock scope directory is also created by the store.
        assert_eq!(
            mode_of(&storage.join("checkpoints").join("test-project")),
            0o700
        );

        // The boundary shields old history without visiting every blob.
        assert_eq!(mode_of(&old_blob), 0o644);
        assert_eq!(mode_of(&old_dir), 0o755);
        assert_eq!(mode_of(&checkpoints_dir), 0o700);

        // Restore still gives the source its own recorded mode back.
        fs::write(&source, "changed").unwrap();
        store.restore(DEFAULT_SESSION_ID, "snap").unwrap();
        assert_eq!(fs::read_to_string(&source).unwrap(), "secret-token");
        assert_eq!(mode_of(&source), 0o644);
    }

    /// Every `file_*.blob` under a checkpoint directory, read back.
    fn blob_contents(checkpoint_dir: &Path) -> Vec<String> {
        let mut contents = fs::read_dir(checkpoint_dir)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.path())
                    .filter(|path| {
                        path.file_name()
                            .and_then(|name| name.to_str())
                            .is_some_and(|name| {
                                name.starts_with("file_") && name.ends_with(".blob")
                            })
                    })
                    .map(|path| fs::read_to_string(path).unwrap())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        contents.sort();
        contents
    }

    #[test]
    fn purge_paths_preserves_checkpoint_on_rewrite_failure() {
        let storage = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let secret = project.path().join("secret.env");
        let keep = project.path().join("keep.txt");
        fs::write(&secret, "secret").unwrap();
        fs::write(&keep, "keep").unwrap();
        let mut store = fresh_checkpoint_store(storage.path());
        store
            .create_for_files("s1", "both", vec![secret.clone(), keep.clone()])
            .unwrap();
        let directory = store.durable_checkpoint_dir("s1", "both").unwrap();
        let metadata = fs::read(directory.join("meta.json")).unwrap();
        CHECKPOINT_FAIL_METADATA_WRITE.with(|fail| fail.set(true));
        let report = store.purge_paths("s1", &|path| path == secret).unwrap();
        assert_eq!(report.failures.len(), 1, "{report:?}");
        assert_eq!(report.failures[0].0, "both");
        assert!(report.failures[0]
            .1
            .contains("injected checkpoint metadata write failure"));
        assert!(report.pruned.is_empty(), "{report:?}");
        assert!(report.dropped.is_empty(), "{report:?}");
        assert_eq!(fs::read(directory.join("meta.json")).unwrap(), metadata);
        for mut recoverable in [store, fresh_checkpoint_store(storage.path())] {
            assert_eq!(recoverable.list("s1").unwrap()[0].file_count, 2);
            fs::write(&secret, "changed").unwrap();
            fs::write(&keep, "changed").unwrap();
            recoverable.restore("s1", "both").unwrap();
            assert_eq!(fs::read_to_string(&secret).unwrap(), "secret");
            assert_eq!(fs::read_to_string(&keep).unwrap(), "keep");
        }
    }

    #[test]
    fn purge_paths_retries_failed_blob_deletion_after_restart() {
        let storage = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let secret = project.path().join("secret.env");
        let keep = project.path().join("keep.txt");
        fs::write(&secret, "secret").unwrap();
        fs::write(&keep, "keep").unwrap();
        let mut store = fresh_checkpoint_store(storage.path());
        store
            .create_for_files("s1", "both", vec![secret.clone(), keep.clone()])
            .unwrap();
        let directory = store.durable_checkpoint_dir("s1", "both").unwrap();
        let meta: DiskCheckpointMeta =
            serde_json::from_slice(&fs::read(directory.join("meta.json")).unwrap()).unwrap();
        let blob = directory.join(
            &meta
                .files
                .iter()
                .find(|file| Path::new(&file.original_path) == secret)
                .unwrap()
                .blob,
        );
        CHECKPOINT_FAIL_BLOB_DELETE.with(|fail| *fail.borrow_mut() = Some(blob.clone()));
        let report = store.purge_paths("s1", &|path| path == secret).unwrap();
        assert!(blob.exists());
        assert_eq!(
            report.failures.len(),
            1,
            "purge must be incomplete while secret bytes remain: {report:?}"
        );
        assert!(
            report.failures[0].1.contains(&secret.display().to_string()),
            "{report:?}"
        );
        assert!(
            report.failures[0].1.contains(&blob.display().to_string()),
            "{report:?}"
        );

        let mut restarted = fresh_checkpoint_store(storage.path());
        assert!(restarted
            .session_file_paths("s1")
            .unwrap()
            .contains(&("both".into(), secret.clone())));
        fs::write(&secret, "current-secret").unwrap();
        fs::write(&keep, "changed").unwrap();
        restarted.restore("s1", "both").unwrap();
        assert_eq!(fs::read_to_string(&secret).unwrap(), "secret");
        assert_eq!(fs::read_to_string(&keep).unwrap(), "keep");
        CHECKPOINT_FAIL_BLOB_DELETE.with(|fail| *fail.borrow_mut() = Some(blob.clone()));
        let still_blocked = restarted.purge_paths("s1", &|path| path == secret).unwrap();
        assert_eq!(still_blocked.failures.len(), 1, "{still_blocked:?}");
        assert!(blob.exists());
        let retry = restarted.purge_paths("s1", &|path| path == secret).unwrap();
        assert!(retry.failures.is_empty(), "{retry:?}");
        assert!(!blob.exists());
        assert_eq!(blob_contents(&directory), vec!["keep"]);
        fs::write(&keep, "changed-again").unwrap();
        fresh_checkpoint_store(storage.path())
            .restore("s1", "both")
            .unwrap();
        assert_eq!(fs::read_to_string(&keep).unwrap(), "keep");
    }

    #[test]
    fn purge_paths_metadata_failure_after_restart_preserves_every_blob() {
        let storage = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let files = (0..3)
            .map(|index| {
                let path = project.path().join(format!("file-{index}"));
                fs::write(&path, format!("bytes-{index}")).unwrap();
                path
            })
            .collect::<Vec<_>>();
        let mut store = fresh_checkpoint_store(storage.path());
        store
            .create_for_files("s1", "three", files.clone())
            .unwrap();
        let directory = store.durable_checkpoint_dir("s1", "three").unwrap();
        let read_meta = || -> DiskCheckpointMeta {
            serde_json::from_slice(&fs::read(directory.join("meta.json")).unwrap()).unwrap()
        };
        let first = PathBuf::from(&read_meta().files[2].original_path);
        drop(store);
        let report = fresh_checkpoint_store(storage.path())
            .purge_paths("s1", &|path| path == first)
            .unwrap();
        assert!(report.failures.is_empty(), "{report:?}");
        let meta = read_meta();
        let second = PathBuf::from(&meta.files[0].original_path);
        let before = meta
            .files
            .iter()
            .map(|file| {
                (
                    file.blob.clone(),
                    fs::read(directory.join(&file.blob)).unwrap(),
                )
            })
            .collect::<Vec<_>>();
        let metadata = fs::read(directory.join("meta.json")).unwrap();
        let mut restarted = fresh_checkpoint_store(storage.path());
        CHECKPOINT_FAIL_METADATA_WRITE.with(|fail| fail.set(true));
        let report = restarted.purge_paths("s1", &|path| path == second).unwrap();
        assert_eq!(report.failures.len(), 1, "{report:?}");
        assert!(report.pruned.is_empty(), "{report:?}");
        assert_eq!(fs::read(directory.join("meta.json")).unwrap(), metadata);
        for (blob, bytes) in before {
            assert_eq!(
                fs::read(directory.join(&blob)).unwrap(),
                bytes,
                "referenced blob {blob} was overwritten"
            );
        }
        for mut recoverable in [restarted, fresh_checkpoint_store(storage.path())] {
            for path in &files {
                fs::write(path, "changed").unwrap();
            }
            recoverable.restore("s1", "three").unwrap();
            for (index, path) in files.iter().enumerate() {
                assert_eq!(
                    fs::read_to_string(path).unwrap(),
                    if path == &first {
                        "changed".to_string()
                    } else {
                        format!("bytes-{index}")
                    }
                );
            }
        }
    }

    #[test]
    fn purge_paths_cleanup_metadata_failure_reports_removed_paths_and_retries() {
        let storage = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let secret = project.path().join("secret.env");
        let keep = project.path().join("keep.txt");
        fs::write(&secret, "secret").unwrap();
        fs::write(&keep, "keep").unwrap();
        let mut store = fresh_checkpoint_store(storage.path());
        store
            .create_for_files("s1", "both", vec![secret.clone(), keep.clone()])
            .unwrap();
        CHECKPOINT_FAIL_METADATA_WRITE_AFTER.with(|fail| fail.set(Some(1)));
        let report = store.purge_paths("s1", &|path| path == secret).unwrap();
        assert_eq!(report.failures.len(), 1, "{report:?}");
        assert_eq!(report.pruned, vec![("both".to_string(), 1)]);
        assert_eq!(report.paths, vec![secret.clone()]);
        let directory = store.durable_checkpoint_dir("s1", "both").unwrap();
        assert_eq!(blob_contents(&directory), vec!["keep"]);
        let mut restarted = fresh_checkpoint_store(storage.path());
        fs::write(&secret, "current-secret").unwrap();
        fs::write(&keep, "changed").unwrap();
        restarted.restore("s1", "both").unwrap();
        assert_eq!(fs::read_to_string(&keep).unwrap(), "keep");
        assert_eq!(fs::read_to_string(&secret).unwrap(), "current-secret");
        let retry = restarted.purge_paths("s1", &|path| path == secret).unwrap();
        assert!(retry.failures.is_empty(), "{retry:?}");
        assert!(
            retry.paths.is_empty(),
            "missing blobs must not be counted twice: {retry:?}"
        );
        assert!(!restarted
            .session_file_paths("s1")
            .unwrap()
            .contains(&("both".into(), secret)));
    }

    #[test]
    fn purge_paths_intent_sync_failure_keeps_original_restorable() {
        let storage = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let secret = project.path().join("secret.env");
        let keep = project.path().join("keep.txt");
        fs::write(&secret, "secret").unwrap();
        fs::write(&keep, "keep").unwrap();
        let mut store = fresh_checkpoint_store(storage.path());
        store
            .create_for_files("s1", "both", vec![secret.clone(), keep.clone()])
            .unwrap();
        CHECKPOINT_FAIL_METADATA_SYNC.with(|fail| fail.set(true));
        let report = store.purge_paths("s1", &|path| path == secret).unwrap();
        assert_eq!(report.failures.len(), 1, "{report:?}");
        assert!(report.paths.is_empty(), "{report:?}");
        assert!(report.failures[0].1.contains("metadata sync failure"));
        for mut recoverable in [store, fresh_checkpoint_store(storage.path())] {
            fs::write(&secret, "changed-secret").unwrap();
            fs::write(&keep, "changed-keep").unwrap();
            recoverable.restore("s1", "both").unwrap();
            assert_eq!(fs::read_to_string(&secret).unwrap(), "secret");
            assert_eq!(fs::read_to_string(&keep).unwrap(), "keep");
        }
        let retry = fresh_checkpoint_store(storage.path())
            .purge_paths("s1", &|path| path == secret)
            .unwrap();
        assert!(retry.failures.is_empty(), "{retry:?}");
        assert_eq!(retry.paths, vec![secret]);
    }

    #[test]
    fn purge_paths_keeps_empty_checkpoint_when_no_path_matches() {
        let storage = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let unrelated = project.path().join("unrelated.txt");
        let mut store = fresh_checkpoint_store(storage.path());
        store.create_for_files("s1", "empty", Vec::new()).unwrap();

        let report = store
            .purge_paths("s1", &|path: &Path| path == unrelated.as_path())
            .unwrap();

        assert!(report.paths.is_empty(), "{report:?}");
        assert!(report.pruned.is_empty(), "{report:?}");
        assert!(report.dropped.is_empty(), "{report:?}");
        assert!(report.failures.is_empty(), "{report:?}");
        let metadata_path = store
            .durable_checkpoint_dir("s1", "empty")
            .unwrap()
            .join("meta.json");
        let metadata: serde_json::Value =
            serde_json::from_slice(&fs::read(metadata_path).unwrap()).unwrap();
        assert!(metadata.get("pending_drop").is_none());
        let mut reloaded = fresh_checkpoint_store(storage.path());
        let checkpoints = reloaded.list("s1").unwrap();
        assert_eq!(checkpoints.len(), 1);
        assert_eq!(checkpoints[0].name, "empty");
        assert_eq!(checkpoints[0].file_count, 0);
    }

    #[test]
    fn purge_paths_retries_dropping_empty_checkpoint_after_directory_delete_failure() {
        let storage = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let secret = project.path().join("secret.env");
        let unrelated = project.path().join("unrelated.txt");
        fs::write(&secret, "secret").unwrap();
        let mut store = fresh_checkpoint_store(storage.path());
        store
            .create_for_files("s1", "only-secret", vec![secret.clone()])
            .unwrap();

        CHECKPOINT_FAIL_DIRECTORY_REMOVE.with(|fail| fail.set(true));
        let first = store
            .purge_paths("s1", &|path: &Path| path == secret.as_path())
            .unwrap();
        assert_eq!(first.dropped, Vec::<String>::new());
        assert_eq!(first.failures.len(), 1, "{first:?}");
        let metadata_path = store
            .durable_checkpoint_dir("s1", "only-secret")
            .unwrap()
            .join("meta.json");
        let metadata: serde_json::Value =
            serde_json::from_slice(&fs::read(metadata_path).unwrap()).unwrap();
        assert_eq!(
            metadata.get("pending_drop"),
            Some(&serde_json::Value::Bool(true))
        );

        let retried = store
            .purge_paths("s1", &|path: &Path| path == unrelated.as_path())
            .unwrap();
        assert!(retried.failures.is_empty(), "{retried:?}");
        assert_eq!(retried.dropped, vec!["only-secret"]);
        assert!(store.list("s1").unwrap().is_empty());
    }

    #[test]
    fn purge_paths_retries_dropping_empty_checkpoint_after_restart() {
        let storage = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let secret = project.path().join("secret.env");
        let unrelated = project.path().join("unrelated.txt");
        fs::write(&secret, "secret").unwrap();
        let mut store = fresh_checkpoint_store(storage.path());
        store
            .create_for_files("s1", "only-secret", vec![secret.clone()])
            .unwrap();

        CHECKPOINT_FAIL_DIRECTORY_REMOVE.with(|fail| fail.set(true));
        let first = store
            .purge_paths("s1", &|path: &Path| path == secret.as_path())
            .unwrap();
        assert_eq!(first.dropped, Vec::<String>::new());
        assert_eq!(first.failures.len(), 1, "{first:?}");

        let mut restarted = fresh_checkpoint_store(storage.path());
        let retried = restarted
            .purge_paths("s1", &|path: &Path| path == unrelated.as_path())
            .unwrap();
        assert!(retried.failures.is_empty(), "{retried:?}");
        assert_eq!(retried.dropped, vec!["only-secret"]);
        assert!(restarted.list("s1").unwrap().is_empty());
    }

    #[test]
    fn purge_paths_drops_checkpoint_when_pending_purge_finishes() {
        let storage = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let secret = project.path().join("secret.env");
        fs::write(&secret, "secret").unwrap();
        let mut store = fresh_checkpoint_store(storage.path());
        store
            .create_for_files("s1", "only-secret", vec![secret.clone()])
            .unwrap();

        // The first metadata save records deletion intent; fail its cleanup
        // save so the next purge must finish the pending deletion.
        CHECKPOINT_FAIL_METADATA_WRITE_AFTER.with(|fail| fail.set(Some(1)));
        let first = store
            .purge_paths("s1", &|path: &Path| path == secret.as_path())
            .unwrap();
        assert!(!first.failures.is_empty(), "{first:?}");
        assert!(first.dropped.is_empty(), "{first:?}");

        let metadata_path = store
            .durable_checkpoint_dir("s1", "only-secret")
            .unwrap()
            .join("meta.json");
        let mut metadata: serde_json::Value =
            serde_json::from_slice(&fs::read(&metadata_path).unwrap()).unwrap();
        // Exercise the default used by checkpoint metadata written before the drop marker existed.
        metadata.as_object_mut().unwrap().remove("pending_drop");
        fs::write(&metadata_path, serde_json::to_vec(&metadata).unwrap()).unwrap();

        let finished = store
            .purge_paths("s1", &|path: &Path| path == secret.as_path())
            .unwrap();
        assert!(finished.failures.is_empty(), "{finished:?}");
        assert!(finished.paths.is_empty(), "{finished:?}");
        assert_eq!(finished.dropped, vec!["only-secret"]);
        assert!(store.list("s1").unwrap().is_empty());
    }

    #[test]
    #[cfg(unix)]
    fn purge_paths_removes_the_checkpoint_link_relation() {
        let storage = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let target = project.path().join("secret.txt");
        let link = project.path().join("link");
        fs::write(&target, "original").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let mut store = fresh_checkpoint_store(storage.path());
        let saved = store
            .create_for_files_with_link_targets(
                "s1",
                "before",
                vec![link.clone(), target.clone()],
                HashMap::from([(link, target.clone())]),
            )
            .unwrap();
        let meta = saved.storage_path.unwrap().join("meta.json");
        let has_relation = || {
            serde_json::from_slice::<DiskCheckpointMeta>(&fs::read(&meta).unwrap())
                .unwrap()
                .link_targets
                .len()
        };
        assert_eq!(has_relation(), 1);

        let purged = store.purge_paths("s1", &|path| path == target).unwrap();

        assert!(purged.failures.is_empty(), "{purged:?}");
        assert_eq!(has_relation(), 0);
    }

    #[test]
    fn purge_paths_prunes_shared_checkpoints_and_drops_emptied_ones() {
        let storage = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let secret = project.path().join("secret.env");
        let keep = project.path().join("keep.txt");
        fs::write(&secret, "token=1").unwrap();
        fs::write(&keep, "keep-1").unwrap();

        let mut store = fresh_checkpoint_store(storage.path());
        store
            .create_for_files("s1", "both", vec![secret.clone(), keep.clone()])
            .unwrap();
        store
            .create_for_files("s1", "only-secret", vec![secret.clone()])
            .unwrap();
        store
            .create_for_files("s1", "only-keep", vec![keep.clone()])
            .unwrap();
        store
            .create_for_files("s2", "theirs", vec![secret.clone()])
            .unwrap();

        let report = store
            .purge_paths("s1", &|path: &Path| path == secret.as_path())
            .unwrap();

        assert_eq!(report.pruned, vec![("both".to_string(), 1)]);
        assert_eq!(report.dropped, vec!["only-secret".to_string()]);
        assert!(report.failures.is_empty(), "{:?}", report.failures);

        // A restarted store sees exactly what the purge left on disk.
        let mut reloaded = fresh_checkpoint_store(storage.path());
        let names = reloaded
            .list("s1")
            .unwrap()
            .into_iter()
            .map(|info| info.name)
            .collect::<Vec<_>>();
        assert_eq!(names, vec!["both".to_string(), "only-keep".to_string()]);
        assert_eq!(
            reloaded.file_paths("s1", "both").unwrap(),
            vec![keep.clone()]
        );
        let both_dir = reloaded.durable_checkpoint_dir("s1", "both").unwrap();
        assert_eq!(blob_contents(&both_dir), vec!["keep-1".to_string()]);
        assert!(!reloaded
            .durable_checkpoint_dir("s1", "only-secret")
            .unwrap()
            .exists());

        // The purged file can no longer be restored; the rest still can.
        fs::write(&secret, "token=2").unwrap();
        fs::write(&keep, "keep-2").unwrap();
        reloaded.restore("s1", "both").unwrap();
        assert_eq!(fs::read_to_string(&keep).unwrap(), "keep-1");
        assert_eq!(fs::read_to_string(&secret).unwrap(), "token=2");
        assert!(matches!(
            reloaded.restore("s1", "only-secret"),
            Err(AftError::CheckpointNotFound { .. })
        ));

        // Another session's checkpoint of the same file is untouched.
        assert_eq!(
            reloaded.file_paths("s2", "theirs").unwrap(),
            vec![secret.clone()]
        );
        let theirs_dir = reloaded.durable_checkpoint_dir("s2", "theirs").unwrap();
        assert_eq!(blob_contents(&theirs_dir), vec!["token=1".to_string()]);
    }
}

#[cfg(all(test, unix))]
mod status_count_tests {
    use super::*;

    const SESSION: &str = "status-count-session";

    fn fixture() -> (tempfile::TempDir, CheckpointStore, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("source.rs");
        fs::write(&file, "pub fn original() {}\n").unwrap();
        let store = CheckpointStore::unbound_in_for_test(dir.path());
        (dir, store, file)
    }

    fn authoritative(store: &mut CheckpointStore) -> Option<usize> {
        store.list(SESSION).ok().map(|entries| entries.len())
    }

    #[test]
    fn status_count_matches_list_without_mutation_lock_and_observes_external_writers() {
        let (dir, mut store, file) = fixture();
        let first = store
            .create_for_files(SESSION, "first", vec![file.clone()])
            .unwrap();
        assert_eq!(store.status_count(SESSION), authoritative(&mut store));
        let mut external = CheckpointStore::unbound_in_for_test(dir.path());
        external
            .create_for_files(SESSION, "external", vec![file.clone()])
            .unwrap();
        status_read_counters_for_test();
        let held =
            fs_lock::try_acquire(store.lock_path_for_test(), Duration::from_secs(1)).unwrap();
        assert_eq!(store.status_count(SESSION), Some(2));
        assert_eq!(status_read_counters_for_test().0, 0);
        drop(held);
        assert_eq!(store.status_count(SESSION), authoritative(&mut store));
        assert!(external.delete(SESSION, "external"));
        assert_eq!(store.status_count(SESSION), authoritative(&mut store));
        let corrupt = store
            .create_for_files(SESSION, "corrupt", vec![file])
            .unwrap();
        fs::write(corrupt.storage_path.unwrap().join("meta.json"), "{").unwrap();
        assert_eq!(store.status_count(SESSION), Some(1));
        assert_eq!(store.status_count(SESSION), authoritative(&mut store));
        // A lost saved file is damage that `list` reports; the number of
        // checkpoints comes from the commit records alone.
        let path = first.storage_path.unwrap();
        let meta: DiskCheckpointMeta =
            serde_json::from_slice(&fs::read(path.join("meta.json")).unwrap()).unwrap();
        fs::remove_file(path.join(&meta.files[0].blob)).unwrap();
        assert_eq!(store.status_count(SESSION), Some(1));
        assert_eq!(authoritative(&mut store), None);
    }

    #[test]
    fn status_count_caps_work_without_returning_a_partial_number() {
        let (_dir, mut store, file) = fixture();
        let mut dirs = Vec::new();
        for index in 0..MAX_NAMED_CHECKPOINTS_PER_SESSION {
            dirs.push(
                store
                    .create_for_files(SESSION, &format!("checkpoint_{index}"), vec![file.clone()])
                    .unwrap()
                    .storage_path
                    .unwrap(),
            );
        }
        let session_dir = dirs[0].parent().unwrap();
        for index in 20..STATUS_DIRECTORY_ENTRIES - 1 {
            fs::write(session_dir.join(format!("stray_{index}")), "ignored").unwrap();
        }
        let meta_path = dirs[0].join("meta.json");
        let mut bytes = fs::read(&meta_path).unwrap();
        let other_bytes = dirs[1..]
            .iter()
            .map(|dir| fs::metadata(dir.join("meta.json")).unwrap().len() as usize)
            .sum::<usize>();
        bytes.resize(STATUS_PUSH_MANIFEST_BYTES - other_bytes - 1, b' ');
        fs::write(&meta_path, &bytes).unwrap();
        assert_eq!(store.status_count(SESSION), Some(20));
        assert_eq!(store.status_count(SESSION), authoritative(&mut store));
        status_read_counters_for_test();
        assert_eq!(store.status_count(SESSION), Some(20));
        assert_eq!(
            status_read_counters_for_test(),
            (0, STATUS_DIRECTORY_ENTRIES - 1)
        );
        fs::write(session_dir.join("stray_extra_one"), "ignored").unwrap();
        fs::write(session_dir.join("stray_extra_two"), "ignored").unwrap();
        assert_eq!(store.status_count(SESSION), None);
        assert_eq!(status_read_counters_for_test().1, STATUS_DIRECTORY_ENTRIES);
        fs::remove_file(session_dir.join("stray_extra_one")).unwrap();
        fs::remove_file(session_dir.join("stray_extra_two")).unwrap();
        bytes.resize(bytes.len() + 2, b' ');
        fs::write(&meta_path, bytes).unwrap();
        assert_eq!(store.status_count(SESSION), None);
        let requested = store.requested_status_count_source(SESSION).unwrap();
        assert_eq!(requested.count_for_request().unwrap().session, 20);
    }

    #[test]
    fn status_count_never_recovers_replaced_entries() {
        let (_dir, mut store, file) = fixture();
        let checkpoint = store
            .create_for_files(SESSION, "first", vec![file])
            .unwrap()
            .storage_path
            .unwrap();
        let aside = replaced_checkpoint_path(&checkpoint);
        fs::rename(&checkpoint, &aside).unwrap();
        assert_eq!(store.status_count(SESSION), None);
        assert!(aside.exists());
        assert!(!checkpoint.exists());
        assert_eq!(authoritative(&mut store), Some(1));
    }
}
