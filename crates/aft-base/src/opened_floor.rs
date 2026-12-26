//! Refuse a content open that reaches a protected credential file under
//! another name.
//!
//! File-tool floors judge paths. A hard link gives one file several names, so
//! a file under `~/.ssh` can also be reachable from a project folder, and the
//! path check passes for that second name. After a content opener opens a
//! file, and before it reads any byte, [`check`] compares the opened file with
//! the protected credential files and refuses a match.
//!
//! A file that reports more than one link is judged in full. A file that
//! reports one link normally has only the name the path policy already judged;
//! on Unix it is only looked up in the index already built, without waiting
//! for a walk, because some filesystems report a stale link count (see below).
//!
//! Unix has no call that lists a file's other names, so this module keeps an
//! index of the regular files found under the registered protected roots,
//! keyed by device and inode. Every file is recorded, not only those that
//! report more than one link: on a macOS virtio-fs shared folder, `lstat` of a
//! name keeps reporting one link for up to about a second after another name
//! was linked to it, so a walk that skipped single-link files would miss a
//! protected file that was just given a project name. Creating a hard link
//! updates the file's change time (`st_ctime`), and a new or replaced
//! protected file is a new inode with a fresh change time. A complete index
//! can allow an unknown multi-link file whose change time predates the walk.
//! A more recent change time triggers a background walk before the file is
//! judged. An incomplete index refuses every unknown multi-link file because
//! the walk may have missed a protected name. The worker retries incomplete
//! walks on its own, with more time when the last one ran out of it, so that a
//! slow folder is covered eventually; adding a root also schedules a walk.
//! While retries fail, the last complete index of the same roots still judges
//! the files that have not changed since it was built.
//!
//! Windows lists a file's names directly (`FindFirstFileNameW`), so it keeps
//! no index and judges each name by location.
//!
//! Only the small credential floors are covered: the person's login files and
//! folders, Linux's runtime credential folders, configured read denies, the subc
//! connection file, and the closed folders and credential-named files of the
//! CortexKit data folder. AFT's storage and the rest of the CortexKit data
//! folder hold far too many entries to walk; their live databases are guarded
//! before any open by the registered SQLite file identities instead.

use std::collections::BTreeSet;
use std::fs::{File, Metadata};
use std::io;
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

/// Folders under a CortexKit data root that file tools never open.
#[cfg(unix)]
const CLOSED_DATA_FOLDERS: [&str; 2] = ["run", "signing"];

/// Protected locations every policy built in this process registered.
#[derive(Clone, Default)]
struct Roots {
    /// Folders (or single files) whose every entry is protected.
    trees: BTreeSet<PathBuf>,
    /// CortexKit data roots: only their closed folders and credential-named
    /// files are protected.
    data_roots: BTreeSet<PathBuf>,
}

impl Roots {
    fn extend(
        &mut self,
        trees: impl IntoIterator<Item = PathBuf>,
        data_roots: impl IntoIterator<Item = PathBuf>,
    ) -> bool {
        let before = (self.trees.len(), self.data_roots.len());
        self.trees.extend(trees);
        self.data_roots.extend(data_roots);
        before != (self.trees.len(), self.data_roots.len())
    }
}

#[cfg(windows)]
static ROOTS: parking_lot::Mutex<Roots> = parking_lot::Mutex::new(Roots {
    trees: BTreeSet::new(),
    data_roots: BTreeSet::new(),
});
#[cfg(windows)]
static ACTIVE: AtomicBool = AtomicBool::new(false);

/// Add protected roots. The set only grows: a root one route's policy
/// protects stays protected for every opener in the process, which can only
/// refuse more aliases, never admit one.
pub fn register(
    trees: impl IntoIterator<Item = PathBuf>,
    data_roots: impl IntoIterator<Item = PathBuf>,
) {
    #[cfg(unix)]
    unix::register(trees, data_roots);
    #[cfg(windows)]
    if ROOTS.lock().extend(trees, data_roots) {
        ACTIVE.store(true, Ordering::SeqCst);
    }
    #[cfg(not(any(unix, windows)))]
    let _ = (trees, data_roots);
}

/// What a refusal says when the system can't tell where an open file or folder
/// is. No rule denies the path then, but nothing can be compared either.
pub const LOCATION_UNKNOWN: &str =
    "AFT can't tell where this file really lies, so it doesn't open it.";

/// The refusal for an opened file that is also a protected file.
#[derive(Debug)]
pub struct ProtectedAlias {
    protected: Option<PathBuf>,
    opened: PathBuf,
    is_location_unknown: bool,
    #[cfg(target_os = "linux")]
    proc_unavailable: bool,
}

impl ProtectedAlias {
    /// The protected name the opened file also has. `None` when the file was
    /// refused because the protected files could not all be checked.
    pub fn protected(&self) -> Option<&Path> {
        self.protected.as_deref()
    }

    /// Whether the file was refused because its location could not be checked.
    pub fn is_location_unknown(&self) -> bool {
        self.is_location_unknown
    }
}

impl std::fmt::Display for ProtectedAlias {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        #[cfg(target_os = "linux")]
        if self.proc_unavailable {
            return write!(formatter, "path '{}' can't be checked, because /proc isn't available here. Mount /proc in this container and try again.", self.opened.display());
        }
        if self.is_location_unknown {
            return formatter.write_str(LOCATION_UNKNOWN);
        }
        // The access policy's generic floor refusal, so callers that only
        // show the error text use the wording a direct path would get.
        write!(
            formatter,
            "path '{}' is denied by the access policy floor",
            self.opened.display()
        )
    }
}

impl std::error::Error for ProtectedAlias {}

/// The refusal [`check`] returned, if this error is one.
pub fn protected_alias(error: &io::Error) -> Option<&ProtectedAlias> {
    error.get_ref()?.downcast_ref::<ProtectedAlias>()
}

pub(crate) fn refusal(opened: &Path, protected: Option<PathBuf>) -> io::Error {
    refusal_because(opened, protected, None)
}

/// Keep the same path refusal when the system could not tell us the location.
pub(crate) fn location_unknown(opened: &Path, cause: &io::Error) -> io::Error {
    refusal_because(opened, None, Some(cause))
}

fn refusal_because(
    opened: &Path,
    protected: Option<PathBuf>,
    location_error: Option<&io::Error>,
) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        ProtectedAlias {
            protected,
            opened: opened.to_path_buf(),
            is_location_unknown: location_error.is_some(),
            #[cfg(target_os = "linux")]
            proc_unavailable: location_error
                .and_then(io::Error::get_ref)
                .is_some_and(|error| error.is::<crate::opened_location::ProcUnavailable>()),
        },
    )
}

/// Called when files that were refused only because nothing could tell yet
/// whether they are protected can be judged. See [`tell_when_complete`].
pub type Listener = std::sync::Arc<dyn Fn() + Send + Sync>;

#[cfg(unix)]
static LISTENERS: parking_lot::Mutex<Vec<std::sync::Weak<dyn Fn() + Send + Sync>>> =
    parking_lot::Mutex::new(Vec::new());

/// Call `listener`, as long as it lives, after each complete walk that follows
/// a refusal without an answer (see [`check_member`]). It runs on the thread
/// that walks, so it should only start work elsewhere. Windows needs no walk
/// and always has its answer at once.
pub fn tell_when_complete(listener: &Listener) {
    #[cfg(unix)]
    {
        let mut listeners = LISTENERS.lock();
        listeners.retain(|known| known.strong_count() > 0);
        listeners.push(std::sync::Arc::downgrade(listener));
    }
    #[cfg(not(unix))]
    let _ = listener;
}

/// [`check_file`] for a scan that keeps its result. A file with several names
/// is refused as long as no walk was complete, though most of them are ordinary
/// files, so the listeners hear when it is worth reading them again.
pub(crate) fn check_member(path: &Path, file: &File) -> io::Result<()> {
    let checked = check_file(path, file);
    #[cfg(unix)]
    if let Err(error) = &checked {
        if protected_alias(error).is_some_and(|alias| alias.protected().is_none()) {
            unix::note_unanswered();
        }
    }
    checked
}

/// Refuse `file`, opened as `path`, if it is a protected file under another
/// name. For readers that open files without [`crate::call_places::open`].
pub fn check_file(path: &Path, file: &File) -> io::Result<()> {
    check(path, file, &file.metadata()?, None)
}

/// Judge an opened content file before any byte is read. `metadata` is the
/// opened handle's own metadata.
pub(crate) fn check(
    path: &Path,
    file: &File,
    metadata: &Metadata,
    _at: Option<Instant>,
) -> io::Result<()> {
    #[cfg(all(test, unix))]
    LAST_OPEN_DEADLINE.with(|slot| slot.set(_at));
    #[cfg(unix)]
    {
        let _ = file;
        unix::check(path, metadata, _at)
    }
    #[cfg(windows)]
    {
        let _ = metadata;
        if !ACTIVE.load(Ordering::Relaxed) {
            return Ok(());
        }
        windows::check(path, file)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (path, file, metadata);
        Ok(())
    }
}

#[cfg(all(test, unix))]
thread_local! {
    // Observe the explicit file deadline at the floor boundary, not the
    // helper's implicit deadline (which could hide a dropped argument).
    pub(crate) static LAST_OPEN_DEADLINE: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
}

/// Whether `path` itself names a protected location. A caller that opened a
/// protected file by its protected name was already judged by that name, so
/// the alias check leaves it alone. In an agent's working folder a credential
/// name proves nothing: the agent's own session may open it, so there the file
/// can still be an alias of a protected one.
fn was_judged_by_name(path: &Path, roots: &Roots) -> bool {
    is_protected_tree(path, roots)
        || is_protected_data(path, roots, |root, path| {
            !crate::cortexkit_data::in_agent_workspace(root, path)
        })
}

/// Whether a file with the name `path` may not be opened under another one.
#[cfg(windows)]
fn is_protected_name(path: &Path, roots: &Roots) -> bool {
    is_protected_tree(path, roots)
        || is_protected_data(path, roots, |_, path| {
            // Both names are the agent's own.
            !crate::project_content::own_agent_workspace().is_some_and(|own| own.holds(path))
        })
}

fn protected_spelling(path: &Path) -> Option<PathBuf> {
    let path = std::path::absolute(path).ok()?;
    Some(crate::path_identity::normalize_path(&path))
}

fn is_protected_tree(path: &Path, roots: &Roots) -> bool {
    let Some(path) = protected_spelling(path) else {
        return false;
    };
    roots
        .trees
        .iter()
        .any(|tree| crate::policy_path::contains_resolved(&path, tree))
}

/// Whether `path` is in a closed folder of a data root, or has a credential
/// name there and `counts` accepts it.
fn is_protected_data(path: &Path, roots: &Roots, counts: impl Fn(&Path, &Path) -> bool) -> bool {
    use crate::cortexkit_data::{floor, Floor};

    let Some(path) = protected_spelling(path) else {
        return false;
    };
    roots.data_roots.iter().any(|root| {
        matches!(
            floor(root, &path, false),
            Some(Floor::Closed(_) | Floor::Credential)
        ) && counts(root, &path)
    })
}

#[cfg(unix)]
#[path = "opened_floor_unix.rs"]
mod unix;

#[cfg(windows)]
mod windows {
    use super::*;

    pub(super) fn check(path: &Path, file: &File) -> io::Result<()> {
        if crate::file_identity::link_count(file)? <= 1 {
            return Ok(());
        }
        let roots = ROOTS.lock().clone();
        if was_judged_by_name(path, &roots) {
            return Ok(());
        }
        // A file whose names cannot be listed cannot be shown to be outside
        // every protected folder, so it is refused.
        let names = crate::task_temp_reads::opened_location_as(file, path)
            .and_then(|opened| link_names(&opened))
            .map_err(|_| refusal(path, None))?;
        match names
            .into_iter()
            .map(|name| crate::path_identity::normalize_path(&name))
            .find(|name| is_protected_name(name, &roots))
        {
            Some(protected) => Err(refusal(path, Some(protected))),
            None => Ok(()),
        }
    }

    /// Every name of the file at `opened`, a final path from the open handle.
    fn link_names(opened: &Path) -> io::Result<Vec<PathBuf>> {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        use windows_sys::Win32::Foundation::{
            ERROR_HANDLE_EOF, ERROR_MORE_DATA, INVALID_HANDLE_VALUE,
        };
        use windows_sys::Win32::Storage::FileSystem::{
            FindClose, FindFirstFileNameW, FindNextFileNameW,
        };

        let wide: Vec<u16> = opened.as_os_str().encode_wide().chain(Some(0)).collect();
        // Listed names start at the volume root without the volume itself,
        // so each is joined to the opened path's volume prefix.
        let volume: PathBuf = opened
            .components()
            .take_while(|component| matches!(component, std::path::Component::Prefix(_)))
            .collect();
        let name = |buffer: &[u16]| {
            let end = buffer
                .iter()
                .position(|unit| *unit == 0)
                .unwrap_or(buffer.len());
            volume.join(PathBuf::from(std::ffi::OsString::from_wide(&buffer[..end])))
        };
        let mut buffer = vec![0u16; 512];
        let find = loop {
            let mut length = u32::try_from(buffer.len()).map_err(io::Error::other)?;
            // SAFETY: `wide` is NUL-terminated and `buffer` holds `length`
            // UTF-16 units for the whole call.
            let find =
                unsafe { FindFirstFileNameW(wide.as_ptr(), 0, &mut length, buffer.as_mut_ptr()) };
            if find != INVALID_HANDLE_VALUE {
                break find;
            }
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_MORE_DATA as i32)
                || length as usize <= buffer.len()
            {
                return Err(error);
            }
            buffer.resize(length as usize, 0);
        };
        struct Search(windows_sys::Win32::Foundation::HANDLE);
        impl Drop for Search {
            fn drop(&mut self) {
                // SAFETY: the handle came from a successful FindFirstFileNameW.
                unsafe { FindClose(self.0) };
            }
        }
        let search = Search(find);
        let mut names = vec![name(&buffer)];
        loop {
            let mut length = u32::try_from(buffer.len()).map_err(io::Error::other)?;
            // SAFETY: the search handle is open and `buffer` holds `length`
            // UTF-16 units for the whole call.
            if unsafe { FindNextFileNameW(search.0, &mut length, buffer.as_mut_ptr()) } != 0 {
                names.push(name(&buffer));
                continue;
            }
            let error = io::Error::last_os_error();
            match error.raw_os_error() {
                Some(code) if code == ERROR_HANDLE_EOF as i32 => return Ok(names),
                Some(code) if code == ERROR_MORE_DATA as i32 && length as usize > buffer.len() => {
                    buffer.resize(length as usize, 0);
                }
                _ => return Err(error),
            }
        }
    }
}

#[cfg(test)]
#[path = "opened_floor_tests.rs"]
mod tests;
