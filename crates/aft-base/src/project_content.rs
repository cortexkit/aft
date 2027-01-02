//! Files that must not be opened as project source by indexers and walkers.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, RwLock};

use crate::cortexkit_data::AgentWorkspace;
use crate::memory::MemoryEstimate;

fn storage_roots() -> &'static RwLock<BTreeSet<PathBuf>> {
    static ROOTS: OnceLock<RwLock<BTreeSet<PathBuf>>> = OnceLock::new();
    ROOTS.get_or_init(RwLock::default)
}

/// Estimate the history of known storage roots without resolving any paths.
pub fn storage_roots_memory() -> MemoryEstimate {
    measure_storage_roots(storage_roots())
}

fn measure_storage_roots(roots: &RwLock<BTreeSet<PathBuf>>) -> MemoryEstimate {
    let Ok(roots) = roots.try_read() else {
        return MemoryEstimate::busy();
    };
    let bytes = roots
        .iter()
        .map(|path| path.capacity() + size_of::<PathBuf>())
        .sum::<usize>();
    MemoryEstimate::partial(bytes as u64)
        .count("entries", roots.len())
        .gap("btree_nodes_and_spare_capacity")
}

#[cfg(test)]
mod census_tests {
    use super::*;

    #[test]
    fn owner_census_storage_roots_grow_shrink_and_skip_busy() {
        let roots = RwLock::new(BTreeSet::new());
        let before = measure_storage_roots(&roots);
        let mut locked = roots.write().unwrap();
        locked.insert(PathBuf::from("storage-root"));
        assert_eq!(measure_storage_roots(&roots).status, "busy");
        drop(locked);
        let filled = measure_storage_roots(&roots);
        assert_eq!(filled.counts["entries"], 1);
        assert!(filled.estimated_bytes > before.estimated_bytes);
        roots.write().unwrap().clear();
        assert_eq!(measure_storage_roots(&roots), before);
    }
}

/// Retain resolved storage roots even after reconfiguration: old readers and
/// databases can remain alive while a new route starts using another root.
pub fn register_storage_root(path: &Path) {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        return;
    };
    if storage_roots()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .contains(&absolute)
    {
        // The absolute spelling is retained together with its canonical one,
        // so a repeat registration adds nothing and can skip the realpath
        // probe that produced them.
        return;
    }
    #[cfg(any(test, feature = "test-support"))]
    REGISTER_CANONICALIZATIONS.with(|count| count.set(count.get() + 1));
    let canonical =
        crate::production_storage::canonicalized_with(&absolute, &|p| p.canonicalize().ok());
    let mut roots = storage_roots().write().unwrap_or_else(|p| p.into_inner());
    roots.insert(absolute);
    roots.insert(canonical);
}

/// A walk-scoped boundary that skips nested linked worktrees of this
/// repository: directories under the project root whose `.git` is a file
/// naming this repository's common git dir `worktrees/` entry (the layout
/// `git worktree add` creates). Indexing those checkouts again duplicates
/// every file, so every content-reading walker prunes them; an explicitly
/// named target inside one still walks, because the boundary only prunes
/// entries below the walk's own root, never the root itself.
///
/// Not a worktree root: a nested independent repository (its own `.git`
/// directory, or a `.git` file naming another common dir), a submodule
/// (its gitdir lives under `.git/modules/`, not `worktrees/`), and the
/// boundary's own root.
///
/// The check is cheap by construction: a directory is only examined past one
/// `symlink_metadata` when it holds a `.git` entry that is a file, the
/// repository's common dir is resolved once per boundary, and each verdict is
/// cached per directory for the boundary's life (one walk, or one watcher
/// filter call).
pub struct NestedWorktreeBoundary {
    root: PathBuf,
    common_dir: OnceLock<Option<PathBuf>>,
    verdicts: Mutex<HashMap<PathBuf, bool>>,
}

impl NestedWorktreeBoundary {
    /// One boundary per walk, rooted at the walk's root. The root itself is
    /// never reported, so a project opened inside a worktree still walks.
    pub fn for_root(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            common_dir: OnceLock::new(),
            verdicts: Mutex::new(HashMap::new()),
        }
    }

    fn common_dir(&self) -> Option<&Path> {
        self.common_dir
            .get_or_init(|| project_git_common_dir(&self.root))
            .as_deref()
    }

    /// True when `dir` itself is a nested linked worktree of this repository.
    /// Only directories below the walk root are ever reported; callers check
    /// `entry.depth() > 0` (or an equivalent) so the named root of an
    /// explicitly targeted walk is always admitted.
    pub fn is_nested_worktree_root(&self, dir: &Path) -> bool {
        if dir == self.root {
            return false;
        }
        if let Some(verdict) = self
            .verdicts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(dir)
        {
            return *verdict;
        }
        #[cfg(any(test, feature = "test-support"))]
        WORKTREE_CHECKS.with(|count| count.set(count.get() + 1));
        // Gate the `.git` file read on the entry existing as a file: ordinary
        // directories cost one metadata probe and never resolve the common dir.
        let verdict = std::fs::symlink_metadata(dir.join(".git"))
            .is_ok_and(|metadata| metadata.is_file())
            && self
                .common_dir()
                .is_some_and(|common| worktree_gitdir_points_at(dir, common));
        self.verdicts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(dir.to_path_buf(), verdict);
        verdict
    }

    /// True when `path` is at or under a nested linked worktree of this
    /// repository. The boundary root itself never counts, even when the
    /// project is opened inside a worktree.
    pub fn is_under_nested_worktree(&self, path: &Path) -> bool {
        let mut current = Some(path);
        while let Some(dir) = current {
            if dir == self.root || !dir.starts_with(&self.root) {
                return false;
            }
            if self.is_nested_worktree_root(dir) {
                return true;
            }
            current = dir.parent();
        }
        false
    }
}

/// This repository's common git dir for walks rooted at `root`: the `.git`
/// directory of a main checkout, the `commondir` target of a linked-worktree
/// checkout, or a submodule admin dir for a submodule checkout. `None` when
/// no ancestor holds `.git`, so there is no repository whose worktrees could
/// be nested below the root.
pub fn project_git_common_dir(root: &Path) -> Option<PathBuf> {
    let mut current = if root.is_absolute() {
        root.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(root)
    };
    loop {
        let dot_git = current.join(".git");
        match std::fs::symlink_metadata(&dot_git) {
            Ok(metadata) if metadata.is_dir() => return canonicalized(&dot_git),
            Ok(metadata) if metadata.is_file() => {
                let target = read_gitdir_target(&dot_git)?;
                let target = if target.is_absolute() {
                    target
                } else {
                    current.join(target)
                };
                // A linked-worktree checkout names its admin dir, which carries
                // a `commondir` file pointing at the shared git dir. Anything
                // else (a submodule admin dir, for example) is its own common
                // dir.
                if let Some(common) = read_commondir_target(&target) {
                    let common = if common.is_absolute() {
                        common
                    } else {
                        target.join(common)
                    };
                    return canonicalized(&common);
                }
                return canonicalized(&target);
            }
            Ok(_) => return None,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let Some(parent) = current.parent().map(Path::to_path_buf) else {
                    return None;
                };
                current = parent;
            }
            Err(_) => return None,
        }
    }
}

/// True when `dir/.git` is a file whose `gitdir:` resolves to
/// `<common_dir>/worktrees/<name>`. Relative gitdir lines resolve against
/// `dir`, matching git; both sides are canonical, so symlinked checkouts and
/// platform spellings compare equal.
fn worktree_gitdir_points_at(dir: &Path, common_dir: &Path) -> bool {
    let target = match read_gitdir_target(&dir.join(".git")) {
        Some(target) => target,
        None => return false,
    };
    let target = if target.is_absolute() {
        target
    } else {
        dir.join(target)
    };
    worktree_common_candidate(&target).is_some_and(|candidate| candidate == *common_dir)
}

/// The canonical common dir when `gitdir_target` names a linked-worktree
/// admin dir (`<common>/worktrees/<name>`); `None` for submodule-style and
/// other gitdirs. Pure path logic, so Windows spellings (forward slashes,
/// drive paths) are covered without touching the filesystem.
fn worktree_common_candidate(gitdir_target: &Path) -> Option<PathBuf> {
    let worktrees = gitdir_target.parent()?;
    if worktrees.file_name()? != std::ffi::OsStr::new("worktrees") {
        return None;
    }
    canonicalized(worktrees.parent()?)
}

fn canonicalized(path: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(path).ok()
}

/// Parse a `.git` file's `gitdir:` line into its (possibly relative) target.
/// The read is capped: a `.git` file is one short line, never bulk data.
fn read_gitdir_target(dot_git: &Path) -> Option<PathBuf> {
    parse_gitdir_bytes(&capped_read(dot_git, 4096)?)
}

/// The `commondir` file a linked worktree's gitdir carries, naming the shared
/// git dir (absolute, or relative to the gitdir).
fn read_commondir_target(gitdir: &Path) -> Option<PathBuf> {
    let bytes = capped_read(&gitdir.join("commondir"), 4096)?;
    let line = bytes.split(|byte| *byte == b'\n').next()?;
    let trimmed = trim_ascii_whitespace(line);
    if trimmed.is_empty() {
        return None;
    }
    bytes_to_path(trimmed)
}

fn parse_gitdir_bytes(bytes: &[u8]) -> Option<PathBuf> {
    let line = bytes.split(|byte| *byte == b'\n').next()?;
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let line = trim_ascii_whitespace(line);
    let rest = trim_ascii_whitespace(line.strip_prefix(b"gitdir:")?);
    if rest.is_empty() {
        return None;
    }
    bytes_to_path(rest)
}

fn trim_ascii_whitespace(mut bytes: &[u8]) -> &[u8] {
    while let Some((first, rest)) = bytes.split_first() {
        if first.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    while let Some((last, rest)) = bytes.split_last() {
        if last.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

#[cfg(unix)]
fn bytes_to_path(bytes: &[u8]) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    Some(PathBuf::from(std::ffi::OsString::from_vec(bytes.to_vec())))
}

#[cfg(not(unix))]
fn bytes_to_path(bytes: &[u8]) -> Option<PathBuf> {
    std::str::from_utf8(bytes).ok().map(PathBuf::from)
}

fn capped_read(path: &Path, cap: u64) -> Option<Vec<u8>> {
    use std::io::Read;
    let file = crate::bounded_io::open_content_file(path).ok()?;
    let mut bytes = Vec::new();
    file.take(cap).read_to_end(&mut bytes).ok()?;
    Some(bytes)
}
// Test hook counting realpath probes for storage-root registration. The
// health rollup resolves process-wide storage paths once per tick, so one
// tick over many contexts sharing a root must barely move this count.
#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static REGISTER_CANONICALIZATIONS: std::cell::Cell<u64> =
        const { std::cell::Cell::new(0) };
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static WORKTREE_CHECKS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// How many paths this thread has looked up for a nested worktree's `.git`.
#[cfg(any(test, feature = "test-support"))]
pub fn worktree_checks_for_test() -> u64 {
    WORKTREE_CHECKS.with(|count| count.get())
}

#[cfg(any(test, feature = "test-support"))]
pub fn register_canonicalizations_for_test() -> u64 {
    REGISTER_CANONICALIZATIONS.with(|count| count.get())
}

#[cfg(any(test, feature = "test-support"))]
pub fn reset_register_canonicalizations_for_test() {
    REGISTER_CANONICALIZATIONS.with(|count| count.set(0));
}

/// SQLite uses `-shm` files as shared-memory indexes and protects them with
/// process-wide file locks on macOS and Linux. Closing any descriptor to one of
/// these files, even a read-only indexing probe, releases SQLite's locks. A
/// second connection can then shrink the shared file and crash the first with
/// SIGBUS when it reads the old mapping. Reject databases and their sidecars
/// before binary detection, which would already open and close them. Internal
/// storage is also excluded wholesale so its generated source and cache files
/// never feed back into project indexing.
/// Walkers use the guarded readers' admission check to skip known live-file
/// aliases before scheduling source reads or reusing cached entries.
pub fn is_excluded(path: &Path) -> bool {
    admit(path, None).is_err()
}

pub fn is_excluded_with_file_type(path: &Path, file_type: Option<&std::fs::FileType>) -> bool {
    admit(path, file_type).is_err()
}

/// Prefilter a directory entry without refreshing the sidecar list for every
/// hard link. Never rely on this check to open a file.
pub fn is_excluded_walk_entry(
    path: &Path,
    file_type: Option<&std::fs::FileType>,
    sidecars: &crate::live_db_files::WalkSidecarRefresh,
) -> bool {
    admit_using(path, file_type, false, |path, metadata| {
        crate::live_db_files::is_live_sqlite_walk_entry_with_metadata(path, metadata, sidecars)
    })
    .is_err()
}

/// Watcher events can name vanished directories. A SQLite suffix only excludes
/// a known non-directory; an unknown type must still trigger reconciliation.
/// Unlike source walks, this check does not scan live SQLite identities.
pub fn is_excluded_event(path: &Path) -> bool {
    is_cortexkit_data_read_denied(path)
        || crate::watcher_markers::is_marker_path(path)
        || is_storage_path(path)
        || crate::os_metadata::is_os_metadata_path(path)
        || crate::live_db_files::is_registered_file_path(path)
        || has_sqlite_suffix(path) && path.metadata().is_ok_and(|metadata| !metadata.is_dir())
}

/// The part of a walk's admission of a regular file that its path decides
/// alone: AFT's own storage, watcher markers, OS metadata files, SQLite file
/// names and registered database paths. It skips the inode check a walk
/// makes for a file hard-linked to a live database, so use it only for paths
/// another scan already admitted and read, such as an index-store
/// checkout's members.
pub fn is_excluded_file_by_path(path: &Path) -> bool {
    is_cortexkit_data_read_denied(path)
        || crate::watcher_markers::is_marker_path(path)
        || is_storage_path(path)
        || crate::os_metadata::is_os_metadata_path(path)
        || has_sqlite_suffix(path)
        || crate::live_db_files::is_registered_file_path(path)
}

thread_local! {
    static CLOSE_CORTEXKIT_DATA: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static AGENT_WORKSPACE: std::cell::RefCell<Option<AgentWorkspace>> =
        const { std::cell::RefCell::new(None) };
}

/// The agent's working folder that the work on this thread may treat as its
/// own project. A thread that carries none keeps the folder protected.
#[doc(hidden)]
pub fn own_agent_workspace() -> Option<AgentWorkspace> {
    AGENT_WORKSPACE.with(|slot| slot.borrow().clone())
}

/// Set [`own_agent_workspace`] for this thread and return the earlier one,
/// which the caller restores.
#[doc(hidden)]
pub fn replace_own_agent_workspace(own: Option<AgentWorkspace>) -> Option<AgentWorkspace> {
    AGENT_WORKSPACE.with(|slot| slot.replace(own))
}

/// Restores the thread's earlier [`own_agent_workspace`] when dropped.
#[doc(hidden)]
pub struct OwnWorkspaceGuard(Option<AgentWorkspace>, std::marker::PhantomData<*const ()>);

impl Drop for OwnWorkspaceGuard {
    fn drop(&mut self) {
        replace_own_agent_workspace(self.0.take());
    }
}

/// Let this thread work for the project at `root` alone, such as to fill its
/// index, until the guard is dropped.
#[doc(hidden)]
#[must_use]
pub fn work_for_project(root: &Path) -> OwnWorkspaceGuard {
    let own = AgentWorkspace::of_project(root, || crate::policy_path::policy_path(root), &home());
    OwnWorkspaceGuard(replace_own_agent_workspace(own), std::marker::PhantomData)
}

/// Whether `path` lies in the working folder of an agent other than the one
/// that the work on this thread belongs to.
#[doc(hidden)]
pub fn is_foreign_agent_workspace(path: &Path) -> bool {
    !is_own_workspace(path)
        && cortexkit_roots()
            .data
            .iter()
            .any(|root| crate::cortexkit_data::in_agent_workspace(root, path))
}

fn is_own_workspace(path: &Path) -> bool {
    AGENT_WORKSPACE.with(|slot| slot.borrow().as_ref().is_some_and(|own| own.holds(path)))
}

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default()
}

/// Set the file-tool walk floor for this thread only. The request's read
/// fence installs and restores it when work moves between threads.
#[doc(hidden)]
pub fn set_close_cortexkit_data(close: bool) {
    CLOSE_CORTEXKIT_DATA.with(|slot| slot.set(close));
}

struct CortexkitRoots {
    data: Vec<PathBuf>,
    worktrees: Vec<PathBuf>,
    saved_outputs: Vec<PathBuf>,
}

fn cortexkit_roots() -> &'static CortexkitRoots {
    use crate::cortexkit_data::WORKTREES;
    use crate::policy_path::policy_path;

    static ROOTS: OnceLock<CortexkitRoots> = OnceLock::new();
    ROOTS.get_or_init(|| {
        let mut roots = CortexkitRoots {
            data: Vec::new(),
            worktrees: Vec::new(),
            saved_outputs: Vec::new(),
        };
        for folder in crate::cortexkit_data::saved_output_roots(&home()) {
            // A walk can report either spelling.
            let lexical = crate::path_identity::normalize_path(&folder);
            let resolved = policy_path(&folder);
            if lexical.is_absolute() && lexical != resolved {
                roots.saved_outputs.push(lexical);
            }
            roots.saved_outputs.push(resolved);
        }
        for data in crate::cortexkit_data::data_roots(&home()) {
            let resolved = policy_path(&data);
            roots.worktrees.push(policy_path(&data.join(WORKTREES)));
            let lexical = crate::path_identity::normalize_path(&data);
            if lexical.is_absolute() && lexical != resolved {
                // Path validation can keep the caller's spelling. If a data
                // root is reached through a link, its worktree pool needs the
                // same spelling as the matching data root.
                roots.worktrees.push(lexical.join(WORKTREES));
                roots.data.push(lexical);
            }
            roots.data.push(resolved);
        }
        roots
    })
}

/// Whether `path` is, or lies in, a folder where the runners save the whole
/// text of cut tool results. No walk, index or search may enter it: a file in
/// there belongs to one session. The exception is the one file that a `read`
/// or `grep` on this thread was allowed to open.
pub fn in_saved_outputs(path: &Path) -> bool {
    #[cfg(any(test, feature = "test-support"))]
    if crate::cortexkit_data::test_data_folders::current()
        .iter()
        .any(|data| path.starts_with(data.join(crate::cortexkit_data::SAVED_OUTPUTS)))
    {
        return !crate::task_temp_reads::is_admitted_saved_output(path);
    }
    cortexkit_roots()
        .saved_outputs
        .iter()
        .any(|root| crate::policy_path::contains_resolved(path, root))
        && !crate::task_temp_reads::is_admitted_saved_output(path)
}

/// Check the data-folder read rules before opening source files. Index builds
/// keep the fixed rules; file-tool walks can also close the whole folder.
pub fn is_cortexkit_data_read_denied(path: &Path) -> bool {
    use crate::cortexkit_data;
    use crate::policy_path::contains_resolved;

    let roots = cortexkit_roots();
    roots
        .data
        .iter()
        .any(|root| cortexkit_data::floor(root, path, false).is_some())
        && !roots
            .worktrees
            .iter()
            .any(|root| contains_resolved(path, root))
        && !(is_own_workspace(path) && resolves_into_own_workspace(path))
        || is_in_closed_cortexkit_data(path)
        || in_saved_outputs(path)
}

/// A walk or an index can name a file through a linked folder, which can lead
/// out of the agent's working folder. Only a protected name gets this far, so
/// other files cost no lookup.
fn resolves_into_own_workspace(path: &Path) -> bool {
    crate::policy_path::try_policy_path(path).is_ok_and(|resolved| is_own_workspace(&resolved))
}

pub fn is_in_closed_cortexkit_data(path: &Path) -> bool {
    closes_cortexkit_data() && is_cortexkit_data_outside_carveouts(path)
}

/// Whether this request's walks keep out of the CortexKit data folder.
pub fn closes_cortexkit_data() -> bool {
    CLOSE_CORTEXKIT_DATA.with(std::cell::Cell::get)
}

/// Test an indexed path without consulting the calling thread's setting. Index
/// readers may use this check on a helper after capturing the request's
/// setting. A helper that does not carry the request's own agent workspace
/// keeps that folder closed.
pub fn is_cortexkit_data_outside_carveouts(path: &Path) -> bool {
    cortexkit_data_floor_root(path).is_some()
}

#[doc(hidden)]
pub fn cortexkit_data_floor_root(path: &Path) -> Option<&'static Path> {
    use crate::policy_path::contains_resolved;

    let roots = cortexkit_roots();
    let root = roots
        .data
        .iter()
        .find(|root| crate::cortexkit_data::closed_within(root, path, contains_resolved))?;
    (!is_own_workspace(path)
        && !crate::task_temp_reads::is_admitted_saved_output(path)
        && !roots
            .worktrees
            .iter()
            .any(|root| contains_resolved(path, root)))
    .then_some(root.as_path())
}

/// Whether whole-checkout counts can include closed files. No such files
/// can belong to a checkout in a carve-out or on an unrelated path.
pub fn intersects_closed_cortexkit_data(root: &Path) -> bool {
    closes_cortexkit_data() && root_may_contain_closed_cortexkit_data(root)
}

/// Whether closing CortexKit data could exclude files from this root. Index
/// coverage is shared by requests, so this does not depend on the setting.
pub fn root_may_contain_closed_cortexkit_data(root: &Path) -> bool {
    is_cortexkit_data_outside_carveouts(root)
        || cortexkit_roots()
            .data
            .iter()
            .any(|data| crate::policy_path::contains_resolved(data, root))
}

/// An explicitly named checkout or staging path may be readable even though
/// a walker must not open control files in its ancestors.
pub fn has_closed_cortexkit_ancestor(path: &Path) -> bool {
    closes_cortexkit_data() && path.ancestors().any(is_cortexkit_data_outside_carveouts)
}

/// Find the highest directory whose ignore rules may apply inside this carve-out.
pub(crate) fn cortexkit_ignore_boundary(path: &Path) -> Option<PathBuf> {
    use crate::policy_path::contains_resolved;

    #[cfg(windows)]
    let path = &crate::windows_path::normalize_windows_path(path);
    if !has_closed_cortexkit_ancestor(path) || is_in_closed_cortexkit_data(path) {
        return None;
    }
    let roots = cortexkit_roots();
    if let Some(staging) = roots
        .data
        .iter()
        .map(|root| root.join("staging"))
        .find(|root| path.starts_with(root))
    {
        return Some(staging);
    }
    if let Some(own) = own_agent_workspace() {
        // Like a worktree, the folder has its own ignore files, and those of
        // the closed folders above it do not apply. Keep the walk's spelling.
        let workspace = path
            .ancestors()
            .take_while(|dir| own.holds(dir))
            .last()
            .map(Path::to_path_buf);
        if workspace.is_some() {
            return workspace;
        }
    }
    let pool = roots
        .worktrees
        .iter()
        .find(|root| contains_resolved(path, root))?;
    // Worktrees can have different grouping depths. The repository marker
    // identifies the checkout without opening ignore files in the pool.
    let checkout = path
        .ancestors()
        .take_while(|dir| *dir != pool && contains_resolved(dir, pool))
        .find(|dir| dir.join(".git").exists() || dir.join(".jj").exists());
    Some(checkout.unwrap_or(path).to_path_buf())
}

fn is_storage_path(path: &Path) -> bool {
    storage_roots()
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .any(|root| path.starts_with(root))
}

/// Resolve aliases without opening file contents before checking retained stores.
pub fn storage_root_for_path(
    path: &Path,
    policy: &dyn crate::read_policy::StoragePathPolicy,
) -> Option<PathBuf> {
    let path = policy.identity(path);
    storage_roots()
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .find(|root| policy.contains(&path, root))
        .cloned()
}

fn is_excluded_file(path: &Path) -> bool {
    crate::os_metadata::is_os_metadata_path(path)
        || has_sqlite_suffix(path) && !path.is_dir()
        || crate::live_db_files::is_registered_file_path(path)
}

fn has_sqlite_suffix(path: &Path) -> bool {
    path.file_name().is_some_and(|name| {
        let name = name.as_encoded_bytes();
        [
            b"-wal".as_slice(),
            b"-shm",
            b"-journal",
            b".db",
            b".sqlite",
            b".sqlite3",
        ]
        .iter()
        .any(|suffix| {
            name.len() >= suffix.len()
                && name[name.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
        })
    })
}

fn is_excluded_file_with_metadata(
    path: &Path,
    file_type: Option<&std::fs::FileType>,
    metadata: Option<&std::fs::Metadata>,
) -> bool {
    crate::os_metadata::is_os_metadata_path(path)
        || has_sqlite_suffix(path)
            && !file_type.is_some_and(std::fs::FileType::is_dir)
            && !metadata.is_some_and(std::fs::Metadata::is_dir)
        || crate::live_db_files::is_registered_file_path(path)
}

/// Authorized task content is not project source, but must still be checked
/// before a pinned-directory permission probe opens and closes its descriptor.
pub fn is_sqlite_or_metadata(path: &Path) -> bool {
    is_excluded_file(path) || crate::live_db_files::is_live_sqlite_file(path)
}

/// Prefilter a recorded non-link entry without another filesystem lookup.
#[cfg(target_os = "linux")]
pub fn has_sqlite_or_metadata_name(path: &Path, is_dir: bool) -> bool {
    crate::os_metadata::is_os_metadata_path(path) || !is_dir && has_sqlite_suffix(path)
}

/// Only explicit, ownership-checked registered task artifacts may bypass the
/// storage root exclusion. SQLite names and aliases remain forbidden.
pub fn reader_bounded(
    path: &Path,
    deadline: Option<std::time::Instant>,
    authorized_task_artifact: bool,
) -> std::io::Result<crate::bounded_io::Reader> {
    admit_bounded(path, authorized_task_artifact, false)?;
    crate::bounded_io::reader(path, deadline)
}

/// Open a file discovered by a search only if its content is local.
pub fn reader_bounded_local(
    path: &Path,
    deadline: Option<std::time::Instant>,
) -> std::io::Result<crate::bounded_io::Reader> {
    admit_bounded(path, false, true)?;
    crate::bounded_io::reader(path, deadline)
}

fn admit_bounded(
    path: &Path,
    authorized_task_artifact: bool,
    local_only: bool,
) -> std::io::Result<()> {
    if authorized_task_artifact {
        if is_sqlite_or_metadata(path) || std::fs::symlink_metadata(path)?.file_type().is_symlink()
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "SQLite files and aliases are not readable task content",
            ));
        }
    } else {
        admit_using(
            path,
            None,
            local_only,
            crate::live_db_files::is_live_sqlite_file_with_metadata,
        )?;
    }
    #[cfg(any(test, feature = "test-support"))]
    record_open(path);
    Ok(())
}

/// Guard direct source reads as well as enumeration. Watcher deltas and queued
/// view work can hold paths admitted before storage was configured.
pub fn read(path: impl AsRef<Path>) -> std::io::Result<Vec<u8>> {
    let path = path.as_ref();
    let observed_file = admit_content(path)?;
    #[cfg(any(test, feature = "test-support"))]
    record_open(path);
    use std::io::Read;
    crate::io_accounting::WORK
        .content_reads
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut bytes = Vec::new();
    crate::task_temp_reads::open_with_observation(path, observed_file)?.read_to_end(&mut bytes)?;
    crate::io_accounting::WORK
        .content_read_bytes
        .fetch_add(bytes.len() as u64, std::sync::atomic::Ordering::Relaxed);
    Ok(bytes)
}

/// [`read`] a file of the project at `root` for that project's own index.
pub fn read_for(root: &Path, relative: impl AsRef<Path>) -> std::io::Result<Vec<u8>> {
    let _own = work_for_project(root);
    read(root.join(relative))
}

pub fn read_to_string(path: impl AsRef<Path>) -> std::io::Result<String> {
    String::from_utf8(read(path)?)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
}

pub fn open(path: impl AsRef<Path>) -> std::io::Result<std::fs::File> {
    open_with_metadata(path.as_ref()).map(|(file, _)| file)
}

/// Open as [`open`] and return the metadata already checked on the opened file.
pub fn open_with_metadata(path: &Path) -> std::io::Result<(std::fs::File, std::fs::Metadata)> {
    open_with_path_observation(path).map(|(file, metadata, _)| (file, metadata))
}

/// Also report whether admission saw a regular leaf before the checked open.
/// The observation is for ordering search results, not authorizing reads.
pub fn open_with_path_observation(
    path: &Path,
) -> std::io::Result<(std::fs::File, std::fs::Metadata, bool)> {
    let observed_file = admit_content(path)?;
    #[cfg(any(test, feature = "test-support"))]
    record_open(path);
    crate::io_accounting::WORK
        .content_reads
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let (file, metadata) = crate::task_temp_reads::open_with_metadata(path, observed_file)?;
    Ok((file, metadata, observed_file))
}

/// Observe regular local source metadata for a negative document filter. The
/// observation cannot authorize a read, a linked source, or a confined open.
pub fn stamp_for_document_rejection(
    path: &Path,
) -> std::io::Result<Option<crate::native_stat::NativeStat>> {
    if is_excluded_file_by_path(path)
        || crate::network_share::outside_allowance(path)
        || crate::task_temp_reads::check_path(path)?.is_some()
    {
        return Ok(None);
    }
    let metadata = crate::live_db_files::candidate_metadata(path)?;
    if !metadata.is_file() {
        return Ok(None);
    }
    crate::cloud_files::require_local_metadata(path, &metadata)?;
    if crate::live_db_files::is_live_sqlite_file_with_metadata(path, Some(&metadata)) {
        return Ok(None);
    }
    Ok(crate::native_stat::NativeStat::for_observed_regular_path(
        path, &metadata,
    ))
}

// Return whether this check observed a regular file, not just a symlink.
fn admit(path: &Path, file_type: Option<&std::fs::FileType>) -> std::io::Result<bool> {
    admit_using(
        path,
        file_type,
        false,
        crate::live_db_files::is_live_sqlite_file_with_metadata,
    )
}

fn admit_content(path: &Path) -> std::io::Result<bool> {
    admit_using(
        path,
        None,
        true,
        crate::live_db_files::is_live_sqlite_file_with_metadata,
    )
}

fn admit_using(
    path: &Path,
    file_type: Option<&std::fs::FileType>,
    local_only: bool,
    is_live: impl FnOnce(&Path, Option<&std::fs::Metadata>) -> bool,
) -> std::io::Result<bool> {
    // Walker types are enough for name/storage exclusions and for entries that
    // cannot alias SQLite. Regular files still need inode checks: a harmless
    // source name may be a hard link to a live database or a newly created sidecar.
    if is_cortexkit_data_read_denied(path)
        || crate::watcher_markers::is_marker_path(path)
        || is_storage_path(path)
        || match file_type {
            Some(_) => is_excluded_file_with_metadata(path, file_type, None),
            None => {
                crate::os_metadata::is_os_metadata_path(path)
                    || crate::live_db_files::is_registered_file_path(path)
            }
        }
    {
        return Err(excluded_error());
    }
    if file_type.is_some_and(|kind| !kind.is_file() && !kind.is_symlink()) {
        return Ok(false);
    }
    // A link in a repository can lead to any server. A walk doesn't go through
    // links, so an ordinary file from one needs no check.
    if file_type.is_none_or(std::fs::FileType::is_symlink)
        && crate::network_share::outside_allowance(path)
    {
        return Err(excluded_error());
    }
    let metadata = crate::live_db_files::candidate_metadata(path).ok();
    if file_type.is_none()
        && has_sqlite_suffix(path)
        && !metadata.as_ref().is_some_and(std::fs::Metadata::is_dir)
    {
        return Err(excluded_error());
    }
    if metadata.as_ref().is_some_and(std::fs::Metadata::is_dir) {
        return Ok(false);
    }
    let excluded_alias = metadata
        .as_ref()
        .is_some_and(|metadata| metadata.file_type().is_symlink())
        && path.canonicalize().is_ok_and(|target| is_excluded(&target));
    if excluded_alias || is_live(path, metadata.as_ref()) {
        Err(excluded_error())
    } else {
        if let Some(metadata) = metadata.as_ref().filter(|_| local_only) {
            if metadata.file_type().is_symlink() {
                crate::cloud_files::require_local(path)?;
            } else {
                crate::cloud_files::require_local_metadata(path, metadata)?;
            }
        }
        Ok(metadata.as_ref().is_some_and(std::fs::Metadata::is_file))
    }
}

fn excluded_error() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        "internal storage and SQLite files are not project source",
    )
}

#[cfg(any(test, feature = "test-support"))]
pub use open_probe::{record_open, Probe};

#[cfg(any(test, feature = "test-support"))]
pub mod open_probe {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    type Opens = Arc<Mutex<Vec<PathBuf>>>;
    fn probes() -> &'static Mutex<BTreeMap<PathBuf, Opens>> {
        static PROBES: OnceLock<Mutex<BTreeMap<PathBuf, Opens>>> = OnceLock::new();
        PROBES.get_or_init(Mutex::default)
    }

    pub struct Probe {
        root: PathBuf,
        opens: Opens,
    }

    impl Probe {
        pub fn new(root: &Path) -> Self {
            let opens = Arc::new(Mutex::new(Vec::new()));
            probes()
                .lock()
                .unwrap()
                .insert(root.to_path_buf(), opens.clone());
            Self {
                root: root.to_path_buf(),
                opens,
            }
        }

        pub fn paths(&self) -> Vec<PathBuf> {
            self.opens.lock().unwrap().clone()
        }
    }

    impl Drop for Probe {
        fn drop(&mut self) {
            probes().lock().unwrap().remove(&self.root);
        }
    }

    /// A probe reports every open in the spelling of its own root. On Windows a
    /// reader may use the `\\?\` form of a path that a test knows without it;
    /// comparing them as written would miss the open, and a test that no file
    /// was opened would pass for the wrong reason.
    pub fn record_open(path: &Path) {
        let opened = comparable(path);
        for (root, opens) in probes().lock().unwrap().iter() {
            let Ok(rest) = opened.strip_prefix(comparable(root)) else {
                continue;
            };
            let seen = if rest.as_os_str().is_empty() {
                root.clone()
            } else {
                root.join(rest)
            };
            opens.lock().unwrap().push(seen);
        }
    }

    fn comparable(path: &Path) -> PathBuf {
        if cfg!(windows) {
            crate::windows_path::normalize_windows_path(path)
        } else {
            path.to_path_buf()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn probe_sees_an_open_in_either_windows_spelling() {
        let plain = Path::new(r"D:\made-up\project");
        let verbatim = Path::new(r"\\?\D:\made-up\project");
        for (root, opened) in [(plain, verbatim), (verbatim, plain)] {
            let probe = Probe::new(root);
            record_open(&opened.join("a.txt"));
            record_open(Path::new(r"D:\made-up\project-two\b.txt"));
            assert_eq!(probe.paths(), vec![root.join("a.txt")]);
        }
    }

    #[test]
    fn storage_root_lookup_uses_supplied_identity_and_containment() {
        struct Policy {
            original: PathBuf,
            identity: PathBuf,
            storage: PathBuf,
            allow: bool,
            compared: std::cell::Cell<bool>,
        }
        impl crate::read_policy::StoragePathPolicy for Policy {
            fn identity(&self, path: &Path) -> PathBuf {
                assert_eq!(path, self.original);
                self.identity.clone()
            }

            fn contains(&self, path: &Path, prefix: &Path) -> bool {
                assert_eq!(path, self.identity);
                if prefix == self.storage {
                    self.compared.set(true);
                    self.allow
                } else {
                    false
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let storage = root.join("storage");
        register_storage_root(&storage);
        let mut policy = Policy {
            original: root.join("alias"),
            identity: root.join("opaque-identity"),
            storage: storage.clone(),
            allow: true,
            compared: std::cell::Cell::new(false),
        };
        assert_eq!(
            storage_root_for_path(&policy.original, &policy),
            Some(storage)
        );
        assert!(policy.compared.get());
        policy.allow = false;
        policy.compared.set(false);
        assert_eq!(storage_root_for_path(&policy.original, &policy), None);
        assert!(policy.compared.get());
    }

    #[test]
    fn gitdir_lines_parse_absolute_relative_and_malformed() {
        // Absolute, relative, and CRLF-terminated lines resolve; anything else
        // is not a worktree marker and must not prune.
        assert_eq!(
            parse_gitdir_bytes(b"gitdir: /repo/.git/worktrees/wt\n"),
            Some(PathBuf::from("/repo/.git/worktrees/wt"))
        );
        assert_eq!(
            parse_gitdir_bytes(b"  gitdir:  ../.git/worktrees/wt  \r\n"),
            Some(PathBuf::from("../.git/worktrees/wt"))
        );
        for malformed in [
            b"gitdir:".as_slice(),
            b"gitdir:   \n",
            b"not a gitdir\n",
            b"",
            b"gitdir : /repo/.git/worktrees/wt\n",
        ] {
            assert_eq!(parse_gitdir_bytes(malformed), None, "{malformed:?}");
        }
    }

    #[test]
    fn windows_gitdir_lines_name_a_worktrees_admin_dir() {
        // Worktree gitdir lines on Windows use forward slashes or drive paths.
        // Pure path logic, so this runs on every platform without git.
        for line in [
            "gitdir: C:/repo/.git/worktrees/wt\n",
            "gitdir: C:/repo/.git/worktrees/wt",
        ] {
            let target =
                parse_gitdir_bytes(line.as_bytes()).expect("Windows gitdir line must parse");
            assert_eq!(
                target.parent().and_then(|parent| parent.file_name()),
                Some(std::ffi::OsStr::new("worktrees"))
            );
            assert_eq!(
                target.parent().and_then(|parent| parent.parent()),
                Some(std::path::Path::new("C:/repo/.git"))
            );
        }
        // A submodule-style gitdir never names `worktrees/`.
        let target = parse_gitdir_bytes(b"gitdir: ../.git/modules/sub\n").unwrap();
        assert_ne!(
            target.parent().and_then(|parent| parent.file_name()),
            Some(std::ffi::OsStr::new("worktrees"))
        );
    }

    #[test]
    fn commondir_points_at_the_shared_git_dir() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let common = root.join(".git");
        let admin = common.join("worktrees").join("wt");
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::write(admin.join("commondir"), "../../\n").unwrap();
        assert_eq!(read_commondir_target(&admin), Some(PathBuf::from("../../")));
        assert_eq!(read_commondir_target(&common), None);
    }

    #[test]
    fn hand_rolled_worktree_layout_resolves_without_git() {
        // The same layout `git worktree add` creates, without needing git:
        // main/.git is the common dir, main/linked/.git names its admin entry.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let main = root.join("main");
        let linked = main.join("linked");
        let admin = main.join(".git").join("worktrees").join("linked");
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::create_dir_all(&linked).unwrap();
        std::fs::write(
            linked.join(".git"),
            format!("gitdir: {}\n", admin.display()),
        )
        .unwrap();
        std::fs::write(
            admin.join("gitdir"),
            format!("{}\n", linked.join(".git").display()),
        )
        .unwrap();
        std::fs::write(admin.join("commondir"), "../..\n").unwrap();
        let boundary = NestedWorktreeBoundary::for_root(&main);
        assert!(boundary.is_nested_worktree_root(&linked));
        assert!(!boundary.is_nested_worktree_root(&main));
        assert!(!boundary.is_nested_worktree_root(&root));
        assert!(boundary.is_under_nested_worktree(&linked.join("file.rs")));
        assert!(!boundary.is_under_nested_worktree(&main.join("file.rs")));
    }
}
