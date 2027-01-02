//! Building a checkout's state from its working tree.
//!
//! A scan walks the checkout, keeps every file its ignore rules admit, and
//! records each one's content key. A file whose stat evidence still matches
//! the previous state keeps its recorded key without being read. Every other
//! file is read and hashed once and handed to a [`ContentSink`], which
//! indexes what its planes do not hold yet.
//!
//! What the scan never does: follow a symlink, cross onto another
//! filesystem, enter a `.git` directory or a linked worktree of the same
//! repository nested inside the checkout, or open a SQLite database or one
//! of its side files (opening any of those from a process that holds a
//! connection drops that process's locks on them).

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use ignore::{WalkBuilder, WalkState};

use crate::checkout::{CheckoutState, LinkTarget, PathKind, PathRecord, StatEvidence, StateError};
use crate::ids::{ContentKey, Digest128};
use crate::language::LanguageName;
use crate::member_file;
pub use crate::member_file::CheckOpened;
use crate::stat::{cloud_evidence, observe, observe_with_metadata};

/// What a scan admits and how much of a file it indexes.
#[derive(Clone, Debug)]
pub struct ScanPolicy {
    /// Files larger than this have no text index; unless `read_large`
    /// admits their path, their bytes are not read at all.
    pub max_indexed_len: u64,
    /// Paths `read_large` admits are read up to this size even past
    /// `max_indexed_len`, and handed to the sink as
    /// [`ContentKind::Large`]; larger ones are not read.
    pub max_read_len: u64,
    /// Which paths (relative to the root) are read past `max_indexed_len`,
    /// such as source files a plane parses. `None` reads none.
    pub read_large: Option<fn(&[u8]) -> bool>,
    /// An optional stricter read limit for selected paths. Files already
    /// larger than this limit remain members but are not opened for reading.
    pub read_limit: Option<fn(&[u8]) -> Option<u64>>,
    /// Ignore files read beside `.gitignore`, such as `.aftignore`.
    pub ignore_files: Vec<String>,
    /// File names that are never members, such as `.DS_Store`.
    pub skip_names: Vec<String>,
    /// Directory names whose contents are never members, whether or not an
    /// ignore file names them: dependency, build and environment folders.
    /// The checkout's root itself is never skipped.
    pub skip_dirs: Vec<String>,
    /// File names that are never members, chosen by a rule rather than from
    /// a list: files a running AFT creates and removes for itself.
    pub skip_file: Option<fn(&Path) -> bool>,
    /// Folder names that are never entered, chosen by a rule rather than from
    /// a list: marker folders a running AFT creates and removes for itself.
    pub skip_dir: Option<fn(&Path) -> bool>,
    /// Judges each member that was opened, before it is read. A refused one
    /// counts as unreadable.
    pub check_opened: Option<CheckOpened>,
    /// Tells a folder in which the walk must not open ignore files, also when
    /// that holds only for a folder directly in it: the walker opens them as
    /// soon as it finds a folder. The walk stays out of such a folder. When the
    /// second argument says that the folder is the root of the walk, the walk
    /// reads no ignore files at all.
    pub leaves_ignore_files: Option<fn(&Path, bool) -> bool>,
    /// How many threads walk the checkout; 0 lets the walker choose.
    pub threads: usize,
    /// Stops a walk between entries without returning a partial state.
    pub cancellation: Option<ScanCancellation>,
}

/// A cancellation check shared by the walk and the code installing its result.
#[derive(Clone)]
pub struct ScanCancellation(Arc<dyn Fn() -> bool + Send + Sync>);

impl ScanCancellation {
    /// `cancelled` must not block, and must stay true once it becomes true.
    pub fn new(cancelled: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self(Arc::new(cancelled))
    }
}

impl std::fmt::Debug for ScanCancellation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ScanCancellation")
    }
}

impl Default for ScanPolicy {
    fn default() -> Self {
        Self {
            max_indexed_len: 1024 * 1024,
            max_read_len: 4 * 1024 * 1024,
            read_large: None,
            read_limit: None,
            ignore_files: vec![".aftignore".to_string()],
            skip_names: [".DS_Store", "Thumbs.db", "desktop.ini", "Icon\r"]
                .map(String::from)
                .to_vec(),
            // The folders AFT's project walk has always left out.
            skip_dirs: [
                "node_modules",
                "target",
                "venv",
                ".venv",
                "__pycache__",
                ".tox",
                "dist",
                "build",
            ]
            .map(String::from)
            .to_vec(),
            skip_file: None,
            skip_dir: None,
            check_opened: None,
            leaves_ignore_files: None,
            threads: 0,
            cancellation: None,
        }
    }
}

/// Whether a read content is text or binary.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ContentKind {
    Text,
    Binary,
    /// Text larger than the text-index limit, read for a path the policy's
    /// `read_large` admits: planes that parse read it, the text index
    /// does not index it.
    Large,
}

/// How much of a file a scan's policy reads.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SizeClass {
    /// Read, and indexed when text.
    Indexed,
    /// Read past the text-index limit; never indexed.
    Large,
    /// Not read.
    Unread,
}

impl ScanPolicy {
    pub fn cancelled(&self) -> bool {
        self.cancellation.as_ref().is_some_and(|check| (check.0)())
    }

    fn file_limit(&self, relative: &[u8]) -> u64 {
        self.read_limit
            .and_then(|limit| limit(relative))
            .unwrap_or(u64::MAX)
    }

    fn class(&self, relative: &[u8], size: u64) -> SizeClass {
        if size > self.file_limit(relative) {
            SizeClass::Unread
        } else if size <= self.max_indexed_len {
            SizeClass::Indexed
        } else if size <= self.max_read_len && self.read_large.is_some_and(|admit| admit(relative))
        {
            SizeClass::Large
        } else {
            SizeClass::Unread
        }
    }

    /// The class `record` was scanned under, by what it holds: a policy
    /// whose limits changed since then may classify the same file anew.
    fn class_of(&self, record: &PathRecord) -> SizeClass {
        match record.kind {
            PathKind::Oversize | PathKind::CloudOnly => SizeClass::Unread,
            PathKind::Large => SizeClass::Large,
            // A binary read past the text-index limit was read as large.
            PathKind::Binary if record.stat.size > self.max_indexed_len => SizeClass::Large,
            PathKind::Text | PathKind::Binary | PathKind::Unreadable | PathKind::Symlink => {
                SizeClass::Indexed
            }
        }
    }
}

/// Receives every file a scan reads, from several threads at once.
///
/// The same content can arrive once per path that holds it. Each plane
/// decides what identifies its own work (the text plane needs a content
/// once; parsing needs it once per language, which the path decides) and
/// skips what it already holds.
pub trait ContentSink: Sync {
    fn read(&self, path: &[u8], key: ContentKey, kind: ContentKind, bytes: &[u8]);
}

/// What a scan did, for status and for the cost gates.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct ScanCounters {
    pub files: usize,
    /// Files whose content key came from the previous state unread.
    pub reused: usize,
    /// Files read, hashed and handed to the sink.
    pub read: usize,
    pub bytes_read: u64,
    pub oversize: usize,
    pub unreadable: usize,
    /// Files that changed while being read; their records are marked racy
    /// so the next scan reads them again.
    pub changed_while_read: usize,
}

/// A checkout's state and how it was built.
#[derive(Debug)]
pub struct Scan {
    pub state: CheckoutState,
    pub counters: ScanCounters,
}

/// Why a scan failed as a whole. Problems with single files are recorded
/// in the state instead.
#[derive(Debug, thiserror::Error)]
pub enum ScanError {
    #[error("scan cancelled")]
    Cancelled,
    #[error("cannot walk {path}: {source}")]
    Walk { path: PathBuf, source: io::Error },
    #[error("a path under the checkout is not valid UTF-8: {0}")]
    NotUtf8(PathBuf),
    #[error(transparent)]
    State(#[from] StateError),
}

/// Scans the checkout at `root`.
///
/// # Errors
///
/// When the root cannot be walked, or a path cannot be stored.
pub fn scan(
    root: &Path,
    policy: &ScanPolicy,
    previous: Option<&CheckoutState>,
    sink: &dyn ContentSink,
) -> Result<Scan, ScanError> {
    let (records, skipped, mut counters, _) = walk_records(root, policy, previous, None, sink)?;
    counters.files = records.len();
    let state = CheckoutState::new(Vec::new(), Digest128::of(b""), records)?
        .with_root(root)
        .with_skipped_directories(skipped);
    Ok(Scan { state, counters })
}

/// What [`scan_paths`] found: the checkout's whole state with the given
/// paths brought up to date, and which paths' records changed.
#[derive(Debug)]
pub struct PathScan {
    pub state: CheckoutState,
    /// Paths whose record was added, removed, or changed in content, kind,
    /// mode or link target, in byte order.
    pub changed: Vec<Vec<u8>>,
    /// Records added or replaced, including when only stat evidence changed.
    pub updated: Vec<Vec<u8>>,
    pub counters: ScanCounters,
}

/// Brings `previous` up to date for `paths` (relative, such as a watcher or
/// an edit reports them): each path, and everything under it when it is a
/// folder, is walked again under exactly the rules a full [`scan`] applies.
/// An empty relative path names the root and rescans the whole checkout.
/// A path that is gone, ignored, or inside a skipped folder leaves the
/// state; a folder that appeared is walked whole. Every other record is kept
/// as it is. Files are read only when their stat no longer proves the
/// recorded content.
///
/// # Errors
///
/// As [`scan`].
pub fn scan_paths(
    root: &Path,
    policy: &ScanPolicy,
    previous: &CheckoutState,
    paths: &[Vec<u8>],
    sink: &dyn ContentSink,
) -> Result<PathScan, ScanError> {
    let mut restrict = Arc::new(Restrict::new(paths));
    let (mut walked, mut skipped, mut counters, linked) = walk_records(
        root,
        policy,
        Some(previous),
        Some(Arc::clone(&restrict)),
        sink,
    )?;
    // An in-place write changes the other names of the same inode, though
    // the watcher may report only the name opened for writing. The initial
    // walk already obtained the link count; a normal save doesn't search
    // the checkout's state for aliases or take more filesystem metadata.
    if !linked.is_empty() {
        let aliases = previous
            .paths()
            .iter()
            .filter_map(|record| {
                (!restrict.covers(&record.path)
                    && linked.contains(&(record.stat.device, record.stat.file_id)))
                .then(|| record.path.to_vec())
            })
            .collect::<Vec<_>>();
        if !aliases.is_empty() {
            let scopes = paths.iter().cloned().chain(aliases).collect::<Vec<_>>();
            restrict = Arc::new(Restrict::new(&scopes));
            (walked, skipped, counters, _) = walk_records(
                root,
                policy,
                Some(previous),
                Some(Arc::clone(&restrict)),
                sink,
            )?;
        }
    }
    for (path, reason) in previous.skipped_directories() {
        if !restrict.covers(path) {
            skipped.insert(path.clone(), reason.clone());
        }
    }
    let mut edits = std::collections::BTreeMap::new();
    for scope in &restrict.paths {
        // An enclosing requested directory already covers this path.
        if restrict.covers_ancestor(scope) {
            continue;
        }
        if let Some(record) = previous.get(scope) {
            edits.insert(record.path.clone(), None);
        }
        for record in previous.directory_records(scope) {
            edits.insert(record.path.clone(), None);
        }
    }
    for record in walked {
        edits.insert(record.path.clone(), Some(record));
    }
    let mut changed = Vec::new();
    let mut updated = Vec::new();
    edits.retain(|path, after| {
        let before = previous.get(path);
        let after = after.as_ref();
        let member_changed = match (before, after) {
            (Some(before), Some(after)) => !same_member(before, after),
            (None, None) => false,
            _ => true,
        };
        if member_changed {
            changed.push(path.to_vec());
        }
        if before == after {
            return false;
        }
        if after.is_some() {
            updated.push(path.to_vec());
        }
        true
    });
    let mut state = previous
        .clone()
        .with_root(root)
        .with_skipped_directories(skipped);
    state.apply_scan_changes(edits)?;
    counters.files = state.path_count();
    Ok(PathScan {
        state,
        changed,
        updated,
        counters,
    })
}

/// Whether two records of one path describe the same member: stat evidence
/// alone may differ.
fn same_member(before: &PathRecord, after: &PathRecord) -> bool {
    before.kind == after.kind
        && before.content == after.content
        && before.mode == after.mode
        && before.link == after.link
}

/// The paths a [`scan_paths`] walk is limited to.
#[derive(Debug)]
struct Restrict {
    paths: BTreeSet<Vec<u8>>,
}

impl Restrict {
    fn new(paths: &[Vec<u8>]) -> Self {
        Self {
            paths: paths
                .iter()
                .map(|path| {
                    let mut path = path.clone();
                    while path.last() == Some(&b'/') {
                        path.pop();
                    }
                    path
                })
                .collect(),
        }
    }

    /// Whether `path` is one of the paths or under one of them.
    fn covers(&self, path: &[u8]) -> bool {
        self.paths.contains(path) || self.covers_ancestor(path)
    }

    fn covers_ancestor(&self, path: &[u8]) -> bool {
        (!path.is_empty() && self.paths.contains(b"".as_slice()))
            || path
                .iter()
                .enumerate()
                .filter(|(_, byte)| **byte == b'/')
                .any(|(index, _)| self.paths.contains(&path[..index]))
    }

    /// Whether the walk must enter or keep `path`: it is covered, or it is a
    /// folder on the way to a covered path.
    fn admits(&self, path: &[u8]) -> bool {
        if self.covers(path) {
            return true;
        }
        let mut prefix = path.to_vec();
        prefix.push(b'/');
        self.paths
            .range(prefix.clone()..)
            .next()
            .is_some_and(|next| next.starts_with(&prefix))
    }
}

type WalkRecords = (
    Vec<PathRecord>,
    std::collections::BTreeMap<Vec<u8>, String>,
    ScanCounters,
    BTreeSet<(u64, u64)>,
);

/// Walks `root` under the scan's rules, limited to `restrict` when given,
/// and records every member it reaches.
fn walk_records(
    root: &Path,
    policy: &ScanPolicy,
    previous: Option<&CheckoutState>,
    restrict: Option<Arc<Restrict>>,
    sink: &dyn ContentSink,
) -> Result<WalkRecords, ScanError> {
    if policy.cancelled() {
        return Err(ScanError::Cancelled);
    }
    if let Err(source) = std::fs::read_dir(root) {
        if source.kind() == io::ErrorKind::PermissionDenied {
            return Ok((
                Vec::new(),
                [(Vec::new(), source.to_string().to_lowercase())].into(),
                ScanCounters::default(),
                BTreeSet::new(),
            ));
        }
        return Err(ScanError::Walk {
            path: root.to_path_buf(),
            source,
        });
    }
    // Every member is opened under the root's resolved name, and has to be there.
    let real_root = std::fs::canonicalize(root).map_err(|source| ScanError::Walk {
        path: root.to_path_buf(),
        source,
    })?;
    let common_dir = git_common_dir(root);
    let leaves_ignore_files = policy.leaves_ignore_files;
    let reads_ignore_files = !leaves_ignore_files.is_some_and(|leaves| leaves(root, true));
    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(false)
        .parents(reads_ignore_files)
        .ignore(reads_ignore_files)
        .git_ignore(reads_ignore_files)
        .git_global(true)
        .git_exclude(reads_ignore_files)
        // Inside a repository, Git's rules stop at its root, as Git's do: an
        // ignore file in a folder above it (a checkout placed inside another,
        // or a home folder under version control) changes nothing. Outside
        // one, `.gitignore` files still apply, from the root and above, as
        // the project walk and the watcher's filter apply them.
        .require_git(inside_work_tree(root))
        .follow_links(false)
        .same_file_system(true)
        .threads(policy.threads);
    for name in policy.ignore_files.iter().filter(|_| reads_ignore_files) {
        builder.add_custom_ignore_filename(name);
    }
    let skip_names = policy.skip_names.clone();
    let skip_dirs = policy.skip_dirs.clone();
    let skip_file = policy.skip_file;
    let skip_dir = policy.skip_dir;
    let nested_root = root.to_path_buf();
    let restrict_entry = restrict.clone();
    builder.filter_entry(move |entry| {
        let name = entry.file_name();
        let is_dir = entry.file_type().is_some_and(|kind| kind.is_dir());
        // Only a file can be a database: a folder such as `raft-wal` is
        // entered whatever its name ends in.
        if name == ".git" || !is_dir && is_sqlite_file(name) {
            return false;
        }
        if skip_names.iter().any(|skip| OsStr::new(skip) == name) {
            return false;
        }
        if !is_dir && skip_file.is_some_and(|skip| skip(entry.path())) {
            return false;
        }
        if is_dir && entry.depth() > 0 && skip_dir.is_some_and(|skip| skip(entry.path())) {
            return false;
        }
        if is_dir && entry.depth() > 0 && skip_dirs.iter().any(|skip| OsStr::new(skip) == name) {
            return false;
        }
        if is_dir
            && entry.depth() > 0
            && leaves_ignore_files.is_some_and(|leaves| leaves(entry.path(), false))
        {
            return false;
        }
        if is_dir
            && entry.depth() > 0
            && entry.path() != nested_root
            && is_nested_worktree(entry.path(), common_dir.as_deref())
        {
            return false;
        }
        match (&restrict_entry, entry.path().strip_prefix(&nested_root)) {
            (Some(restrict), Ok(relative)) if entry.depth() > 0 => {
                let Ok(path) = path_bytes(relative) else {
                    // The scanner reports an unrepresentable path below.
                    return true;
                };
                if is_dir {
                    restrict.admits(&path)
                } else {
                    restrict.covers(&path)
                }
            }
            _ => true,
        }
    });

    let records = Mutex::new(Vec::new());
    let skipped = Mutex::new(std::collections::BTreeMap::new());
    let walk_error = Mutex::new(None);
    let counters = Counters {
        track_links: restrict.is_some(),
        ..Counters::default()
    };
    builder.build_parallel().run(|| {
        Box::new(|entry| {
            if policy.cancelled() {
                return WalkState::Quit;
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    // Permission-denied folders are explicit coverage gaps.
                    // Other walk errors still fail the scan.
                    if let Some(io) = error.io_error() {
                        let path = error_path(&error).unwrap_or_else(|| root.to_path_buf());
                        if io.kind() == io::ErrorKind::NotFound && path != root {
                            return WalkState::Continue;
                        }
                        if io.kind() == io::ErrorKind::PermissionDenied
                            && let Ok(relative) = relative_bytes(root, &path)
                        {
                            skipped
                                .lock()
                                .expect("no panics while holding it")
                                .insert(relative, io.to_string().to_lowercase());
                            return WalkState::Continue;
                        }
                        let mut slot = walk_error.lock().expect("no panics while holding it");
                        slot.get_or_insert(ScanError::Walk {
                            path,
                            source: io::Error::new(io.kind(), io.to_string()),
                        });
                        return WalkState::Quit;
                    }
                    return WalkState::Continue;
                }
            };
            let file_type = entry.file_type();
            let is_link = file_type.is_some_and(|kind| kind.is_symlink());
            if !is_link && !file_type.is_some_and(|kind| kind.is_file()) {
                return WalkState::Continue;
            }
            let relative = match relative_bytes(root, entry.path()) {
                Ok(relative) => relative,
                Err(error) => {
                    walk_error
                        .lock()
                        .expect("no panics while holding it")
                        .get_or_insert(error);
                    return WalkState::Quit;
                }
            };
            let previous = previous.and_then(|state| state.get(&relative));
            let record = if is_link {
                record_symlink(entry.path(), relative)
            } else {
                {
                    let member = entry.path().strip_prefix(root).unwrap_or(entry.path());
                    let real = real_root.join(member);
                    // Windows caches the directory-listing metadata on the
                    // entry. A flag that warns of recall on open may only
                    // be present in a listing.
                    let listed_cloud = if cfg!(windows) {
                        entry.metadata().ok().filter(|metadata| {
                            !crate::cloud_files::content_is_local(entry.path(), metadata)
                        })
                    } else {
                        None
                    };
                    record_file(
                        (entry.path(), &real),
                        relative,
                        previous,
                        policy,
                        sink,
                        &counters,
                        listed_cloud,
                    )
                }
            };
            if let Some(record) = record {
                records
                    .lock()
                    .expect("no panics while holding it")
                    .push(record);
            }
            WalkState::Continue
        })
    });
    if policy.cancelled() {
        return Err(ScanError::Cancelled);
    }
    if let Some(error) = walk_error.into_inner().expect("no panics while holding it") {
        return Err(error);
    }
    let records = records.into_inner().expect("no panics while holding it");
    let linked = std::mem::take(&mut *counters.linked.lock().expect("no panics while holding it"));
    Ok((
        records,
        skipped.into_inner().expect("no panics while holding it"),
        counters.finish(),
        linked,
    ))
}

#[derive(Default)]
struct Counters {
    track_links: bool,
    linked: Mutex<BTreeSet<(u64, u64)>>,
    reused: AtomicUsize,
    read: AtomicUsize,
    bytes_read: AtomicU64,
    oversize: AtomicUsize,
    unreadable: AtomicUsize,
    changed_while_read: AtomicUsize,
}

impl Counters {
    fn finish(self) -> ScanCounters {
        ScanCounters {
            files: 0,
            reused: self.reused.into_inner(),
            read: self.read.into_inner(),
            bytes_read: self.bytes_read.into_inner(),
            oversize: self.oversize.into_inner(),
            unreadable: self.unreadable.into_inner(),
            changed_while_read: self.changed_while_read.into_inner(),
        }
    }
}

/// The record of one file, or `None` when it vanished during the scan. `real`
/// is where the file is unless a folder on the way was replaced.
fn record_file(
    (path, real): (&Path, &Path),
    relative: Vec<u8>,
    previous: Option<&PathRecord>,
    policy: &ScanPolicy,
    sink: &dyn ContentSink,
    counters: &Counters,
    listed_cloud: Option<std::fs::Metadata>,
) -> Option<PathRecord> {
    let observation = match listed_cloud {
        Some(metadata) => Ok(Some((cloud_evidence(&metadata), metadata, false, 0))),
        None => observe_with_metadata(path),
    };
    let (stat, metadata, local, links) = match observation {
        Ok(Some(observation)) => observation,
        // Replaced by something that is not a file, or gone.
        Ok(None) => return None,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(_) => return Some(unreadable(relative, StatEvidence::default(), counters)),
    };
    if links > 1 && counters.track_links {
        counters
            .linked
            .lock()
            .expect("no panics while holding it")
            .insert((stat.device, stat.file_id));
    }
    let mode = file_mode(&metadata);
    if !local {
        // Eviction does not invalidate bytes we already indexed. Keep their
        // original proof, not a new proof for content that was not read.
        if let Some(previous) = previous
            && previous.stat.size == stat.size
            && previous.stat.mtime_ns == stat.mtime_ns
            && previous.mode == mode
            && matches!(
                previous.kind,
                PathKind::Text | PathKind::Binary | PathKind::Large | PathKind::CloudOnly
            )
        {
            counters.reused.fetch_add(1, Ordering::Relaxed);
            return Some(previous.clone());
        }
        return Some(PathRecord {
            content: ContentKey::stand_in(&relative, &evidence_bytes(&stat)),
            path: relative.into(),
            mode,
            kind: PathKind::CloudOnly,
            link: LinkTarget::default(),
            stat: stat.into(),
            language: LanguageName::default(),
        });
    }
    // Unchanged bytes are reused, and so is the mode, whose change would show in
    // the file's change time. But whether a file is read and indexed is
    // this scan's policy: a limit raised or lowered since the earlier scan
    // reclassifies the file, and an unread file may now have to be read.
    let class = policy.class(&relative, stat.size);
    if let Some(previous) = previous
        && previous.kind != PathKind::CloudOnly
        && previous.stat.proves_unchanged(&stat)
        && policy.class_of(previous) == class
    {
        counters.reused.fetch_add(1, Ordering::Relaxed);
        return Some(previous.clone());
    }
    if class == SizeClass::Unread {
        counters.oversize.fetch_add(1, Ordering::Relaxed);
        let content = ContentKey::stand_in(&relative, &evidence_bytes(&stat));
        return Some(PathRecord {
            path: relative.into(),
            mode,
            kind: PathKind::Oversize,
            content,
            link: LinkTarget::default(),
            stat: stat.into(),
            language: LanguageName::default(),
        });
    }
    let limit = match class {
        SizeClass::Large => policy.max_read_len,
        SizeClass::Indexed | SizeClass::Unread => policy.max_indexed_len,
    }
    .min(policy.file_limit(&relative));
    let Ok(bytes) = read_bounded(real, limit, policy.check_opened) else {
        return Some(unreadable(relative, stat, counters));
    };
    counters.read.fetch_add(1, Ordering::Relaxed);
    if class == SizeClass::Large {
        counters.oversize.fetch_add(1, Ordering::Relaxed);
    }
    counters.bytes_read.fetch_add(
        bytes.as_ref().map_or(limit, |bytes| bytes.len() as u64),
        Ordering::Relaxed,
    );
    let mut stat = stat;
    match observe(path) {
        Ok(Some(after)) if same_file_state(&stat, &after) => {}
        Ok(None) => return None,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        // Changed while read: the bytes may match neither stat, so the
        // record must not prove anything to the next scan.
        _ => {
            counters.changed_while_read.fetch_add(1, Ordering::Relaxed);
            stat.observed_ns = stat.mtime_ns.max(stat.ctime_ns);
        }
    }
    let Some(bytes) = bytes else {
        // Grew past the limit while being read.
        counters.oversize.fetch_add(1, Ordering::Relaxed);
        let content = ContentKey::stand_in(&relative, &evidence_bytes(&stat));
        return Some(PathRecord {
            path: relative.into(),
            mode,
            kind: PathKind::Oversize,
            content,
            link: LinkTarget::default(),
            stat: stat.into(),
            language: LanguageName::default(),
        });
    };
    let content = ContentKey::of(&bytes);
    let kind = if content_inspector::inspect(&bytes).is_binary() {
        ContentKind::Binary
    } else if bytes.len() as u64 > policy.max_indexed_len {
        ContentKind::Large
    } else {
        ContentKind::Text
    };
    sink.read(&relative, content, kind, &bytes);
    Some(PathRecord {
        path: relative.into(),
        mode,
        kind: match kind {
            ContentKind::Text => PathKind::Text,
            ContentKind::Binary => PathKind::Binary,
            ContentKind::Large => PathKind::Large,
        },
        content,
        link: LinkTarget::default(),
        stat: stat.into(),
        language: LanguageName::default(),
    })
}

/// The record of a symlink: its target, never followed. `None` when it
/// vanished.
fn record_symlink(path: &Path, relative: Vec<u8>) -> Option<PathRecord> {
    let target = match std::fs::read_link(path) {
        Ok(target) => target,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(_) => PathBuf::new(),
    };
    let link = os_bytes(target.as_os_str());
    Some(PathRecord {
        content: ContentKey::stand_in(&relative, &link),
        path: relative.into(),
        mode: 0o120_000,
        kind: PathKind::Symlink,
        link: link.into(),
        stat: StatEvidence::default().into(),
        language: LanguageName::default(),
    })
}

fn unreadable(relative: Vec<u8>, stat: StatEvidence, counters: &Counters) -> PathRecord {
    counters.unreadable.fetch_add(1, Ordering::Relaxed);
    // Racy, so the next scan tries again.
    let stat = StatEvidence {
        observed_ns: stat.mtime_ns.max(stat.ctime_ns),
        ..stat
    };
    PathRecord {
        content: ContentKey::stand_in(&relative, &evidence_bytes(&stat)),
        path: relative.into(),
        mode: 0,
        kind: PathKind::Unreadable,
        link: LinkTarget::default(),
        stat: stat.into(),
        language: LanguageName::default(),
    }
}

/// Reads at most `limit` bytes; `None` when the file holds more.
fn read_bounded(
    real: &Path,
    limit: u64,
    check: Option<CheckOpened>,
) -> io::Result<Option<Vec<u8>>> {
    let file = member_file::open(real, check)?;
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    Ok((bytes.len() as u64 <= limit).then_some(bytes))
}

/// Whether two observations describe the same file state, ignoring when
/// they were taken.
fn same_file_state(before: &StatEvidence, after: &StatEvidence) -> bool {
    StatEvidence {
        observed_ns: 0,
        ..*before
    } == StatEvidence {
        observed_ns: 0,
        ..*after
    }
}

fn evidence_bytes(stat: &StatEvidence) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(&stat.size.to_le_bytes());
    out.extend_from_slice(&stat.mtime_ns.to_le_bytes());
    out.extend_from_slice(&stat.ctime_ns.to_le_bytes());
    out.extend_from_slice(&stat.file_id.to_le_bytes());
    out.extend_from_slice(&stat.device.to_le_bytes());
    out.extend_from_slice(&stat.usn.unwrap_or(0).to_le_bytes());
    out
}

/// Git's mode for a regular file: executable or not.
fn file_mode(metadata: &std::fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let executable = metadata.permissions().mode() & 0o111 != 0;
        if executable { 0o100_755 } else { 0o100_644 }
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        0o100_644
    }
}

fn relative_bytes(root: &Path, path: &Path) -> Result<Vec<u8>, ScanError> {
    path_bytes(path.strip_prefix(root).unwrap_or(path))
}

/// Encodes path components as index bytes: `/` separates components, but
/// a backslash or non-UTF-8 byte in a Unix component is part of the name.
///
/// # Errors
///
/// When a component on a non-Unix platform is not representable in UTF-8.
pub fn path_bytes(relative: &Path) -> Result<Vec<u8>, ScanError> {
    let mut out = Vec::new();
    for (index, component) in relative.components().enumerate() {
        if index > 0 {
            out.push(b'/');
        }
        let os = component.as_os_str();
        #[cfg(unix)]
        out.extend_from_slice(std::os::unix::ffi::OsStrExt::as_bytes(os));
        #[cfg(not(unix))]
        out.extend_from_slice(
            os.to_str()
                .ok_or_else(|| ScanError::NotUtf8(relative.to_path_buf()))?
                .as_bytes(),
        );
    }
    Ok(out)
}

/// An OS string's bytes: raw on Unix, UTF-8 with `/` separators elsewhere.
fn os_bytes(os: &OsStr) -> Vec<u8> {
    #[cfg(unix)]
    {
        std::os::unix::ffi::OsStrExt::as_bytes(os).to_vec()
    }
    #[cfg(not(unix))]
    {
        os.to_string_lossy().replace('\\', "/").into_bytes()
    }
}

fn error_path(error: &ignore::Error) -> Option<PathBuf> {
    match error {
        ignore::Error::WithPath { path, .. } => Some(path.clone()),
        ignore::Error::WithDepth { err, .. } | ignore::Error::WithLineNumber { err, .. } => {
            error_path(err)
        }
        _ => None,
    }
}

/// SQLite databases and their side files. Opening one from a process that
/// holds a connection to it releases that process's locks on it.
fn is_sqlite_file(name: &OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    [".db", ".sqlite", ".sqlite3", "-wal", "-shm", "-journal"]
        .iter()
        .any(|suffix| lower.ends_with(suffix))
}

/// Whether `path` or a folder above it holds `.git` (a folder, or the file a
/// linked worktree has) or `.jj`.
fn inside_work_tree(path: &Path) -> bool {
    path.ancestors()
        .any(|dir| dir.join(".git").symlink_metadata().is_ok() || dir.join(".jj").is_dir())
}

/// The common Git directory of the repository `root` is in: `root` may be the
/// checkout's own root or any folder below it, such as one package. The
/// nearest folder that holds `.git` decides, as it does for Git.
fn git_common_dir(root: &Path) -> Option<PathBuf> {
    let dot_git = root
        .ancestors()
        .map(|dir| dir.join(".git"))
        .find(|dot_git| dot_git.symlink_metadata().is_ok())?;
    let git_dir = if dot_git.is_dir() {
        dot_git
    } else {
        gitdir_of_file(&dot_git)?
    };
    let common_file = git_dir.join("commondir");
    let common = match std::fs::symlink_metadata(&common_file).and_then(|metadata| {
        if crate::cloud_files::content_is_local(&common_file, &metadata) {
            std::fs::read_to_string(&common_file)
        } else {
            Err(io::Error::other("content is only in the cloud"))
        }
    }) {
        Ok(text) => resolve(&git_dir, text.trim()),
        Err(_) => git_dir,
    };
    std::fs::canonicalize(common).ok()
}

/// Whether `dir` is a linked worktree of the repository whose common Git
/// directory is `common`: it has a `.git` file pointing into that
/// directory. Its files belong to its own checkout.
///
/// Only a `.git` file naming `<common>/worktrees/<name>` (the layout
/// `git worktree add` creates) counts. A submodule's `.git` file names
/// `<common>/modules/<name>`: it is not a linked worktree, and its files stay
/// members, as AFT's project walk keeps them.
fn is_nested_worktree(dir: &Path, common: Option<&Path>) -> bool {
    let Some(common) = common else {
        return false;
    };
    gitdir_of_file(&dir.join(".git"))
        .and_then(|git_dir| std::fs::canonicalize(git_dir).ok())
        .is_some_and(|git_dir| {
            git_dir.parent().is_some_and(|worktrees| {
                worktrees.file_name() == Some(OsStr::new("worktrees"))
                    && worktrees.parent() == Some(common)
            })
        })
}

/// The directory a `.git` file points at.
fn gitdir_of_file(dot_git: &Path) -> Option<PathBuf> {
    let metadata = std::fs::symlink_metadata(dot_git).ok()?;
    if !metadata.is_file()
        || metadata.len() > 4096
        || !crate::cloud_files::content_is_local(dot_git, &metadata)
    {
        return None;
    }
    let text = std::fs::read_to_string(dot_git).ok()?;
    let target = text.strip_prefix("gitdir:")?.trim();
    Some(resolve(dot_git.parent()?, target))
}

fn resolve(base: &Path, target: &str) -> PathBuf {
    let target = Path::new(target);
    if target.is_absolute() {
        target.to_path_buf()
    } else {
        base.join(target)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::stat::RACY_WINDOW_NS;

    /// What the sink saw for one path: its key, kind and bytes.
    type Seen = (ContentKey, ContentKind, Vec<u8>);

    #[derive(Default)]
    struct Collect {
        read: Mutex<BTreeMap<Vec<u8>, Seen>>,
        calls: AtomicUsize,
    }

    impl ContentSink for Collect {
        fn read(&self, path: &[u8], key: ContentKey, kind: ContentKind, bytes: &[u8]) {
            self.calls.fetch_add(1, Ordering::Relaxed);
            assert_eq!(ContentKey::of(bytes), key);
            self.read
                .lock()
                .unwrap()
                .insert(path.to_vec(), (key, kind, bytes.to_vec()));
        }
    }

    fn paths(state: &CheckoutState) -> Vec<String> {
        state
            .paths()
            .iter()
            .map(|record| String::from_utf8_lossy(&record.path).into_owned())
            .collect()
    }

    #[test]
    fn cloud_member_is_never_opened_until_local_and_eviction_keeps_its_key() {
        use crate::cloud_files::test_support::mark_cloud_only;

        fn count_open(path: &Path, _: &std::fs::File) -> io::Result<()> {
            assert!(crate::cloud_files::content_is_local(
                path,
                &path.symlink_metadata()?
            ));
            OPENS.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }

        static OPENS: AtomicUsize = AtomicUsize::new(0);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("document.txt");
        std::fs::write(&path, "needle").unwrap();
        let policy = ScanPolicy {
            check_opened: Some(count_open),
            ..Default::default()
        };
        let sink = Collect::default();
        let cloud = mark_cloud_only(&path);
        let first = scan(&root, &policy, None, &sink).unwrap();
        assert_eq!(OPENS.load(Ordering::Relaxed), 0);
        assert_eq!(first.state.paths()[0].kind, PathKind::CloudOnly);
        assert_eq!(first.counters.read, 0);
        let persisted = CheckoutState::decode_payload(&first.state.encode()).unwrap();
        assert_eq!(persisted.paths(), first.state.paths());

        drop(cloud);
        // A watcher refresh must pick it up even with the same size and mtime.
        let paths = [b"document.txt".to_vec()];
        let local = scan_paths(&root, &policy, &persisted, &paths, &sink).unwrap();
        assert_eq!(local.changed, paths);
        assert_eq!(local.state.paths()[0].content, ContentKey::of(b"needle"));
        assert_eq!(OPENS.load(Ordering::Relaxed), 1);

        let _cloud = mark_cloud_only(&path);
        let evicted = scan_paths(&root, &policy, &local.state, &paths, &sink).unwrap();
        assert!(evicted.changed.is_empty());
        assert_eq!(evicted.state.paths(), local.state.paths());
        assert_eq!(OPENS.load(Ordering::Relaxed), 1);
    }

    /// Ages every record past the racy window, as if the scan ran long ago.
    fn aged(state: &CheckoutState) -> CheckoutState {
        let records = state
            .paths()
            .iter()
            .map(|record| PathRecord {
                stat: StatEvidence {
                    observed_ns: record.stat.observed_ns + 2 * RACY_WINDOW_NS,
                    ..record.stat.evidence()
                }
                .into(),
                ..record.clone()
            })
            .collect();
        CheckoutState::new(Vec::new(), state.conversion, records).unwrap()
    }

    /// One member: its path, kind, content and link target.
    type Member = (String, PathKind, ContentKey, Vec<u8>);

    /// One step of a path-scan test: what it changes on disk, the paths a
    /// watcher would report, and the paths whose record must change.
    type Step<'a> = (Box<dyn Fn() + 'a>, Vec<&'a str>, Vec<&'a str>);

    #[test]
    fn walk_skips_marker_folders_named_by_policy_without_entering_them() {
        fn is_test_marker(path: &Path) -> bool {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with(".aft-marker-"))
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let marker = root.join(".aft-marker-1");
        std::fs::create_dir(&marker).unwrap();
        std::fs::write(marker.join("trap.txt"), b"not a member").unwrap();
        let ordinary = root.join("src");
        std::fs::create_dir(&ordinary).unwrap();
        std::fs::write(ordinary.join("kept.txt"), b"member").unwrap();

        let policy = ScanPolicy {
            skip_dir: Some(is_test_marker),
            ..ScanPolicy::default()
        };
        let sink = Collect::default();
        let state = scan(root, &policy, None, &sink).unwrap().state;
        assert_eq!(paths(&state), vec!["src/kept.txt".to_string()]);
        assert_eq!(sink.calls.load(Ordering::Relaxed), 1);
        assert!(state.skipped_directories().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn an_unchanged_file_keeps_its_record_and_a_changed_mode_is_seen() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("run.sh");
        std::fs::write(&file, "echo").unwrap();
        let again = |previous: Option<&CheckoutState>| {
            let sink = Collect::default();
            let state = scan(dir.path(), &ScanPolicy::default(), previous, &sink)
                .unwrap()
                .state;
            (aged(&state), sink.calls.load(Ordering::Relaxed))
        };
        let (first, _) = again(None);
        assert_eq!(first.paths()[0].mode, 0o100_644);
        let (same, read) = again(Some(&first));
        assert_eq!((same.paths()[0].mode, read), (0o100_644, 0));
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(again(Some(&same)).0.paths()[0].mode, 0o100_755);
    }

    #[cfg(unix)]
    #[test]
    fn unchanged_files_need_one_metadata_lookup_even_when_reclassified() {
        use crate::stat::METADATA_CALLS;
        use std::os::unix::fs::PermissionsExt;

        const FILES: usize = 3_000;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let policy = ScanPolicy::default();
        let unread = ScanPolicy {
            max_indexed_len: 0,
            ..ScanPolicy::default()
        };
        let sink = Collect::default();
        let setup = Counters::default();
        let mut files = Vec::new();
        for index in 0..FILES {
            let name = format!("file-{index}.txt");
            let path = root.join(&name);
            std::fs::write(&path, b"unchanged bytes").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o641)).unwrap();
            let mut record = record_file(
                (&path, &path),
                name.as_bytes().to_vec(),
                None,
                &policy,
                &sink,
                &setup,
                None,
            )
            .unwrap();
            let mut stat = record.stat.evidence();
            stat.observed_ns += RACY_WINDOW_NS;
            record.stat = stat.into();
            files.push((path, record));
        }

        // Call the recorder directly so the counter is on the same thread
        // and does not include unrelated directory-walk metadata.
        for (policy, kind) in [(&policy, PathKind::Text), (&unread, PathKind::Oversize)] {
            METADATA_CALLS.with(|calls| calls.set(0));
            let counters = Counters::default();
            for (path, previous) in &files {
                let record = record_file(
                    (path, path),
                    previous.path.as_slice().to_vec(),
                    Some(previous),
                    policy,
                    &sink,
                    &counters,
                    None,
                )
                .unwrap();
                assert_eq!((record.kind, record.mode), (kind, 0o100_755));
            }
            let counters = counters.finish();
            assert_eq!(counters.read, 0);
            assert_eq!(
                counters.reused,
                if kind == PathKind::Text { FILES } else { 0 }
            );
            let lookups = METADATA_CALLS.with(|calls| calls.get());
            eprintln!("{kind:?}: {lookups} metadata lookups for {FILES} files");
            assert_eq!(lookups, FILES);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_replaced_after_the_walk_found_its_file_adds_no_outside_content() {
        // The walk asks about each file before the scan opens it.
        fn replace_folder(file: &Path) -> bool {
            let folder = file.parent().unwrap();
            let base = folder.parent().unwrap().parent().unwrap();
            if file.ends_with("folder/file.txt") {
                std::fs::rename(folder, base.join("kept")).unwrap();
                std::os::unix::fs::symlink(base.join("outside"), folder).unwrap();
            }
            false
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        for (folder, text) in [("root/folder", "inside"), ("outside", "outside")] {
            std::fs::create_dir_all(dir.path().join(folder)).unwrap();
            std::fs::write(dir.path().join(folder).join("file.txt"), text).unwrap();
        }
        let sink = Collect::default();
        let policy = ScanPolicy {
            skip_file: Some(replace_folder),
            ..ScanPolicy::default()
        };
        let state = scan(&root, &policy, None, &sink).unwrap().state;
        assert!(root.join("folder").is_symlink());
        assert_eq!(state.paths()[0].kind, PathKind::Unreadable);
        assert_eq!(sink.calls.load(Ordering::Relaxed), 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn walk_skips_unreadable_folders_and_retries_them() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let locked = root.join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::write(locked.join("hidden.txt"), "needle hidden\n").unwrap();
        std::fs::write(root.join("open.txt"), "needle open\n").unwrap();
        struct Restore(PathBuf);
        impl Drop for Restore {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
            }
        }
        let restore = Restore(locked.clone());
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        assert_eq!(
            std::fs::read_dir(&locked)
                .err()
                .expect("run without DAC override privileges")
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        let sink = Collect::default();
        let policy = ScanPolicy::default();
        let first = scan(root, &policy, None, &sink).unwrap().state;
        assert_eq!(paths(&first), vec!["open.txt"]);
        assert_eq!(first.skipped_directories().len(), 1);
        assert_eq!(
            first.skipped_directories()[b"locked".as_slice()],
            "permission denied (os error 13)"
        );
        let partial = scan_paths(root, &policy, &first, &[b"open.txt".to_vec()], &sink)
            .unwrap()
            .state;
        assert_eq!(partial.skipped_directories(), first.skipped_directories());
        let retried = scan_paths(root, &policy, &partial, &[b"locked".to_vec()], &sink)
            .unwrap()
            .state;
        assert_eq!(retried.skipped_directories(), first.skipped_directories());
        drop(restore);
        let recovered = scan_paths(root, &policy, &retried, &[b"locked".to_vec()], &sink)
            .unwrap()
            .state;
        assert!(recovered.skipped_directories().is_empty());
        assert_eq!(paths(&recovered), vec!["locked/hidden.txt", "open.txt"]);
        assert!(
            scan(root, &policy, Some(&first), &sink)
                .unwrap()
                .state
                .skipped_directories()
                .is_empty()
        );
    }

    #[test]
    fn walk_a_vanished_root_still_fails() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("gone");
        assert!(
            matches!(scan(&missing, &ScanPolicy::default(), None, &Collect::default()), Err(ScanError::Walk { source, .. }) if source.kind() == io::ErrorKind::NotFound)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn walk_an_unreadable_root_is_a_gap_and_is_retried_after_access_returns() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("readable-later.txt"), "needle\n").unwrap();
        struct Restore(PathBuf);
        impl Drop for Restore {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
            }
        }
        let restore = Restore(root.to_path_buf());
        std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o000)).unwrap();
        assert_eq!(
            std::fs::read_dir(root)
                .err()
                .expect("run without DAC override privileges")
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        let sink = Collect::default();
        let policy = ScanPolicy::default();
        let first = scan(root, &policy, None, &sink).unwrap().state;
        assert!(first.paths().is_empty());
        assert_eq!(
            first.skipped_directories()[b"".as_slice()],
            "permission denied (os error 13)"
        );
        drop(restore);
        let recovered = scan_paths(root, &policy, &first, &[Vec::new()], &sink)
            .unwrap()
            .state;
        assert!(recovered.skipped_directories().is_empty());
        assert_eq!(paths(&recovered), vec!["readable-later.txt"]);
    }

    /// The members of `state` with what identifies each, for comparing a
    /// path scan with a full scan.
    fn members(state: &CheckoutState) -> Vec<Member> {
        state
            .paths()
            .iter()
            .map(|record| {
                (
                    String::from_utf8_lossy(&record.path).into_owned(),
                    record.kind,
                    record.content,
                    record.link.to_vec(),
                )
            })
            .collect()
    }

    #[test]
    fn sequential_single_file_scans_share_path_storage_and_encode_like_flat_states() {
        use crate::heap::{HeapBytes, Seen};

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let policy = ScanPolicy::default();
        let sink = Collect::default();
        let path = b"src/current.ts".to_vec();
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("src/current.ts"), b"initial\n").unwrap();
        let seed = scan(root, &policy, None, &sink).unwrap().state;
        let synthetic = |index| PathRecord {
            path: format!("unvisited/file-{index:06}.ts").as_str().into(),
            ..seed.get(&path).unwrap().clone()
        };
        let mut records = (0..99_999).map(synthetic).collect::<Vec<_>>();
        records.push(seed.get(&path).unwrap().clone());
        let base = CheckoutState::new(seed.git.clone(), seed.conversion, records)
            .unwrap()
            .with_root(root);
        let retained = |current: &CheckoutState| {
            let mut seen = Seen::new();
            let _ = base.heap_bytes(&mut seen);
            current.heap_bytes(&mut seen)
        };
        let edit_path = [path.clone()];
        let absent = scan_paths(root, &policy, &base, &[b"missing".to_vec()], &sink).unwrap();
        assert!(absent.changed.is_empty());
        assert_eq!(absent.state.paths().as_ptr(), base.paths().as_ptr());
        std::fs::write(
            root.join("src/current.ts"),
            b"an edit that changes length\n",
        )
        .unwrap();

        // The old merge cloned the unaffected records and constructed a new
        // sorted state. Include the same scoped walk in both timings.
        let start = std::time::Instant::now();
        let restrict = Arc::new(Restrict::new(&edit_path));
        let (walked, _, _, _) = walk_records(
            root,
            &policy,
            Some(&base),
            Some(Arc::clone(&restrict)),
            &sink,
        )
        .unwrap();
        let mut records = base
            .paths()
            .iter()
            .filter(|record| !restrict.covers(&record.path))
            .cloned()
            .collect::<Vec<_>>();
        records.extend(walked);
        let flat = CheckoutState::new(base.git.clone(), base.conversion, records)
            .unwrap()
            .with_root(root);
        let before_time = start.elapsed();
        let start = std::time::Instant::now();
        let revised = scan_paths(root, &policy, &base, &edit_path, &sink)
            .unwrap()
            .state;
        let after_time = start.elapsed();
        let (before_bytes, after_bytes) = (retained(&flat), retained(&revised));
        eprintln!(
            "100k one-file path scan: before {before_time:?}, {before_bytes} new retained heap bytes; after {after_time:?}, {after_bytes} new retained heap bytes"
        );
        assert!(after_bytes < before_bytes / 128);
        // Each walk timestamps its own observation. Compare the layouts
        // using the same observation for the edited file.
        let mut flat_records = flat.paths().to_vec();
        let before_edit = &mut flat_records[flat.position(&path).unwrap()];
        let after_edit = revised.get(&path).unwrap();
        assert!(same_member(before_edit, after_edit));
        before_edit.stat.observed_ns = after_edit.stat.observed_ns;
        let flat = CheckoutState::new(base.git.clone(), base.conversion, flat_records)
            .unwrap()
            .with_root(root);
        assert!(
            revised.encode() == flat.encode(),
            "persisted bytes do not depend on an overlay"
        );
        let slice = revised.paths();
        assert_eq!(slice.as_ptr(), revised.clone().paths().as_ptr());

        let mut current = revised;
        for length in 128..384 {
            let bytes = vec![b'x'; length];
            // The sink does not accumulate the prior measurements' contents.
            std::fs::write(root.join("src/current.ts"), &bytes).unwrap();
            current = scan_paths(root, &policy, &current, &edit_path, &Collect::default())
                .unwrap()
                .state;
            assert_eq!(current.get(&path).unwrap().content, ContentKey::of(&bytes));
        }
        assert_eq!(current.path_count(), 100_000);
        assert!(retained(&current) < before_bytes / 128);
    }

    #[test]
    fn stale_descendant_event_does_not_discard_another_edit() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("a"), b"a\n").unwrap();
        std::fs::write(root.join("c.ts"), b"old\n").unwrap();
        let policy = ScanPolicy::default();
        let sink = Collect::default();
        let previous = scan(root, &policy, None, &sink).unwrap().state;
        std::fs::write(root.join("c.ts"), b"new content\n").unwrap();

        let partial = scan_paths(
            root,
            &policy,
            &previous,
            &[b"a/b.ts".to_vec(), b"c.ts".to_vec()],
            &sink,
        )
        .unwrap();
        let cold = scan(root, &policy, None, &sink).unwrap();
        assert_eq!(partial.changed, [b"c.ts".to_vec()]);
        assert_eq!(members(&partial.state), members(&cold.state));
    }

    #[test]
    fn a_path_scan_equals_a_full_scan_under_the_same_rules() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let write = |path: &str, bytes: &[u8]| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        };
        write(".gitignore", b"ignored/\n*.log\n");
        write("src/a.rs", b"fn a() {}\n");
        write("docs/one.txt", b"one\n");
        write("docs/two.txt", b"two\n");
        let policy = ScanPolicy {
            max_indexed_len: 2048,
            ..ScanPolicy::default()
        };
        let sink = Collect::default();
        let mut state = aged(&scan(root, &policy, None, &sink).unwrap().state);

        // Each step changes the tree, then brings the state up to date for
        // the paths a watcher would report, and must match a full scan.
        let mut late_nul = vec![b'x'; 1500];
        late_nul[1400] = 0;
        let steps: Vec<Step<'_>> = vec![
            (
                Box::new(|| write("src/a.rs", b"fn changed() {}\n")),
                vec!["src/a.rs"],
                vec!["src/a.rs"],
            ),
            (
                // Build output and ignored files never become members.
                Box::new(|| {
                    write("target/debug/gen.rs", b"fn gen() {}\n");
                    write("ignored/x.rs", b"no\n");
                    write("run.log", b"no\n");
                }),
                vec!["target/debug/gen.rs", "ignored/x.rs", "run.log", "target"],
                vec![],
            ),
            (
                Box::new(|| write("src/big.rs", &vec![b'y'; 4096])),
                vec!["src/big.rs"],
                vec!["src/big.rs"],
            ),
            (
                // A NUL past the first KiB is judged as the full scan judges it.
                Box::new(move || write("src/late.rs", &late_nul)),
                vec!["src/late.rs"],
                vec!["src/late.rs"],
            ),
            (
                // A removed folder takes its files with it.
                Box::new(|| std::fs::remove_dir_all(root.join("docs")).unwrap()),
                vec!["docs"],
                vec!["docs/one.txt", "docs/two.txt"],
            ),
            (
                // A folder that appears is walked whole.
                Box::new(|| {
                    write("lib/nested/deep.rs", b"fn deep() {}\n");
                    write("lib/top.rs", b"fn top() {}\n");
                }),
                vec!["lib"],
                vec!["lib/nested/deep.rs", "lib/top.rs"],
            ),
        ];
        for (index, (mutate, reported, expected)) in steps.into_iter().enumerate() {
            mutate();
            let reported = reported
                .iter()
                .map(|path| path.as_bytes().to_vec())
                .collect::<Vec<_>>();
            let partial = scan_paths(root, &policy, &state, &reported, &sink).unwrap();
            let full = scan(root, &policy, None, &sink).unwrap();
            assert_eq!(
                members(&partial.state),
                members(&full.state),
                "step {index}"
            );
            let changed = partial
                .changed
                .iter()
                .map(|path| String::from_utf8_lossy(path).into_owned())
                .collect::<Vec<_>>();
            assert_eq!(changed, expected, "step {index}");
            state = aged(&partial.state);
        }
        assert_eq!(state.get(b"src/big.rs").unwrap().kind, PathKind::Oversize);
    }

    #[test]
    fn a_checkout_inside_another_ignores_the_outer_rules() {
        let outer = tempfile::tempdir().unwrap();
        std::fs::write(outer.path().join(".gitignore"), b"vendor/\n*.log\n").unwrap();
        let root = outer.path().join("nested");
        let write = |path: &str, bytes: &[u8]| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        };
        write("vendor/lib.rs", b"fn lib() {}\n");
        write("run.log", b"log\n");
        // Not a repository: the outer `.gitignore` applies, as it does to the
        // project walk.
        let plain = scan(&root, &ScanPolicy::default(), None, &Collect::default()).unwrap();
        assert!(plain.state.get(b"vendor/lib.rs").is_none());
        // A linked worktree's `.git` file makes it a repository, whose rules
        // stop at its root.
        write(".git", b"gitdir: /nowhere\n");
        let checkout = scan(&root, &ScanPolicy::default(), None, &Collect::default()).unwrap();
        assert!(checkout.state.get(b"vendor/lib.rs").is_some());
        assert!(checkout.state.get(b"run.log").is_some());
    }

    /// Windows spells one folder several ways: with the `\\?\` prefix that
    /// `canonicalize` returns, without it, or with another drive-letter
    /// case. Every spelling of the root records the same members, and a
    /// linked worktree whose `.git` file names its Git folder as Git for
    /// Windows writes it (`C:/...`, forward slashes) stays out.
    #[cfg(windows)]
    #[test]
    fn every_spelling_of_a_windows_root_records_the_same_members() {
        let dir = tempfile::tempdir().unwrap();
        let verbatim = std::fs::canonicalize(dir.path()).unwrap();
        let spelled = verbatim.to_str().unwrap();
        let plain = PathBuf::from(
            spelled
                .strip_prefix(r"\\?\")
                .filter(|rest| rest.as_bytes().get(1) == Some(&b':'))
                .unwrap_or_else(|| panic!("not a verbatim drive path: {spelled}")),
        );
        let plain_spelled = plain.to_str().unwrap();
        let other_case = PathBuf::from(format!(
            "{}{}",
            if plain_spelled.as_bytes()[0].is_ascii_uppercase() {
                plain_spelled[..1].to_ascii_lowercase()
            } else {
                plain_spelled[..1].to_ascii_uppercase()
            },
            &plain_spelled[1..]
        ));
        let write = |path: &str, bytes: &[u8]| {
            let path = plain.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        };
        std::fs::create_dir_all(plain.join(".git/worktrees/w")).unwrap();
        write(".gitignore", b"ignored/\n");
        write("src/a.rs", b"fn a() {}\n");
        write("Docs/Read Me.md", b"a space and capitals\n");
        write("ignored/x.rs", b"no");
        let worktree_git_dir = plain
            .join(".git")
            .join("worktrees")
            .join("w")
            .to_str()
            .unwrap()
            .replace('\\', "/");
        write("w/.git", format!("gitdir: {worktree_git_dir}\n").as_bytes());
        write("w/inner.rs", b"no");

        let policy = ScanPolicy::default();
        let sink = Collect::default();
        let first = scan(&plain, &policy, None, &sink).unwrap();
        assert_eq!(
            paths(&first.state),
            [".gitignore", "Docs/Read Me.md", "src/a.rs"]
        );
        for root in [&verbatim, &other_case] {
            let again = scan(root, &policy, None, &sink).unwrap();
            assert_eq!(
                members(&again.state),
                members(&first.state),
                "{}",
                root.display()
            );
            // A path scan from this spelling keeps every member as it is.
            let reported = [b"src".to_vec(), b"Docs/Read Me.md".to_vec(), b"w".to_vec()];
            let partial = scan_paths(root, &policy, &aged(&first.state), &reported, &sink).unwrap();
            assert_eq!(
                members(&partial.state),
                members(&first.state),
                "{}",
                root.display()
            );
            assert!(partial.changed.is_empty(), "{:?}", partial.changed);
        }
    }

    #[test]
    fn a_submodule_is_a_member_and_a_linked_worktree_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let write = |path: &str, bytes: &[u8]| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        };
        write(".git/HEAD", b"ref: refs/heads/main\n");
        write("src/a.rs", b"fn a() {}\n");
        // A submodule: its git dir lives under the common dir's `modules/`.
        std::fs::create_dir_all(root.join(".git/modules/sub")).unwrap();
        write("sub/.git", b"gitdir: ../.git/modules/sub\n");
        write("sub/lib.rs", b"pub fn lib() {}\n");
        // A linked worktree of this repository: another checkout's files.
        std::fs::create_dir_all(root.join(".git/worktrees/w")).unwrap();
        write("w/.git", b"gitdir: ../.git/worktrees/w\n");
        write("w/inner.rs", b"fn inner() {}\n");

        let scanned = scan(root, &ScanPolicy::default(), None, &Collect::default()).unwrap();
        assert_eq!(
            paths(&scanned.state),
            vec!["src/a.rs".to_string(), "sub/lib.rs".to_string()]
        );
    }

    #[test]
    fn a_linked_worktree_below_a_package_folder_is_not_a_member() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        let write = |path: &str, bytes: &[u8]| {
            let path = repo.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        };
        write(".git/worktrees/review/commondir", b"../..\n");
        write("package/lib.ts", b"export {}\n");
        write(
            "package/review/.git",
            b"gitdir: ../../.git/worktrees/review\n",
        );
        write("package/review/package/lib.ts", b"export {}\n");
        // A submodule has a repository of its own and stays a member.
        std::fs::create_dir_all(repo.join(".git/modules/sub")).unwrap();
        write("package/sub/.git", b"gitdir: ../../.git/modules/sub\n");
        write("package/sub/lib.ts", b"export {}\n");

        let scan = |root: &Path| {
            scan(root, &ScanPolicy::default(), None, &Collect::default())
                .unwrap()
                .state
        };
        assert_eq!(
            paths(&scan(&repo.join("package"))),
            ["lib.ts", "sub/lib.ts"]
        );
        // The worktree's own package folder is scanned when it is the root.
        assert_eq!(
            paths(&scan(&repo.join("package/review/package"))),
            ["lib.ts"]
        );
    }

    #[test]
    fn folders_named_like_database_files_are_members() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join(".git")).unwrap();
        let write = |path: &str| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"fn f() {}\n").unwrap();
        };
        let expected = [
            "cache.sqlite3/lib.rs",
            "crates/raft-wal/src/lib.rs",
            "internal.db/lib.rs",
            "packages/event-journal/lib.rs",
        ];
        for path in expected {
            write(path);
        }
        // Databases stay out by their own names, inside such a folder too.
        for path in ["internal.db/state.db", "state.db-wal", "state.sqlite"] {
            write(path);
        }

        let policy = ScanPolicy::default();
        let sink = Collect::default();
        let scanned = scan(root, &policy, None, &sink).unwrap().state;
        assert_eq!(paths(&scanned), expected);

        // An event for one such folder walks it under the same rules.
        write("internal.db/added.rs");
        let partial = scan_paths(root, &policy, &scanned, &[b"internal.db".to_vec()], &sink);
        assert_eq!(partial.unwrap().changed, [b"internal.db/added.rs".to_vec()]);
    }

    #[test]
    fn admits_what_the_rules_admit_and_reuses_unchanged_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // A repository, so folders above the temporary root cannot change
        // what it admits.
        std::fs::create_dir(root.join(".git")).unwrap();
        let write = |path: &str, bytes: &[u8]| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        };
        write(".gitignore", b"ignored/\n*.log\n");
        write(".aftignore", b"secret.txt\n");
        write("src/a.rs", b"fn a() {}\n");
        write("src/b.rs", b"fn a() {}\n");
        write("src/.hidden.rs", b"fn hidden() {}\n");
        write("ignored/x.rs", b"no");
        write("run.log", b"no");
        write("secret.txt", b"no");
        write("state.db", b"no");
        write("state.db-wal", b"no");
        write(".DS_Store", b"no");
        write("blob.bin", &[0, 159, 146, 150, 0, 0]);
        write("big.txt", &vec![b'x'; 2048]);
        write(".git/config", b"no");
        // A linked worktree of this repository nested inside it.
        std::fs::create_dir_all(root.join(".git/worktrees/w")).unwrap();
        write("w/.git", b"gitdir: ../.git/worktrees/w\n");
        write("w/inner.rs", b"no");
        // Another repository nested inside it stays a member.
        write("vendor/lib/.git/HEAD", b"ref: refs/heads/main\n");
        write("vendor/lib/lib.rs", b"pub fn lib() {}\n");
        // Dependency and build folders are never members, ignored or not;
        // a file merely named like one is.
        write("web/node_modules/pkg/index.js", b"no");
        write("crates/x/target/debug/out.rs", b"no");
        write("app/dist/bundle.js", b"no");
        write("tool/build/gen.rs", b"no");
        write("py/.venv/lib.py", b"no");
        write("docs/build", b"a file named build\n");
        #[cfg(unix)]
        std::os::unix::fs::symlink("src/a.rs", root.join("link.rs")).unwrap();

        let policy = ScanPolicy {
            max_indexed_len: 1024,
            ..ScanPolicy::default()
        };
        let get = |state: &CheckoutState, path: &str| state.get(path.as_bytes()).unwrap().clone();
        let sink = Collect::default();
        let first = scan(root, &policy, None, &sink).unwrap();
        #[cfg(unix)]
        {
            let link = get(&first.state, "link.rs");
            assert_eq!(
                (link.kind, link.link.as_slice()),
                (PathKind::Symlink, &b"src/a.rs"[..])
            );
        }
        let mut expected = vec![
            ".aftignore",
            ".gitignore",
            "big.txt",
            "blob.bin",
            "docs/build",
            "src/.hidden.rs",
            "src/a.rs",
            "src/b.rs",
            "vendor/lib/lib.rs",
        ];
        if cfg!(unix) {
            expected.insert(5, "link.rs");
        }
        assert_eq!(paths(&first.state), expected);
        assert_eq!(get(&first.state, "big.txt").kind, PathKind::Oversize);
        assert_eq!(get(&first.state, "blob.bin").kind, PathKind::Binary);
        assert_eq!(
            get(&first.state, "src/a.rs").content,
            get(&first.state, "src/b.rs").content
        );
        // Every read file is handed over with its path; the oversize file is
        // never read. `docs/build` is the one added member.
        assert_eq!(sink.calls.load(Ordering::Relaxed), 8);
        assert_eq!(first.counters.read, 8);
        assert_eq!(
            sink.read.lock().unwrap()[&b"blob.bin"[..]].1,
            ContentKind::Binary
        );
        assert_eq!(first.counters.oversize, 1);

        // Unchanged files are reused unread; an edit is read again. On
        // Windows the change journal's update sequence number (USN) is what
        // proves them unchanged.
        write("src/a.rs", b"fn changed() {}\n");
        let second = scan(root, &policy, Some(&aged(&first.state)), &sink).unwrap();
        assert_eq!(second.counters.read, 1, "{:?}", second.counters);
        assert_eq!(second.counters.reused, 8);
        assert_ne!(
            get(&second.state, "src/a.rs").content,
            get(&first.state, "src/a.rs").content
        );

        // The file just read is still racy, so it proves nothing and is
        // read again; reused records keep their old evidence.
        let third = scan(root, &policy, Some(&second.state), &sink).unwrap();
        assert_eq!((third.counters.reused, third.counters.read), (8, 1));
        let contents = |state: &CheckoutState| {
            state
                .paths()
                .iter()
                .map(|record| (record.path.clone(), record.kind, record.content))
                .collect::<Vec<_>>()
        };
        assert_eq!(contents(&third.state), contents(&second.state));
    }

    #[test]
    fn a_changed_size_limit_reclassifies_unchanged_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("big.txt"), vec![b'x'; 2048]).unwrap();
        std::fs::write(root.join("small.txt"), b"small").unwrap();
        let limit = |max_indexed_len| ScanPolicy {
            max_indexed_len,
            ..ScanPolicy::default()
        };
        let kind = |state: &CheckoutState, path: &str| state.get(path.as_bytes()).unwrap().kind;
        let sink = Collect::default();
        let first = scan(root, &limit(1024), None, &sink).unwrap();
        assert_eq!(kind(&first.state, "big.txt"), PathKind::Oversize);

        // Raising the limit reads the file that was too large, though its
        // bytes did not change; the other file is reused unread.
        let raised = scan(root, &limit(4096), Some(&aged(&first.state)), &sink).unwrap();
        assert_eq!(kind(&raised.state, "big.txt"), PathKind::Text);
        assert_eq!((raised.counters.read, raised.counters.reused), (1, 1));
        assert_eq!(
            sink.read.lock().unwrap()[&b"big.txt"[..]].2.len(),
            2048,
            "the reclassified file was handed over whole"
        );

        // Lowering it again makes it oversize without reading it.
        let lowered = scan(root, &limit(1024), Some(&aged(&raised.state)), &sink).unwrap();
        assert_eq!(kind(&lowered.state, "big.txt"), PathKind::Oversize);
        assert_eq!((lowered.counters.read, lowered.counters.reused), (0, 1));
    }

    fn admits_rust(path: &[u8]) -> bool {
        path.ends_with(b".rs")
    }

    #[test]
    fn path_read_limit_keeps_oversized_members_without_reading() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let project = root.join("project.csproj");
        std::fs::write(&project, vec![b'x'; 65_537]).unwrap();
        std::fs::write(root.join("other.xml"), vec![b'x'; 65_537]).unwrap();
        let policy = ScanPolicy {
            read_limit: Some(|path| path.ends_with(b".csproj").then_some(65_536)),
            ..ScanPolicy::default()
        };
        let sink = Collect::default();
        let first = scan(root, &policy, None, &sink).unwrap();
        assert_eq!(first.counters.read, 1);
        assert_eq!(
            first.state.get(b"project.csproj").unwrap().kind,
            PathKind::Oversize
        );
        assert!(
            !sink
                .read
                .lock()
                .unwrap()
                .contains_key(b"project.csproj".as_slice())
        );
        std::fs::write(&project, vec![b'x'; 65_536]).unwrap();
        let second = scan_paths(
            root,
            &policy,
            &first.state,
            &[b"project.csproj".to_vec()],
            &sink,
        )
        .unwrap();
        assert_eq!(second.counters.read, 1);
        assert_eq!(
            second.state.get(b"project.csproj").unwrap().kind,
            PathKind::Text
        );
    }

    #[test]
    fn admitted_paths_are_read_past_the_index_limit_up_to_the_read_limit() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("big.rs"), vec![b'x'; 2048]).unwrap();
        std::fs::write(root.join("big.txt"), vec![b'x'; 2048]).unwrap();
        std::fs::write(root.join("huge.rs"), vec![b'x'; 8192]).unwrap();
        let policy = |read_large: Option<fn(&[u8]) -> bool>| ScanPolicy {
            max_indexed_len: 1024,
            max_read_len: 4096,
            read_large,
            ..ScanPolicy::default()
        };
        let get = |state: &CheckoutState, path: &str| state.get(path.as_bytes()).unwrap().clone();
        let sink = Collect::default();
        let first = scan(root, &policy(Some(admits_rust)), None, &sink).unwrap();

        // An admitted path past the index limit is read whole, with the key
        // of its bytes, and handed over as large text.
        let big = get(&first.state, "big.rs");
        assert_eq!(big.kind, PathKind::Large);
        assert_eq!(big.content, ContentKey::of(&vec![b'x'; 2048]));
        let read = sink.read.lock().unwrap()[&b"big.rs"[..]].clone();
        assert_eq!((read.1, read.2.len()), (ContentKind::Large, 2048));
        // A path not admitted, or one past the read limit, is not read.
        assert_eq!(get(&first.state, "big.txt").kind, PathKind::Oversize);
        assert_eq!(get(&first.state, "huge.rs").kind, PathKind::Oversize);
        assert!(!sink.read.lock().unwrap().contains_key(&b"huge.rs"[..]));
        assert_eq!(first.counters.read, 1);

        // Unchanged, the large file is reused unread with its key.
        let again = scan(
            root,
            &policy(Some(admits_rust)),
            Some(&aged(&first.state)),
            &sink,
        )
        .unwrap();
        assert_eq!(again.counters.read, 0);
        let reused = get(&again.state, "big.rs");
        assert_eq!((reused.kind, reused.content), (big.kind, big.content));

        // A policy that stops admitting it makes it unread, and admitting it
        // again reads it, though its bytes never changed.
        let unread = scan(root, &policy(None), Some(&aged(&again.state)), &sink).unwrap();
        assert_eq!(get(&unread.state, "big.rs").kind, PathKind::Oversize);
        assert_eq!(unread.counters.read, 0);
        let reread = scan(
            root,
            &policy(Some(admits_rust)),
            Some(&aged(&unread.state)),
            &sink,
        )
        .unwrap();
        assert_eq!(get(&reread.state, "big.rs").kind, PathKind::Large);
        assert_eq!(reread.counters.read, 1);

        // Raising the index limit past it makes it ordinary indexed text.
        let raised = ScanPolicy {
            max_indexed_len: 4096,
            ..policy(Some(admits_rust))
        };
        let indexed = scan(root, &raised, Some(&aged(&reread.state)), &sink).unwrap();
        assert_eq!(get(&indexed.state, "big.rs").kind, PathKind::Text);
        assert_eq!(
            indexed.counters.read, 2,
            "big.rs and big.txt are read again"
        );
    }
}
