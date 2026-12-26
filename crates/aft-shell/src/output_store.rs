//! Session-owned saved tool results and their bounded storage cleanup.

use std::collections::HashMap;
use std::fs::ReadDir;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::Mutex;

mod composition;
mod host;
use crate::file_identity::FileIdentity;
pub use host::OutputStoreHost;

pub const SAVED_FILE_LIMIT: usize = 64 * 1024 * 1024;

fn harness_root(ctx: &dyn OutputStoreHost) -> PathBuf {
    let routed = crate::bash_background::task_storage_dir(ctx);
    if routed == ctx.storage_dir() {
        ctx.harness_opt()
            .map(|h| routed.join(h.storage_segment()))
            .unwrap_or(routed)
    } else {
        routed
    }
}

#[derive(Clone)]
pub(crate) struct Artifact {
    session: String,
    identity: FileIdentity,
}

#[derive(Default)]
#[doc(hidden)]
pub struct OutputFiles {
    pub(crate) files: Mutex<HashMap<PathBuf, Artifact>>,
    roots: Mutex<HashMap<PathBuf, PathBuf>>,
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) canonicalizations: std::sync::atomic::AtomicUsize,
}

/// A deferred daemon (subc) tool reply can be sent after its context is evicted.
/// Capture only the private output store and task registry needed to save it,
/// without retaining the project's indexes or other runtime state.
#[doc(hidden)]
pub struct OutputScope {
    storage: PathBuf,
    directory: PathBuf,
    pub session: String,
    pub files: std::sync::Arc<OutputFiles>,
    pub bash: crate::bash_background::BgTaskRegistry,
}

impl std::fmt::Debug for OutputScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutputScope")
            .field("directory", &self.directory)
            .finish_non_exhaustive()
    }
}

impl OutputScope {
    #[doc(hidden)]
    pub fn new(ctx: &dyn OutputStoreHost, session: &str, harness: Option<&str>) -> Self {
        let storage = ctx.storage_dir();
        let harness_root = harness
            .and_then(|h| h.parse::<crate::harness::Harness>().ok())
            .map(|h| storage.join(h.storage_segment()))
            .unwrap_or_else(|| harness_root(ctx));
        Self {
            directory: harness_root
                .join("tool-results")
                .join(crate::backup::hash_session(session)),
            storage,
            session: session.into(),
            files: ctx.output_files_arc(),
            bash: ctx.bash_background().clone(),
        }
    }

    pub(crate) fn for_task(
        session_dir: &Path,
        session: &str,
        bash: crate::bash_background::BgTaskRegistry,
    ) -> Option<Self> {
        let harness = session_dir.parent()?.parent()?;
        Some(Self {
            storage: harness.to_path_buf(),
            directory: harness
                .join("tool-results")
                .join(crate::backup::hash_session(session)),
            session: session.into(),
            files: Default::default(),
            bash,
        })
    }
}

impl OutputFiles {
    #[doc(hidden)]
    pub fn shared() -> std::sync::Arc<Self> {
        let files = std::sync::Arc::new(Self::default());
        stores().lock().push(std::sync::Arc::downgrade(&files));
        files
    }

    fn session_dir(ctx: &dyn OutputStoreHost, session: &str) -> PathBuf {
        harness_root(ctx)
            .join("tool-results")
            .join(crate::backup::hash_session(session))
    }

    #[doc(hidden)]
    pub fn save(&self, scope: &OutputScope, text: &str) -> io::Result<PathBuf> {
        if text.len() > SAVED_FILE_LIMIT {
            return Err(io::Error::other(
                "full tool result exceeds the 64 MiB saved-file limit",
            ));
        }
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = &scope.storage;
        let dir = &scope.directory;
        crate::production_storage::refuse_write(&dir)?;
        crate::private_storage::open_dir(&root, &dir)?;
        let dir = self.canonicalize(dir)?;
        let mut files = self.files.lock();
        loop {
            let path = dir.join(format!(
                "{}-{}-{}.txt",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let mut file = match crate::private_storage::options()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            };
            if let Err(error) = file.write_all(text.as_bytes()) {
                drop(file);
                let _ = std::fs::remove_file(&path);
                return Err(error);
            }
            let identity = FileIdentity::of_file(&file);
            drop(file);
            if identity == FileIdentity::Unavailable {
                let _ = std::fs::remove_file(&path);
                return Err(io::Error::other("tool result file identity unavailable"));
            }
            let path = crate::path_identity::normalize_path(&path);
            files.insert(
                path.clone(),
                Artifact {
                    session: scope.session.clone(),
                    identity,
                },
            );
            if let (Some(raw), Some(canonical)) = (scope.directory.parent(), dir.parent()) {
                self.roots.lock().insert(
                    raw.to_path_buf(),
                    crate::path_identity::normalize_path(canonical),
                );
            }
            if let Some(harness) = scope.directory.parent().and_then(Path::parent) {
                scope.bash.retain_tool_output_store(harness);
            }
            return Ok(path);
        }
    }

    pub(crate) fn owner(&self, path: &Path) -> Option<String> {
        if !generated_name(path) {
            return None;
        }
        let path = crate::path_identity::normalize_path(path);
        self.files
            .lock()
            .get(&path)
            .map(|artifact| artifact.session.clone())
    }

    /// Re-register a saved result after the project's context was evicted
    /// and rebuilt, which empties the in-memory table. Only generated names in
    /// the exact session folder qualify: a folder-prefix grant would expose
    /// other private stores or another session's results.
    pub(crate) fn restore(&self, ctx: &dyn OutputStoreHost, session: &str, path: &Path) {
        if !generated_name(path) {
            return;
        }
        if self.owner(path).is_some() {
            return;
        }
        let Ok(path) = self.canonicalize(path) else {
            return;
        };
        let path = crate::path_identity::normalize_path(&path);
        if self.owner(&path).is_some() || !generated_name(&path) {
            return;
        }
        let dir = Self::session_dir(ctx, session);
        let Some(namespace) = self.canonical_root(ctx) else {
            return;
        };
        let expected = namespace.join(crate::backup::hash_session(session));
        if !std::fs::symlink_metadata(&dir)
            .is_ok_and(|meta| meta.is_dir() && !meta.file_type().is_symlink())
            || path.parent() != Some(expected.as_path())
        {
            return;
        }
        let reopen = || -> io::Result<FileIdentity> {
            let (metadata, identity) = crate::file_identity::symlink_metadata(&path)?;
            check_metadata(&metadata)?;
            let file = open_verified(&path, identity)?;
            drop(file);
            Ok(identity)
        };
        if let Ok(identity) = reopen() {
            self.files.lock().entry(path).or_insert_with(|| Artifact {
                session: session.to_owned(),
                identity,
            });
        }
    }

    pub(crate) fn is_result_path(&self, ctx: &dyn OutputStoreHost, path: &Path) -> bool {
        if !generated_name(path) {
            return false;
        }
        let Some(root) = self.canonical_root(ctx) else {
            return false;
        };
        path.strip_prefix(root)
            .is_ok_and(|relative| relative.components().count() == 2)
    }

    fn canonical_root(&self, ctx: &dyn OutputStoreHost) -> Option<PathBuf> {
        let root = harness_root(ctx).join("tool-results");
        let mut roots = self.roots.lock();
        if let Some(canonical) = roots.get(&root) {
            return Some(canonical.clone());
        }
        let canonical = crate::path_identity::normalize_path(&self.canonicalize(&root).ok()?);
        roots.insert(root, canonical.clone());
        Some(canonical)
    }

    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        #[cfg(any(test, feature = "test-support"))]
        self.canonicalizations.fetch_add(1, Ordering::Relaxed);
        path.canonicalize()
    }

    #[doc(hidden)]
    pub fn read(&self, session: &str, path: &Path) -> Option<io::Result<Vec<u8>>> {
        Some(self.open(session, path)?.and_then(|mut file| {
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            Ok(bytes)
        }))
    }

    /// Open the saved result at `path` for its session, after checking that it
    /// is still the file that was saved. `None` when it is no saved result.
    #[doc(hidden)]
    pub fn open(&self, session: &str, path: &Path) -> Option<io::Result<SavedResult>> {
        if !generated_name(path) {
            return None;
        }
        let path = crate::path_identity::normalize_path(path);
        let artifact = self.files.lock().get(&path)?.clone();
        Some((|| {
            if artifact.session != session {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "tool result belongs to another session",
                ));
            }
            Ok(SavedResult {
                file: open_verified(&path, artifact.identity)?,
                room: SAVED_FILE_LIMIT,
            })
        })())
    }
}

/// An open saved result. Reading fails past the size limit of saved results,
/// which only a file that grew after it was opened can reach.
#[doc(hidden)]
pub struct SavedResult {
    file: crate::file_read_exact::OpenedFile,
    /// Bytes that may still be read.
    room: usize,
}

impl Read for SavedResult {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let read = self.file.read(buffer)?;
        self.room = self
            .room
            .checked_sub(read)
            .ok_or_else(|| io::Error::other("tool result exceeds saved-file limit"))?;
        Ok(read)
    }
}

fn check_metadata(metadata: &std::fs::Metadata) -> io::Result<()> {
    if !metadata.is_file() || metadata.len() > SAVED_FILE_LIMIT as u64 {
        return Err(io::Error::other("not a bounded tool result file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() != 1 {
            return Err(io::Error::other("tool result has multiple hard links"));
        }
    }
    Ok(())
}

fn open_verified(
    path: &Path,
    identity: FileIdentity,
) -> io::Result<crate::file_read_exact::OpenedFile> {
    if identity == FileIdentity::Unavailable {
        return Err(io::Error::other("tool result file identity unavailable"));
    }
    let root = path
        .parent()
        .ok_or_else(|| io::Error::other("tool result has no parent"))?;
    // Walk with O_NOFOLLOW on Unix; on Windows open reparse points without
    // following them. Verify the actual handle before reading any bytes.
    let file = crate::file_read_exact::open_no_follow(root, path)
        .map_err(|error| io::Error::other(format!("tool result open refused: {error:?}")))?;
    check_metadata(&file.metadata()?)?;
    if FileIdentity::of_file(&file) != identity
        || crate::path_identity::normalize_path(&crate::file_read_exact::opened_location(&file)?)
            != path
    {
        return Err(io::Error::other("tool result file was replaced"));
    }
    Ok(file)
}

fn stores() -> &'static Mutex<Vec<std::sync::Weak<OutputFiles>>> {
    static STORES: std::sync::OnceLock<Mutex<Vec<std::sync::Weak<OutputFiles>>>> =
        std::sync::OnceLock::new();
    STORES.get_or_init(Default::default)
}

mod cleanup_report {
    /// Counts the directory entries and filesystem work examined in one cleanup pass.
    #[derive(Debug, Default)]
    pub struct CleanupReport {
        pub session_entries: usize,
        pub file_entries: usize,
        pub read_dirs: usize,
        pub remove_dirs: usize,
        pub removed: usize,
        pub errors: usize,
        pub steps: usize,
        pub complete: bool,
    }
}
#[doc(hidden)]
pub use cleanup_report::CleanupReport;

struct CleanupCursor {
    sessions: ReadDir,
    files: Option<CleanupSession>,
}

struct CleanupSession {
    path: PathBuf,
    entries: ReadDir,
    has_remaining_entries: bool,
}

/// The task-artifact watchdog uses the same retention window as finished shell
/// output. The cursor resumes on the next bounded pass, including after eviction.
pub(crate) fn cleanup_expired(harness: &Path, retention: std::time::Duration) -> CleanupReport {
    cleanup_expired_at(harness, retention, std::time::SystemTime::now())
}

fn cleanup_expired_at(
    harness: &Path,
    retention: std::time::Duration,
    now: std::time::SystemTime,
) -> CleanupReport {
    use aft_base::clock_pass::{begin_age_pass, Pass};
    let pass = Pass::CommandResults;
    if matches!(harness.try_exists(), Ok(false)) {
        return CleanupReport {
            complete: true,
            ..CleanupReport::default()
        };
    }
    let age = begin_age_pass(harness, pass, now);
    let mut report = if age.may_delete {
        sweep_expired_at(harness, retention, now)
    } else {
        CleanupReport::default()
    };
    if let Some(error) = age.error {
        report.errors += 1;
        pass.failed(format_args!(
            "could not check or save the sweep clock: {error}"
        ));
    } else if report.errors > 0 {
        pass.failed(format_args!(
            "{} filesystem errors while checking saved tool results in {}",
            report.errors,
            harness.display()
        ));
    } else if age.may_delete {
        pass.succeeded(now);
    }
    report
}

fn sweep_expired_at(
    harness: &Path,
    retention: std::time::Duration,
    now: std::time::SystemTime,
) -> CleanupReport {
    const SCAN_ENTRIES: usize = 256;
    let root = crate::policy_path::policy_path(&harness.join("tool-results"));
    static CURSORS: std::sync::OnceLock<Mutex<HashMap<PathBuf, CleanupCursor>>> =
        std::sync::OnceLock::new();
    let mut report = CleanupReport::default();
    let mut cursors = CURSORS.get_or_init(Default::default).lock();
    if !cursors.contains_key(&root) {
        report.read_dirs += 1;
        match std::fs::read_dir(&root) {
            Ok(sessions) => {
                cursors.insert(
                    root.clone(),
                    CleanupCursor {
                        sessions,
                        files: None,
                    },
                );
            }
            Err(error) => {
                let report = CleanupReport {
                    errors: usize::from(error.kind() != io::ErrorKind::NotFound),
                    complete: true,
                    ..report
                };
                log::debug!(
                    "tool result cleanup root={} examined={report:?}",
                    root.display()
                );
                return report;
            }
        }
    }
    let cursor = cursors.get_mut(&root).expect("output cleanup cursor");
    let expired = |path: &Path| {
        std::fs::symlink_metadata(path)
            .ok()
            .filter(|meta| meta.is_file() && !meta.file_type().is_symlink())
            .and_then(|meta| meta.modified().ok())
            .and_then(|time| now.duration_since(time).ok())
            .is_some_and(|age| age >= retention)
    };
    let mut removed = Vec::new();
    // Retain the two directory iterators across passes. A fresh iterator would
    // revisit unexpired entries forever and starve later sessions or files.
    for _ in 0..SCAN_ENTRIES {
        report.steps += 1;
        if let Some(session) = &mut cursor.files {
            match session.entries.next() {
                Some(Ok(file)) => {
                    report.file_entries += 1;
                    let path = file.path();
                    if generated_name(&path) && expired(&path) {
                        match std::fs::remove_file(&path) {
                            Ok(()) => {
                                report.removed += 1;
                                removed.push(path);
                            }
                            Err(_) => {
                                report.errors += 1;
                                session.has_remaining_entries = true;
                            }
                        }
                    } else {
                        session.has_remaining_entries = true;
                    }
                }
                Some(Err(_)) => {
                    report.file_entries += 1;
                    report.errors += 1;
                    session.has_remaining_entries = true;
                }
                None => {
                    let session = cursor.files.take().unwrap();
                    drop(session.entries);
                    // Keep this flag with the cursor: earlier bounded passes may
                    // have retained entries even if the final pass removed all its files.
                    if !session.has_remaining_entries {
                        report.remove_dirs += 1;
                        let _ = std::fs::remove_dir(session.path);
                    }
                }
            }
        } else {
            match cursor.sessions.next() {
                Some(Ok(session)) => {
                    report.session_entries += 1;
                    if session.file_type().is_ok_and(|kind| kind.is_dir()) {
                        report.read_dirs += 1;
                        match std::fs::read_dir(session.path()) {
                            Ok(entries) => {
                                cursor.files = Some(CleanupSession {
                                    path: session.path(),
                                    entries,
                                    has_remaining_entries: false,
                                });
                            }
                            Err(_) => report.errors += 1,
                        }
                    }
                }
                Some(Err(_)) => {
                    report.session_entries += 1;
                    report.errors += 1;
                }
                None => {
                    report.complete = true;
                    break;
                }
            }
        }
    }
    if report.complete {
        cursors.remove(&root);
    }
    drop(cursors);
    if !removed.is_empty() {
        let mut stores = stores().lock();
        stores.retain(|store| {
            let Some(store) = store.upgrade() else {
                return false;
            };
            let mut files = store.files.lock();
            for path in &removed {
                files.remove(path);
            }
            true
        });
    }
    log::debug!(
        "tool result cleanup root={} examined={report:?}",
        root.display()
    );
    report
}

fn generated_name(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_suffix(".txt"))
        .is_some_and(|name| {
            let mut pieces = name.split('-');
            for _ in 0..3 {
                let Some(piece) = pieces.next() else {
                    return false;
                };
                if piece.is_empty() || !piece.bytes().all(|byte| byte.is_ascii_digit()) {
                    return false;
                }
            }
            pieces.next().is_none()
        })
}
