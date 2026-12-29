//! One name in a folder that is held open, for changing files.
//!
//! A write by path walks every folder on the way again, so a folder that was
//! replaced after the path was checked would lead it somewhere else.
//! [`HeldEntry`] opens the folder first, makes sure that it is the one the
//! running call's checks judged (see [`crate::call_places`]), and then creates,
//! replaces, renames and removes names relative to the open folder.
//!
//! On Unix that uses the calls that take a folder's descriptor. Windows has no
//! such calls in the ordinary interface, but it refuses to rename or replace a
//! folder, and any folder above it, while a handle to it is open that does not
//! share deletion. So there the open handle keeps the whole path in place, and
//! the usual calls by path act on the folder that was compared.
//!
//! What a call does here to a CortexKit settings file is written down (see
//! [`crate::settings_notes`]). Writing content is the exception, because this
//! module doesn't see the content: the caller has to do it.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::call_places::{self, plain, refused};
use crate::pinned_dir::PinnedDir;
use crate::settings_notes;

/// A name in a folder that stays open for as long as this value lives. The
/// name need not exist.
#[derive(Clone, Debug)]
pub struct HeldEntry {
    /// `folder.path` is the folder's real location.
    folder: Arc<PinnedDir>,
    name: OsString,
    /// The path as the caller spelled it, for messages.
    shown: PathBuf,
    /// Whether the caller gave a Windows path in its exact form (see
    /// [`exact`]).
    is_exact: bool,
}

/// What stands at a name, without following a link there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Folder,
    Link,
    Other,
}

impl HeldEntry {
    /// The entry named `path`: a link there is meant itself, never its target.
    pub fn of(path: &Path) -> io::Result<Self> {
        Self::locate(path, false, None)
    }

    /// Like [`Self::of`], creating the folders above it that are missing. The
    /// ones that were created are added to `created`, also if a later step
    /// fails.
    pub fn with_folders(path: &Path, created: &mut Vec<PathBuf>) -> io::Result<Self> {
        Self::locate(path, false, Some(created))
    }

    /// The file that gets the content written to `path`. If the call's check
    /// followed a link at `path`, this is the target that the check judged.
    /// Outside a call, a link that exists is followed now.
    pub fn for_content(path: &Path) -> io::Result<Self> {
        let entry = Self::locate(path, true, None)?;
        if call_places::current().is_none() && entry.kind()? == Some(EntryKind::Link) {
            return Self::locate(&std::fs::canonicalize(path)?, true, None);
        }
        Ok(entry)
    }

    /// Create the folders above `path` that are missing.
    pub fn create_folders_above(path: &Path) -> io::Result<()> {
        Self::with_folders(path, &mut Vec::new()).map(|_| ())
    }

    /// Copy the regular file at this name to the new file `to`, with its
    /// permissions and whatever else the system's own copy keeps.
    pub fn copy_to(&self, to: &Self) -> io::Result<()> {
        #[cfg(windows)]
        {
            // While this handle is open, nobody can put another file at the
            // name that the system's copy opens.
            let _source = self.open_unmovable()?;
            std::fs::copy(self.location(), to.location()).map(|_| ())
        }
        #[cfg(not(windows))]
        {
            let mut source = self.open(true, false)?;
            let mut copy = to.create_new(Some(0o600))?;
            #[cfg(target_os = "macos")]
            {
                use std::os::fd::AsRawFd;
                let _ = (&mut source, &mut copy);
                // SAFETY: both descriptors are open for the whole call.
                if unsafe {
                    libc::fcopyfile(
                        source.as_raw_fd(),
                        copy.as_raw_fd(),
                        std::ptr::null_mut(),
                        libc::COPYFILE_DATA | libc::COPYFILE_METADATA,
                    )
                } != 0
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            }
            #[cfg(not(target_os = "macos"))]
            {
                io::copy(&mut source, &mut copy)?;
                copy.set_permissions(source.metadata()?.permissions())
            }
        }
    }

    /// An entry of a folder whose real location is `location`'s parent,
    /// without asking whether the running call may use it.
    #[cfg(unix)]
    pub(crate) fn in_real_folder(location: &Path) -> io::Result<Self> {
        let (parent, name) = split(location)?;
        Ok(Self {
            folder: Arc::new(hold(parent, name, None, location, false)?),
            name: name.to_os_string(),
            shown: location.to_path_buf(),
            is_exact: false,
        })
    }

    fn locate(path: &Path, content: bool, created: Option<&mut Vec<PathBuf>>) -> io::Result<Self> {
        let path = &std::path::absolute(path)?;
        #[cfg(any(test, feature = "test-support"))]
        call_places::test_hook::run(call_places::test_hook::Step::Write, path);
        let places = call_places::current();
        let judged = places.as_ref().and_then(|places| {
            if content {
                places.content_target(path)
            } else {
                places.entry_target(path)
            }
        });
        let target = match (judged, &places) {
            (Some(target), _) => target,
            (None, places) => {
                // Not a path that was checked by this name: a backup key, or a
                // temporary name. Judge the place it leads to now; the folder
                // opened below has to be that place.
                if crate::network_share::withheld(path) {
                    return Err(crate::network_share::withheld_error());
                }
                let (parent, name) = split(path)?;
                let target = crate::policy_path::try_policy_path(parent)?.join(name);
                if places
                    .as_ref()
                    .is_some_and(|places| !places.admits_write(&target))
                {
                    return Err(refused(path));
                }
                target
            }
        };
        let (parent, name) = split(&target)?;
        let is_exact = is_exact(path);
        Ok(Self {
            folder: Arc::new(hold(parent, name, created, path, is_exact)?),
            name: name.to_os_string(),
            shown: path.clone(),
            is_exact,
        })
    }

    /// Another name in the same open folder.
    pub fn sibling(&self, name: impl AsRef<OsStr>) -> Self {
        let name = name.as_ref();
        Self {
            folder: Arc::clone(&self.folder),
            name: name.to_os_string(),
            shown: self.shown.with_file_name(name),
            is_exact: self.is_exact,
        }
    }

    /// The path as the caller spelled it, for messages.
    pub fn shown(&self) -> &Path {
        &self.shown
    }

    /// The real location of the entry in the form that the checks compare.
    pub fn compared_location(&self) -> PathBuf {
        self.folder.path.join(&self.name)
    }

    /// The real location of the entry, for a call by path.
    pub fn location(&self) -> PathBuf {
        exact(&self.folder.path, self.is_exact).join(&self.name)
    }

    /// Whether `other` is a name in the same folder.
    pub fn shares_folder(&self, other: &Self) -> bool {
        self.folder.path == other.folder.path
    }

    /// What stands at this name now. `None` if nothing does.
    pub fn kind(&self) -> io::Result<Option<EntryKind>> {
        match self.stat_kind() {
            Ok(kind) => Ok(Some(kind)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Remove the file or link at this name.
    pub fn remove_file(&self) -> io::Result<()> {
        let removed = settings_notes::watch(&self.location());
        self.unlink()?;
        if let Some(removed) = removed {
            removed.removed();
        }
        Ok(())
    }

    /// Give the file at this name the name `to` as well.
    pub fn hard_link(&self, to: &Self) -> io::Result<()> {
        let linking = settings_notes::watch_move(&self.location(), &to.location());
        self.link_as(to)?;
        if let Some(linking) = linking {
            linking.linked();
        }
        Ok(())
    }

    /// Create a link at this name that holds the text `target`.
    pub fn create_link(&self, target: &Path, target_is_folder: bool) -> io::Result<()> {
        let linked = settings_notes::watch(&self.location());
        self.link_to(target, target_is_folder)?;
        if let Some(linked) = linked {
            linked.became_link();
        }
        Ok(())
    }

    /// Flush the folder, so that a new or replaced name survives a crash.
    pub fn sync_folder(&self) {
        let _ = crate::durability::sync_immediately(
            &self.folder.file,
            &self.folder.path,
            crate::durability::EventKind::DirectorySync,
        );
    }

    /// A name in the folder at this name, which must exist and not be a link.
    pub fn child(&self, name: impl AsRef<OsStr>) -> io::Result<Self> {
        let name = name.as_ref();
        Ok(Self {
            folder: Arc::new(self.open_folder(name)?),
            name: name.to_os_string(),
            shown: self.shown.join(name),
            is_exact: self.is_exact,
        })
    }

    /// Set the permission bits of the file or folder at this name.
    #[cfg(unix)]
    pub fn set_mode(&self, mode: u32) -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let permissions = std::fs::Permissions::from_mode(mode);
        if self.stat_kind()? == EntryKind::Folder {
            let folder = self.open_folder(OsStr::new(""))?;
            return folder.file.set_permissions(permissions);
        }
        self.open(true, false)?.set_permissions(permissions)
    }

    /// Refuse `file`, opened at this name, if the running call meets a
    /// protected file here: a hard link can have given it this name after the
    /// check of the path. Nothing has been read or written yet.
    fn admitted(&self, file: File) -> io::Result<File> {
        if call_places::current().is_some() {
            crate::opened_floor::check(&self.shown, &file, &file.metadata()?, None)?;
        }
        Ok(file)
    }

    /// Rename to `to` in one step. Fails if something stands there.
    pub fn rename_new(&self, to: &Self) -> io::Result<()> {
        let moving = settings_notes::watch_move(&self.location(), &to.location());
        self.rename_to_new(to)?;
        if let Some(moving) = moving {
            moving.moved();
        }
        Ok(())
    }

    fn rename_to_new(&self, to: &Self) -> io::Result<()> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return crate::cross_volume::flagged_rename(&self.place()?, &to.place()?);
        #[cfg(windows)]
        return crate::cross_volume::publish_no_replace(&self.location(), &to.location())
            .map(|_| ());
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        {
            let _ = to;
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "exclusive rename is unavailable",
            ))
        }
    }

    /// Like [`crate::cross_volume::publish_no_replace`], for held names.
    pub fn publish_new(&self, to: &Self) -> io::Result<Option<io::Error>> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return crate::cross_volume::publish_place(&self.place()?, &to.place()?);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        crate::cross_volume::publish_no_replace(&self.location(), &to.location())
    }
}

#[cfg(unix)]
impl HeldEntry {
    /// The folder's descriptor and the name in it, for a caller's own `*at`
    /// call. The descriptor is open for as long as `self` lives.
    pub fn at(&self) -> io::Result<(std::os::fd::RawFd, std::ffi::CString)> {
        Ok((
            self.folder.as_raw_fd(),
            crate::pinned_dir::os_cstring(&self.name)?,
        ))
    }

    fn place(&self) -> io::Result<crate::cross_volume::Place<'_>> {
        let (folder, name) = self.at()?;
        Ok(crate::cross_volume::Place::in_folder(
            folder,
            name,
            &self.shown,
        ))
    }

    fn stat_kind(&self) -> io::Result<EntryKind> {
        Ok(match self.place()?.stat()?.st_mode & libc::S_IFMT {
            libc::S_IFREG => EntryKind::File,
            libc::S_IFDIR => EntryKind::Folder,
            libc::S_IFLNK => EntryKind::Link,
            _ => EntryKind::Other,
        })
    }

    /// Device and inode of what stands at this name.
    pub(crate) fn identity(&self) -> io::Result<(u64, u64)> {
        let stat = self.place()?.stat()?;
        #[allow(clippy::unnecessary_cast)]
        Ok((stat.st_dev as u64, stat.st_ino as u64))
    }

    fn open_with(&self, flags: libc::c_int, mode: u32) -> io::Result<File> {
        use std::os::fd::FromRawFd;
        let (folder, name) = self.at()?;
        // SAFETY: the folder is open and the name is NUL-terminated.
        let file = unsafe {
            libc::openat(
                folder,
                name.as_ptr(),
                flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                mode as libc::c_uint,
            )
        };
        if file < 0 {
            let error = io::Error::last_os_error();
            // A link stands where the check saw a file.
            return Err(if error.raw_os_error() == Some(libc::ELOOP) {
                refused(&self.shown)
            } else {
                error
            });
        }
        // SAFETY: the call returned a new descriptor that nothing else owns.
        Ok(unsafe { File::from_raw_fd(file) })
    }

    /// Open the existing file at this name. A link there is refused.
    pub fn open(&self, read: bool, write: bool) -> io::Result<File> {
        let access = match (read, write) {
            (_, false) => libc::O_RDONLY | libc::O_NONBLOCK,
            (false, true) => libc::O_WRONLY,
            (true, true) => libc::O_RDWR,
        };
        self.admitted(self.open_with(access, 0)?)
    }

    /// Open an existing file for appending, or exclusively create a new one.
    pub fn open_append(&self, read: bool, create_new: bool) -> io::Result<File> {
        let access = if read { libc::O_RDWR } else { libc::O_WRONLY };
        let create = if create_new {
            libc::O_CREAT | libc::O_EXCL
        } else {
            0
        };
        self.admitted(self.open_with(access | libc::O_APPEND | create, 0o666)?)
    }

    /// Create a file at this name and open it for writing. Fails if anything
    /// stands there.
    pub fn create_new(&self, mode: Option<u32>) -> io::Result<File> {
        self.open_with(
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
            mode.unwrap_or(0o666),
        )
    }

    fn open_folder(&self, _next: &OsStr) -> io::Result<PinnedDir> {
        self.folder.open_dir_at(&self.name)
    }

    /// Create a folder at this name. Fails if anything stands there.
    pub fn create_folder(&self, mode: Option<u32>) -> io::Result<()> {
        let (folder, name) = self.at()?;
        // SAFETY: the folder is open and the name is NUL-terminated.
        done(unsafe { libc::mkdirat(folder, name.as_ptr(), mode.unwrap_or(0o777) as libc::mode_t) })
    }

    fn unlink(&self) -> io::Result<()> {
        self.place()?.unlink(0)
    }

    /// Remove the empty folder at this name.
    pub fn remove_folder(&self) -> io::Result<()> {
        self.place()?.unlink(libc::AT_REMOVEDIR)
    }

    /// Rename to `to`, replacing a file there.
    pub fn rename_over(&self, to: &Self) -> io::Result<()> {
        self.place()?.rename_over(&to.place()?)
    }

    fn link_as(&self, to: &Self) -> io::Result<()> {
        self.place()?.hard_link(&to.place()?)
    }

    fn link_to(&self, target: &Path, _target_is_folder: bool) -> io::Result<()> {
        let (folder, name) = self.at()?;
        let target = crate::pinned_dir::os_cstring(target.as_os_str())?;
        // SAFETY: the folder is open and both strings are NUL-terminated.
        done(unsafe { libc::symlinkat(target.as_ptr(), folder, name.as_ptr()) })
    }

    /// The text of the link at this name.
    pub fn read_link(&self) -> io::Result<PathBuf> {
        use std::os::unix::ffi::OsStringExt;
        let (folder, name) = self.at()?;
        let mut buffer = vec![0u8; libc::PATH_MAX as usize];
        // SAFETY: the folder is open, the name is NUL-terminated and the
        // buffer holds the length that is passed.
        let length = unsafe {
            libc::readlinkat(
                folder,
                name.as_ptr(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
            )
        };
        if length < 0 {
            return Err(io::Error::last_os_error());
        }
        buffer.truncate(length as usize);
        Ok(PathBuf::from(OsString::from_vec(buffer)))
    }

    /// The names in the open folder, or none if it can't be listed.
    pub fn sibling_names(&self) -> Vec<OsString> {
        self.folder.unix_entries().map_or_else(
            |_| Vec::new(),
            |entries| entries.flatten().map(|(name, _)| name).collect(),
        )
    }
}

#[cfg(unix)]
fn done(status: libc::c_int) -> io::Result<()> {
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(unix))]
impl HeldEntry {
    fn stat_kind(&self) -> io::Result<EntryKind> {
        let kind = std::fs::symlink_metadata(self.location())?.file_type();
        Ok(if kind.is_symlink() {
            EntryKind::Link
        } else if kind.is_dir() {
            EntryKind::Folder
        } else if kind.is_file() {
            EntryKind::File
        } else {
            EntryKind::Other
        })
    }

    /// The open file has to be at this entry's location: a link at the name
    /// itself is followed by the open and refused here.
    fn checked(&self, file: File) -> io::Result<File> {
        #[cfg(windows)]
        if self.stat_kind()? == EntryKind::Link
            && plain(&crate::task_temp_reads::opened_location_as(
                &file,
                &self.location(),
            )?) != plain(&self.compared_location())
        {
            return Err(refused(&self.shown));
        }
        self.admitted(file)
    }

    /// Open the existing file at this name. A link there is refused.
    pub fn open(&self, read: bool, write: bool) -> io::Result<File> {
        if self.stat_kind()? == EntryKind::Link {
            return Err(refused(&self.shown));
        }
        self.checked(
            std::fs::OpenOptions::new()
                .read(read || !write)
                .write(write)
                .open(self.location())?,
        )
    }

    /// Open the existing file at this name for reading so that nobody can
    /// rename or remove it meanwhile. A link there is refused.
    #[cfg(windows)]
    fn open_unmovable(&self) -> io::Result<File> {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};
        let file = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(crate::pinned_dir::FILE_FLAG_OPEN_REPARSE_POINT)
            .open(self.location())?;
        // The link itself was opened, so nothing can replace it unseen.
        if file.metadata()?.file_type().is_symlink() {
            return Err(refused(&self.shown));
        }
        self.admitted(file)
    }

    /// Open an existing file for appending, or exclusively create a new one.
    pub fn open_append(&self, read: bool, create_new: bool) -> io::Result<File> {
        if self.kind()? == Some(EntryKind::Link) {
            return Err(refused(&self.shown));
        }
        self.checked(
            std::fs::OpenOptions::new()
                .create_new(create_new)
                .read(read)
                .append(true)
                .open(self.location())?,
        )
    }

    /// Create a file at this name and open it for writing. Fails if anything
    /// stands there.
    pub fn create_new(&self, _mode: Option<u32>) -> io::Result<File> {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(self.location())
    }

    fn open_folder(&self, next: &OsStr) -> io::Result<PinnedDir> {
        let location = self.compared_location();
        let folder = open_folder(&location, self.is_exact)?;
        judged_folder(folder, &location, next, &self.shown, self.is_exact)
    }

    /// Create a folder at this name. Fails if anything stands there.
    pub fn create_folder(&self, _mode: Option<u32>) -> io::Result<()> {
        std::fs::create_dir(self.location())
    }

    fn unlink(&self) -> io::Result<()> {
        std::fs::remove_file(self.location())
    }

    /// Remove the empty folder at this name.
    pub fn remove_folder(&self) -> io::Result<()> {
        std::fs::remove_dir(self.location())
    }

    /// Rename to `to`, replacing a file there.
    pub fn rename_over(&self, to: &Self) -> io::Result<()> {
        crate::fs_lock::rename_over(&self.location(), &to.location())
    }

    fn link_as(&self, to: &Self) -> io::Result<()> {
        std::fs::hard_link(self.location(), to.location())
    }

    #[cfg(windows)]
    fn link_to(&self, target: &Path, target_is_folder: bool) -> io::Result<()> {
        if target_is_folder {
            std::os::windows::fs::symlink_dir(target, self.location())
        } else {
            std::os::windows::fs::symlink_file(target, self.location())
        }
    }

    /// Links can't be created on this system.
    #[cfg(not(windows))]
    fn link_to(&self, _target: &Path, _target_is_folder: bool) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    /// The text of the link at this name.
    pub fn read_link(&self) -> io::Result<PathBuf> {
        std::fs::read_link(self.location())
    }

    /// The names in the open folder, or none if it can't be listed.
    pub fn sibling_names(&self) -> Vec<OsString> {
        std::fs::read_dir(exact(&self.folder.path, self.is_exact)).map_or_else(
            |_| Vec::new(),
            |entries| entries.flatten().map(|entry| entry.file_name()).collect(),
        )
    }
}

fn split(path: &Path) -> io::Result<(&Path, &OsStr)> {
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => Ok((parent, name)),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "'{}' does not name an entry inside a directory",
                path.display()
            ),
        )),
    }
}

/// Open the folder whose real location is `location`, creating what is missing
/// if `created` is given. `next` is the name that is wanted in it, and `shown`
/// names the caller's path in a refusal.
fn hold(
    location: &Path,
    next: &OsStr,
    created: Option<&mut Vec<PathBuf>>,
    shown: &Path,
    is_exact: bool,
) -> io::Result<PinnedDir> {
    match open_folder(location, is_exact) {
        Ok(folder) => judged_folder(folder, location, next, shown, is_exact),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let (Some(created), Some(parent), Some(name)) =
                (created, location.parent(), location.file_name())
            else {
                return Err(error);
            };
            let above = hold(parent, name, Some(created), shown, is_exact)?;
            let folder = create_and_open(&above, name, created, is_exact)?;
            // On Unix the folder was opened by its name in the held one.
            if cfg!(unix) {
                return Ok(folder);
            }
            judged_folder(folder, &above.path.join(name), next, shown, is_exact)
        }
        // A link stands where the check saw a folder.
        Err(_)
            if std::fs::symlink_metadata(exact(location, is_exact))
                .is_ok_and(|metadata| metadata.file_type().is_symlink()) =>
        {
            Err(refused(shown))
        }
        Err(error) => Err(error),
    }
}

/// `folder`, which was opened as `location`, if it is the one that was judged.
///
/// The path was resolved when it was judged, so the folder is at exactly this
/// location unless something on the way was replaced. The system can also
/// report another spelling of the same folder, such as `docs` for a `Docs` that
/// did not exist yet when it was judged. Then the running call has to be
/// allowed to write `next` in the folder as it is reported.
fn judged_folder(
    mut folder: PinnedDir,
    location: &Path,
    next: &OsStr,
    shown: &Path,
    is_exact: bool,
) -> io::Result<PinnedDir> {
    // Without an answer nothing can be compared. Linux needs `/proc` for it.
    let actual =
        crate::task_temp_reads::opened_location_as(&folder.file, &exact(location, is_exact))
            .map_err(|error| crate::opened_floor::location_unknown(shown, &error))?;
    let actual = plain(&actual);
    if actual == plain(location) {
        return Ok(folder);
    }
    let is_admitted = call_places::current().is_some_and(|places| {
        places.admits_write(&if next.is_empty() {
            actual.clone()
        } else {
            actual.join(next)
        })
    });
    let is_same = || -> io::Result<bool> {
        let resolved = std::fs::canonicalize(exact(location, is_exact))?;
        Ok(open_folder(&resolved, is_exact)?.identity()? == folder.identity()?)
    };
    if !is_admitted || !is_same().unwrap_or(false) {
        return Err(refused(shown));
    }
    folder.path = actual;
    Ok(folder)
}

/// Create the folder `name` in `above`, or use the one that somebody else
/// created meanwhile. A link there is never followed.
fn create_and_open(
    above: &PinnedDir,
    name: &OsStr,
    created: &mut Vec<PathBuf>,
    is_exact: bool,
) -> io::Result<PinnedDir> {
    let location = above.path.join(name);
    #[cfg(unix)]
    let made = {
        let name = crate::pinned_dir::os_cstring(name)?;
        // SAFETY: the folder is open and the name is NUL-terminated.
        done(unsafe { libc::mkdirat(above.as_raw_fd(), name.as_ptr(), 0o777) })
    };
    #[cfg(not(unix))]
    let made = std::fs::create_dir(exact(&location, is_exact));
    match made {
        Ok(()) => created.push(location.clone()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    #[cfg(unix)]
    {
        let _ = is_exact;
        above.open_dir_at(name)
    }
    #[cfg(not(unix))]
    open_folder(&location, is_exact)
}

/// Whether `path` is a Windows path that begins with `\\?\`. Windows takes
/// such a path as it is. From any other path it removes a space or a dot at
/// the end of a name, which can lead to the file next to it.
fn is_exact(path: &Path) -> bool {
    cfg!(windows) && path.as_os_str().as_encoded_bytes().starts_with(br"\\?\")
}

/// The real location `location` for a call by path, in the exact form if the
/// caller used it. Locations are compared without the prefix.
pub(crate) fn exact(location: &Path, is_exact: bool) -> PathBuf {
    let text = location.as_os_str().as_encoded_bytes();
    if !is_exact || text.starts_with(br"\\?\") {
        return location.to_path_buf();
    }
    let (prefix, rest) = if text.starts_with(br"\\") {
        (r"\\?\UNC", 1)
    } else {
        (r"\\?\", 0)
    };
    let mut exact = OsString::from(prefix);
    // SAFETY: the text comes from an `OsStr`, and what is cut off its start is
    // one ASCII character at most.
    exact.push(unsafe { OsStr::from_encoded_bytes_unchecked(&text[rest..]) });
    PathBuf::from(exact)
}

#[cfg(unix)]
fn open_folder(location: &Path, _is_exact: bool) -> io::Result<PinnedDir> {
    match PinnedDir::open(location) {
        // Files can be created in a folder that may not be listed.
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            PinnedDir::open_for_names(location)
        }
        result => result,
    }
}

#[cfg(any(windows, test))]
pub(crate) const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;

/// Open the folder at `location` so that nobody can rename it meanwhile.
///
/// A link is refused. A folder where a disk is mounted has the same mark as a
/// junction, so both are followed, and [`judged_folder`] compares where that
/// led. Any other mark, such as that of a cloud folder, belongs to an ordinary
/// folder.
#[cfg(windows)]
fn open_folder(location: &Path, is_exact: bool) -> io::Result<PinnedDir> {
    use crate::pinned_dir::FILE_FLAG_OPEN_REPARSE_POINT;
    let path = exact(location, is_exact);
    let mut file = open_unrenamable(&path, FILE_FLAG_OPEN_REPARSE_POINT)?;
    if reparse_tag(&file)? == Some(IO_REPARSE_TAG_MOUNT_POINT) {
        file = open_unrenamable(&path, 0)?;
    }
    // This is false for a mark that stands for another name.
    if !file.metadata()?.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    Ok(PinnedDir::from_open_file(
        file,
        location.to_path_buf(),
        None,
    ))
}

/// A folder may be open to use but not to list, or the other way round. Either
/// right counts as reading, so while the handle is open Windows refuses to
/// rename the folder. A handle for its attributes alone would not stop that,
/// so a folder that grants neither right is not opened.
#[cfg(windows)]
fn open_unrenamable(path: &Path, flags: u32) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE,
    };
    let open = |right| {
        std::fs::OpenOptions::new()
            .access_mode(right | FILE_READ_ATTRIBUTES)
            // Without FILE_SHARE_DELETE, nobody can rename the folder.
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(flags | crate::pinned_dir::FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
    };
    match open(FILE_TRAVERSE) {
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => open(FILE_LIST_DIRECTORY),
        result => result,
    }
}

/// The kind of mark that the opened file or folder has, if any.
#[cfg(windows)]
pub(crate) fn reparse_tag(file: &File) -> io::Result<Option<u32>> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileAttributeTagInfo, GetFileInformationByHandleEx, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_ATTRIBUTE_TAG_INFO,
    };
    let mut info = FILE_ATTRIBUTE_TAG_INFO {
        FileAttributes: 0,
        ReparseTag: 0,
    };
    // SAFETY: the handle is open, and `info` has the type and size that this
    // class of information fills.
    let done = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileAttributeTagInfo,
            (&raw mut info).cast(),
            std::mem::size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    };
    if done == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((info.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0).then_some(info.ReparseTag))
}

#[cfg(test)]
#[path = "held_entry_tests.rs"]
mod tests;
