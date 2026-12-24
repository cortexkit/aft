//! The macOS app folder around a program, held open and copied as one version.
//!
//! The code signature of an app's program names the app's `Info.plist` and its
//! list of sealed files. macOS kills such a program when it is started from a
//! copy that lacks them, and also when they come from another version, so the
//! folder is copied whole or not at all.

use std::collections::BTreeMap;
use std::fs::{File, Metadata, OpenOptions, Permissions};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

#[cfg(any(test, feature = "test-support", feature = "test-hooks"))]
pub mod fixture;
mod seal;
#[cfg(test)]
mod tests;

/// What an app folder may hold beside its program. AFT's own app has about ten
/// small entries; a folder far above that is not one that AFT was built into,
/// and copying it for every command would cost too much.
const MAX_ENTRIES: usize = 64;
const MAX_BYTES: u64 = 16 * 1024 * 1024;

/// The app folder that holds `program`, when `program` lies at
/// `<folder>.app/Contents/MacOS/<program>`. Links are not resolved.
pub(super) fn enclosing(program: &Path) -> Option<&Path> {
    let macos = program.parent()?;
    let contents = macos.parent()?;
    let app = contents.parent()?;
    (macos.file_name()? == "MacOS"
        && contents.file_name()? == "Contents"
        && app.extension()? == "app")
        .then_some(app)
}

#[derive(Debug)]
pub(super) enum HoldError {
    /// The folder changed while it was read. Another try can succeed.
    Changed(String),
    /// The folder is not one that AFT copies, however often it is read.
    Unsuitable(String),
}

impl std::fmt::Display for HoldError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Changed(reason) | Self::Unsuitable(reason) => f.write_str(reason),
        }
    }
}

/// An entry's place in the file system. Two equal listings, one read before
/// all files were opened and one after, prove that the opened files were in
/// the folder together: an open file keeps its inode from being used again.
#[derive(Debug, PartialEq, Eq)]
struct Listed {
    kind: ListedKind,
    inode: (u64, u64),
    size: u64,
    modified: (i64, i64),
}

#[derive(Debug, PartialEq, Eq)]
enum ListedKind {
    Directory,
    File,
    Link(PathBuf),
}

impl Listed {
    fn new(kind: ListedKind, metadata: &Metadata) -> Self {
        Self {
            kind,
            inode: (metadata.dev(), metadata.ino()),
            size: metadata.size(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
        }
    }
}

enum Held {
    Directory,
    File(File),
    Link(PathBuf),
}

/// One version of an app folder: its files are open, so replacing or deleting
/// the folder on disk does not change what [`AppFolder::copy_into`] writes.
pub(super) struct AppFolder {
    root: PathBuf,
    /// The program below `root`: `Contents/MacOS/<program>`.
    program: PathBuf,
    /// Relative to `root`. The order puts a directory before its contents.
    entries: BTreeMap<PathBuf, Held>,
}

impl AppFolder {
    /// Hold the app folder around `program`, or `None` when `program` is not
    /// in one. `program` must have its links resolved.
    pub(super) fn around(program: &Path) -> Option<Result<Self, HoldError>> {
        let root = enclosing(program)?;
        let relative = program.strip_prefix(root).ok()?;
        Some(Self::hold(root, relative))
    }

    fn hold(root: &Path, program: &Path) -> Result<Self, HoldError> {
        Self::hold_observed(root, program, || {})
    }

    /// `opened` runs when every file is open, before the folder is read again.
    fn hold_observed(
        root: &Path,
        program: &Path,
        opened: impl FnOnce(),
    ) -> Result<Self, HoldError> {
        let before = list(root, program)?;
        let mut entries = BTreeMap::new();
        for (path, listed) in &before {
            let held = match &listed.kind {
                ListedKind::Directory => Held::Directory,
                ListedKind::Link(target) => Held::Link(target.clone()),
                ListedKind::File => {
                    let full = root.join(path);
                    // Nonblocking, so a pipe put there meanwhile cannot hang.
                    let file = OpenOptions::new()
                        .read(true)
                        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                        .open(&full)
                        .map_err(|error| read_error(&full, &error))?;
                    let metadata = file.metadata().map_err(|error| read_error(&full, &error))?;
                    if Listed::new(ListedKind::File, &metadata) != *listed {
                        return Err(HoldError::Changed(format!(
                            "{} changed while it was opened",
                            full.display()
                        )));
                    }
                    Held::File(file)
                }
            };
            if !path.as_os_str().is_empty() {
                entries.insert(path.clone(), held);
            }
        }
        if !matches!(entries.get(program), Some(Held::File(_))) {
            return Err(HoldError::Changed(format!(
                "{} has no program at {}",
                root.display(),
                program.display()
            )));
        }
        opened();
        if list(root, program)? != before {
            return Err(HoldError::Changed(format!(
                "{} changed while it was read",
                root.display()
            )));
        }
        Ok(Self {
            root: root.to_path_buf(),
            program: program.to_path_buf(),
            entries,
        })
    }

    pub(super) fn program_file(&self) -> &File {
        match self.entries.get(&self.program) {
            Some(Held::File(file)) => file,
            _ => unreachable!("a held app folder has its program"),
        }
    }

    fn name(&self) -> &Path {
        self.root
            .file_name()
            .expect("an app folder has a name")
            .as_ref()
    }

    /// The program below the directory that holds a copy of this folder.
    pub(super) fn program_in_copy(&self) -> PathBuf {
        self.name().join(&self.program)
    }

    /// Copy the held files into a new folder of the same name in `parent`.
    pub(super) fn copy_into(&self, parent: &Path) -> io::Result<()> {
        let copy = parent.join(self.name());
        crate::private_storage::create_dir(&copy)?;
        for (path, held) in &self.entries {
            let destination = copy.join(path);
            match held {
                Held::Directory => crate::private_storage::create_dir(&destination)?,
                Held::Link(target) => std::os::unix::fs::symlink(target, &destination)?,
                Held::File(file) => {
                    super::materialize(&self.root, file, &destination, super::link_image)?;
                    if file.metadata()?.mode() & 0o111 == 0 {
                        std::fs::set_permissions(&destination, Permissions::from_mode(0o400))?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Whether the copy in `parent` still has every entry. A program whose
    /// `Info.plist` is gone is as unusable as a missing program.
    pub(super) fn is_whole_in(&self, parent: &Path) -> bool {
        let copy = parent.join(self.name());
        self.entries.iter().all(|(path, held)| {
            copy.join(path)
                .symlink_metadata()
                .is_ok_and(|metadata| match held {
                    Held::Directory => metadata.is_dir(),
                    Held::Link(_) => metadata.is_symlink(),
                    Held::File(file) => {
                        metadata.is_file()
                            && file
                                .metadata()
                                .is_ok_and(|held| held.size() == metadata.size())
                    }
                })
        })
    }

    /// Put a checked copy into `directory` and return it, held open in turn.
    /// Later copies come from there: nobody else can write to it.
    ///
    /// The held files were in the folder together, but a placement that
    /// replaces them one by one may have been halfway at that moment. The
    /// signature decides: it names the other files by their hashes. When they
    /// don't match, the folder is read again until the placement is done.
    pub(super) fn publish_in(&self, directory: &Path) -> io::Result<Self> {
        self.publish_observed(directory, |_| {
            std::thread::sleep(std::time::Duration::from_millis(100))
        })
    }

    fn publish_observed(&self, directory: &Path, mut pause: impl FnMut(usize)) -> io::Result<Self> {
        const TRIES: usize = 20;
        let mut newer = None;
        for attempt in 1.. {
            let held = newer.as_ref().unwrap_or(self);
            // A new directory for each try, because macOS remembers what it
            // read from an app folder by path.
            let staging = staging(directory)?;
            held.copy_into(staging.path())?;
            let copy = staging.path().join(self.name());
            let reason = match seal::check(&copy) {
                Ok(()) => {
                    let published = directory.join(self.name());
                    std::fs::rename(&copy, &published)?;
                    return Self::hold(&published, &self.program)
                        .map_err(|error| io::Error::other(error.to_string()));
                }
                Err(reason) => reason,
            };
            let not_one_version = |reason: &str| {
                Err(io::Error::other(format!(
                    "{} is not one complete version: {reason}",
                    self.root.display()
                )))
            };
            if attempt == TRIES {
                return not_one_version(&reason);
            }
            pause(attempt);
            let Ok(again) = Self::hold(&self.root, &self.program) else {
                continue;
            };
            // Only the running version may be pinned, never its successor.
            if !same_file(self.program_file(), again.program_file())? {
                return not_one_version("its program was replaced while it started");
            }
            newer = Some(again);
        }
        unreachable!("the last try returns")
    }

    /// Replace a missing or damaged copy in `directory` in one step, so nobody
    /// sees a copy that is not complete.
    pub(super) fn restore_in(&self, directory: &Path) -> io::Result<()> {
        let staging = staging(directory)?;
        self.copy_into(staging.path())?;
        let place = directory.join(self.name());
        match std::fs::remove_dir_all(&place) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        std::fs::rename(staging.path().join(self.name()), place)
    }
}

fn staging(directory: &Path) -> io::Result<tempfile::TempDir> {
    tempfile::Builder::new()
        .prefix(".app-")
        .tempdir_in(directory)
}

fn same_file(left: &File, right: &File) -> io::Result<bool> {
    let (left, right) = (left.metadata()?, right.metadata()?);
    Ok((left.dev(), left.ino()) == (right.dev(), right.ino()))
}

fn read_error(path: &Path, error: &io::Error) -> HoldError {
    let reason = format!("cannot read {}: {error}", path.display());
    match error.raw_os_error() {
        Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP) => HoldError::Changed(reason),
        _ => HoldError::Unsuitable(reason),
    }
}

/// Read the names, places and link targets of everything in the folder,
/// without following a link. The empty path stands for the folder itself.
fn list(root: &Path, program: &Path) -> Result<BTreeMap<PathBuf, Listed>, HoldError> {
    let mut listed = BTreeMap::new();
    let mut bytes = 0u64;
    let mut pending = vec![PathBuf::new()];
    while let Some(path) = pending.pop() {
        let full = root.join(&path);
        let metadata = full
            .symlink_metadata()
            .map_err(|error| read_error(&full, &error))?;
        let kind = if metadata.is_dir() {
            for entry in full.read_dir().map_err(|error| read_error(&full, &error))? {
                let entry = entry.map_err(|error| read_error(&full, &error))?;
                pending.push(path.join(entry.file_name()));
                // `listed` lacks the directory being read, and the program
                // doesn't count.
                if listed.len() + pending.len() > MAX_ENTRIES + 1 {
                    return Err(HoldError::Unsuitable(format!(
                        "{} has more than {MAX_ENTRIES} entries beside its program",
                        root.display()
                    )));
                }
            }
            ListedKind::Directory
        } else if metadata.is_symlink() {
            let target = full
                .read_link()
                .map_err(|error| read_error(&full, &error))?;
            // A target that never goes up cannot leave the folder.
            if !target
                .components()
                .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
            {
                return Err(HoldError::Unsuitable(format!(
                    "{} links to {}",
                    full.display(),
                    target.display()
                )));
            }
            ListedKind::Link(target)
        } else if metadata.is_file() {
            if path != program {
                bytes = bytes.saturating_add(metadata.size());
            }
            if bytes > MAX_BYTES {
                return Err(HoldError::Unsuitable(format!(
                    "{} has more than {MAX_BYTES} bytes beside its program",
                    root.display()
                )));
            }
            ListedKind::File
        } else {
            return Err(HoldError::Unsuitable(format!(
                "{} is neither a file, a folder nor a link",
                full.display()
            )));
        };
        listed.insert(path, Listed::new(kind, &metadata));
    }
    Ok(listed)
}
