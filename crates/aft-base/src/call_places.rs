//! The places that the running call's path checks settled on.
//!
//! A tool checks a path first and opens it later by its name. A folder on the
//! way can be replaced in between, for example by a link, and then the same
//! name leads to another file. So what the check judged is remembered for the
//! length of the call, and whatever is opened is compared with it: a reader
//! asks the operating system where the opened file really is
//! ([`check_opened`]), and a writer holds the folder open and works relative
//! to it ([`crate::held_entry`]).
//!
//! The checks themselves live in a higher layer. This module only carries
//! their record on the thread that opens files.

use std::cell::RefCell;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// What one call's path checks decided. Every location is a resolved path in
/// the form of [`crate::policy_path::policy_path`].
pub trait CallPlaces: Send + Sync {
    /// The resolved location recorded when this call checked the named path.
    /// Permission questions use it without doing another filesystem lookup.
    fn checked_location(&self, _path: &Path) -> Option<PathBuf> {
        None
    }

    /// Where the call may write the content of the file it names `path`: the
    /// file itself, or the target of a link that the check followed.
    fn content_target(&self, path: &Path) -> Option<PathBuf>;

    /// The entry that the call may replace or remove as `path`, which is a
    /// link itself if `path` names one.
    fn entry_target(&self, path: &Path) -> Option<PathBuf>;

    /// Whether the call may create, replace or remove the entry at `location`.
    fn admits_write(&self, location: &Path) -> bool;

    /// Whether the call may read the file at `opened`, which it opened by the
    /// name `named`. The name need not be one that a check saw: a tool can
    /// resolve a path again after the check, or search the project without
    /// being given a path.
    fn admits_read(&self, named: &Path, opened: &Path) -> bool;
}

thread_local! {
    static CURRENT: RefCell<Option<Arc<dyn CallPlaces>>> = const { RefCell::new(None) };
    static FOR_ITSELF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Ends [`for_itself`] on this thread when dropped.
pub(crate) struct ForItself(bool);

impl ForItself {
    pub(crate) fn enter(for_itself: bool) -> Self {
        Self(FOR_ITSELF.with(|flag| flag.replace(for_itself)))
    }

    pub(crate) fn is_active() -> bool {
        FOR_ITSELF.with(std::cell::Cell::get)
    }
}

impl Drop for ForItself {
    fn drop(&mut self) {
        FOR_ITSELF.with(|flag| flag.set(self.0));
    }
}

/// Run `work` with its reads left unchecked, because AFT reads these files for
/// itself: configuration and manifests, which often lie above the project or
/// behind a package manager's links. Their content must not get into a reply.
pub fn for_itself<T>(work: impl FnOnce() -> T) -> T {
    let _for_itself = ForItself::enter(true);
    work()
}

/// The record of the call this thread works for.
pub fn current() -> Option<Arc<dyn CallPlaces>> {
    CURRENT.with(|slot| slot.borrow().clone())
}

/// Set [`current`] for this thread and return the earlier one. What a call
/// hands on to the threads that work for it (`aft_db::read_fence`) sets and
/// restores it there, and so does its I/O budget where only that is handed on.
pub fn replace_current(places: Option<Arc<dyn CallPlaces>>) -> Option<Arc<dyn CallPlaces>> {
    CURRENT.with(|slot| slot.replace(places))
}

/// The refusal for a path that no longer leads where it was checked.
pub fn refused(path: &Path) -> io::Error {
    crate::opened_floor::refusal(path, None)
}

/// Judges the files that are read for a project outside of any call, such as
/// to fill an index that later calls are answered from. These files were found
/// by walking the project without following links, so each one has to be
/// exactly where its name says.
struct Project {
    named: PathBuf,
    real: PathBuf,
    /// Judges files outside the project if the work is part of a call.
    call: Option<Arc<dyn CallPlaces>>,
}

impl CallPlaces for Project {
    fn content_target(&self, _path: &Path) -> Option<PathBuf> {
        None
    }

    fn entry_target(&self, _path: &Path) -> Option<PathBuf> {
        None
    }

    fn admits_write(&self, _location: &Path) -> bool {
        true
    }

    fn admits_read(&self, named: &Path, opened: &Path) -> bool {
        let member = [&self.named, &self.real]
            .into_iter()
            .find_map(|root| named.strip_prefix(root).ok());
        match member {
            Some(member) => self.real.join(member) == opened,
            None => self
                .call
                .as_ref()
                .is_none_or(|call| call.admits_read(named, opened)),
        }
    }
}

/// Who judges the files that some work for a project reads. Clone it into
/// every thread that takes part.
#[derive(Clone)]
pub struct ProjectWork(Option<Arc<dyn CallPlaces>>);

/// Work for the project at `root` whose results are stored for every session.
/// What the running call may read elsewhere must not decide about its files.
/// This resolves the root, so ask once for many files.
pub fn project_work(root: &Path) -> ProjectWork {
    let call = current();
    let resolved = std::path::absolute(root).and_then(|named| {
        let real = plain(&std::fs::canonicalize(root)?);
        Ok((crate::path_identity::normalize_path(&named), real))
    });
    ProjectWork(match resolved {
        Ok((named, real)) => Some(Arc::new(Project { named, real, call })),
        Err(_) => call,
    })
}

impl ProjectWork {
    pub(crate) fn of_this_thread() -> Self {
        Self(current())
    }

    /// Judge the files that this thread opens until the guard is dropped.
    #[must_use]
    pub fn enter(&self) -> ProjectWorkGuard {
        ProjectWorkGuard(replace_current(self.0.clone()))
    }
}

/// Restores the thread's earlier judge when dropped.
pub struct ProjectWorkGuard(Option<Arc<dyn CallPlaces>>);

impl Drop for ProjectWorkGuard {
    fn drop(&mut self) {
        replace_current(self.0.take());
    }
}

/// Refuse `file`, opened as `named`, unless the running call may read the file
/// that was really opened. Without a call or [`project_work`] there is nothing
/// to compare with.
pub fn check_opened(named: &Path, file: &File) -> io::Result<()> {
    let Some(places) = current().filter(|_| !ForItself::is_active()) else {
        return Ok(());
    };
    let absolute;
    let named = if named.is_absolute() {
        named
    } else {
        absolute = std::path::absolute(named)?;
        &absolute
    };
    // Whoever judges knows the project and its files without the prefix that
    // Windows puts before resolved paths.
    #[cfg(windows)]
    let compared = &*crate::windows_path::normalize_windows_path(named);
    #[cfg(not(windows))]
    let compared = named;
    match real_location(named, file) {
        Ok(location) if places.admits_read(compared, &location) => Ok(()),
        // The name led to another file meanwhile.
        Err(error) if crate::opened_floor::protected_alias(&error).is_some() => Err(error),
        Ok(_) => Err(refused(named)),
        Err(error) => Err(crate::opened_floor::location_unknown(named, &error)),
    }
}

/// Check a file that a scan of a project opened as `real`, a path without
/// links, before its content is stored for the project.
pub fn check_member(real: &Path, file: &File) -> io::Result<()> {
    #[cfg(windows)]
    {
        let location = crate::task_temp_reads::opened_location_as(file, real)
            .map_err(|error| crate::opened_floor::location_unknown(real, &error))?;
        if plain(&location) != plain(real) {
            return Err(refused(real));
        }
    }
    crate::opened_floor::check_member(real, file)
}

/// Open the regular file `path` for reading and check it with
/// [`check_opened`].
pub fn open(path: &Path) -> io::Result<File> {
    #[cfg(any(test, feature = "test-support"))]
    test_hook::run(test_hook::Step::Open, path);
    if crate::network_share::withheld(path) {
        return Err(crate::network_share::withheld_error());
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Do not wait for a writer if the name now leads to a pipe.
        options.custom_flags(libc::O_NONBLOCK);
    }
    #[cfg(any(test, feature = "test-support"))]
    crate::bounded_io::content_calls::record(crate::bounded_io::content_calls::Call::Open);
    let file = options.open(path)?;
    // A hard link can give a protected file this name, wherever it is.
    #[cfg(any(test, feature = "test-support"))]
    crate::bounded_io::content_calls::record(crate::bounded_io::content_calls::Call::HandleStat);
    let metadata = file.metadata()?;
    if metadata.is_file() && !ForItself::is_active() {
        crate::opened_floor::check(path, &file, &metadata, None)?;
    }
    check_opened(path, &file)?;
    Ok(file)
}

/// [`std::fs::read`] with the check of [`open`].
pub fn read(path: impl AsRef<Path>) -> io::Result<Vec<u8>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    open(path.as_ref())?.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// [`std::fs::read_to_string`] with the check of [`open`].
pub fn read_to_string(path: impl AsRef<Path>) -> io::Result<String> {
    io::read_to_string(open(path.as_ref())?)
}

/// Where the opened file really is.
fn real_location(named: &Path, file: &File) -> io::Result<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // macOS answers with any of the names that a file with several hard
        // links has, not always with the one that was opened.
        if cfg!(target_os = "macos") {
            let metadata = location_metadata(file)?;
            if metadata.nlink() > 1 {
                return name_through_folder(named, &metadata);
            }
        }
        let location = crate::task_temp_reads::opened_location(file);
        // On Linux the descriptor gives its actual open path. Its inode is
        // only needed if procfs is unavailable or the path ends in " (deleted)".
        #[cfg(target_os = "linux")]
        if location
            .as_ref()
            .is_err_and(crate::opened_location::proc_unavailable)
        {
            let metadata = location_metadata(file)?;
            if metadata.is_file()
                && crate::no_follow_file::metadata_no_follow(named).is_some_and(|found| {
                    found.is_file()
                        && (found.dev(), found.ino()) == (metadata.dev(), metadata.ino())
                })
            {
                return Ok(named.to_path_buf());
            }
        }
        let location = location?;
        // Linux adds this to the name of a file that was removed or replaced
        // after it was opened. A file can also really be called that.
        #[cfg(target_os = "linux")]
        if let Some(name) =
            std::os::unix::ffi::OsStrExt::as_bytes(location.as_os_str()).strip_suffix(b" (deleted)")
        {
            let metadata = location_metadata(file)?;
            let is_its_name = std::fs::symlink_metadata(&location)
                .is_ok_and(|found| (found.dev(), found.ino()) == (metadata.dev(), metadata.ino()));
            if !is_its_name {
                return Ok(PathBuf::from(
                    <std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(name),
                ));
            }
        }
        Ok(location)
    }
    #[cfg(windows)]
    {
        crate::task_temp_reads::opened_location_as(file, named).map(|location| plain(&location))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = file;
        Ok(named.to_path_buf())
    }
}

#[cfg(unix)]
fn location_metadata(file: &File) -> io::Result<std::fs::Metadata> {
    #[cfg(any(test, feature = "test-support"))]
    crate::bounded_io::content_calls::record(crate::bounded_io::content_calls::Call::HandleStat);
    file.metadata()
}

/// The name under which `named` leads to the opened file, proven through its
/// folder: the folder is held open, and the entry in it is the same file.
#[cfg(unix)]
fn name_through_folder(named: &Path, opened: &std::fs::Metadata) -> io::Result<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let resolved = std::fs::canonicalize(named)?;
    let entry = crate::held_entry::HeldEntry::in_real_folder(&resolved)?;
    if entry.identity()? != (opened.dev(), opened.ino()) {
        return Err(refused(named));
    }
    // macOS shows `/Users` below `/System/Volumes/Data` too, and resolving a
    // path keeps that prefix. The checks compare without it.
    Ok(plain(&entry.compared_location()))
}

/// Where the folder is that was opened as `named`, in the form that the checks
/// compare. It is the open folder's own answer: resolving `named` again could
/// lead to another folder.
pub fn held_folder(folder: &File, named: &Path) -> io::Result<PathBuf> {
    crate::task_temp_reads::opened_location_as(folder, named).map(|location| plain(&location))
}

/// `location`, as the operating system reports it for a handle, in the form
/// that the checks compare.
pub fn plain(location: &Path) -> PathBuf {
    crate::path_aliases::fold(crate::path_identity::normalize_path(location))
}

/// Lets a test change the filesystem between the check of a path and its use.
#[cfg(any(test, feature = "test-support"))]
pub mod test_hook {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex};

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub enum Step {
        /// A file is about to be opened for reading.
        Open,
        /// The folder that a write works in is about to be opened.
        Write,
    }

    type Hook = Box<dyn FnOnce() + Send>;
    static HOOKS: LazyLock<Mutex<HashMap<(Step, PathBuf), Hook>>> = LazyLock::new(Default::default);

    /// Run `hook` once, right before a call next does `step` with `path`, on
    /// whichever thread does it.
    pub fn before(step: Step, path: &Path, hook: impl FnOnce() + Send + 'static) {
        HOOKS
            .lock()
            .unwrap()
            .insert((step, path.to_path_buf()), Box::new(hook));
    }

    /// Whether the hook is still waiting, which it is if no call did `step`
    /// with `path`.
    pub fn is_waiting(step: Step, path: &Path) -> bool {
        HOOKS
            .lock()
            .unwrap()
            .contains_key(&(step, path.to_path_buf()))
    }

    pub(crate) fn run(step: Step, path: &Path) {
        if super::current().is_none() {
            return;
        }
        let hook = HOOKS.lock().unwrap().remove(&(step, path.to_path_buf()));
        if let Some(hook) = hook {
            hook();
        }
    }
}
