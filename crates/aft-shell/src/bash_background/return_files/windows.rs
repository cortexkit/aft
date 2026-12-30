//! Places a returned file on Windows, through directory handles.

use super::receiver::{
    before_publish_for_test, copy_staged, stopped_for_test, Publication, Recorder,
};
use super::StagingRecord;
use crate::bash_background::persistence::PinnedDir;
use crate::file_identity::FileIdentity;
use aft_edit::edit::finished_file::{self, Put};
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Seek, SeekFrom};
use std::path::Path;

pub(super) type Directory = PinnedDir;

/// `ERROR_DIRECTORY`: the name is not that of a folder.
const NOT_A_FOLDER: i32 = 267;
/// `ERROR_INVALID_NAME`: Windows allows no such name.
const INVALID_NAME: i32 = 123;

/// What is at a name, or an open file, without following a link.
#[derive(Clone, Copy)]
pub(super) struct Entry {
    len: u64,
    regular: bool,
    identity: FileIdentity,
}

impl Entry {
    pub(super) fn len(&self) -> u64 {
        self.len
    }

    pub(super) fn is_regular(&self) -> bool {
        self.regular
    }

    /// A file system that reports no identity gives no proof either way.
    pub(super) fn same_file(&self, other: &Self) -> bool {
        self.identity != FileIdentity::Unavailable && self.identity == other.identity
    }
}

/// Whether opening a folder failed because a symlink, a junction or something
/// else than a folder now has its name.
pub(super) fn not_a_folder(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::InvalidData || error.raw_os_error() == Some(NOT_A_FOLDER)
}

pub(super) fn open_directory(path: &Path) -> io::Result<Directory> {
    PinnedDir::open(path)
}

pub(super) fn open_directory_at(parent: &Directory, name: &OsStr) -> io::Result<Directory> {
    parent.repair_child(name)
}

fn ordinary(name: &OsStr) -> io::Result<()> {
    if finished_file::is_ordinary_name(name) {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(INVALID_NAME))
    }
}

pub(super) fn make_directory_at(parent: &Directory, name: &OsStr) -> io::Result<()> {
    ordinary(name)?;
    parent.repair_create_dir(name).map(|_| ())
}

pub(super) fn stat_file(file: &fs::File) -> io::Result<Entry> {
    let metadata = file.metadata()?;
    Ok(Entry {
        len: metadata.len(),
        regular: metadata.is_file(),
        identity: FileIdentity::of_file(file),
    })
}

pub(super) fn stat_at(directory: &Directory, name: &OsStr) -> io::Result<Option<Entry>> {
    match directory.entry_at(name) {
        Ok(entry) => stat_file(&entry).map(Some),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub(super) fn open_existing(directory: &Directory, name: &OsStr) -> io::Result<fs::File> {
    directory.open_file(name, false)
}

pub(super) fn stat_private(private: &PinnedDir, name: &OsStr) -> io::Result<Option<Entry>> {
    stat_at(private, name)
}

/// Put the staged file at its destination. Its bytes are always copied to a
/// recorded temp file in the destination's folder first. A file moved out of
/// the private folder would keep that folder's access rules, which let nobody
/// but this account read it, instead of taking those of its new folder.
/// Returns the file now at the destination.
///
/// The temp file is created through the folder's handle. While it is open,
/// Windows renames neither that folder nor one above it, so the names used
/// below lead to that same folder.
pub(super) fn publish(file: &Publication<'_>, record: &mut Recorder<'_>) -> io::Result<Entry> {
    ordinary(file.name)?;
    let temp = file.directory_path.join(file.staged_name);
    let destination = file.directory_path.join(file.name);
    // Saved before the temp file exists, so a restart can remove it.
    record(&StagingRecord {
        files: vec![temp.clone()],
        dirs: Vec::new(),
    })?;
    let mut out = file.directory.repair_new_file(file.staged_name)?;
    let written = stat_file(&out)?;
    let published = (|| {
        file.directory.ensure_current_identity()?;
        if file.replaces {
            finished_file::copy_access(&destination, &temp)?;
        }
        let mut source = file.staged.try_clone()?;
        source.seek(SeekFrom::Start(0))?;
        copy_staged(&mut source, &mut out)?;
        aft_store::sync::sync_all(&out, &temp)?;
        before_publish_for_test(&temp)?;
        file.check_local_file()?;
        if file.only_new {
            // A link, unlike a rename, fails when a file has that name
            // already. The temp name is removed below.
            fs::hard_link(&temp, &destination)?;
            return Ok(written);
        }
        if !file.replaces {
            crate::fs_lock::rename_over(&temp, &destination)?;
            return Ok(written);
        }
        let old = stat_at(file.directory, file.name)?;
        match (finished_file::put_over(&destination, &temp)?, old) {
            (Put::Renamed, _) | (Put::Rewritten, None) => Ok(written),
            (Put::Rewritten, Some(old)) => Ok(old),
        }
    })();
    drop(out);
    let left_for_a_restart = published.as_ref().is_err_and(stopped_for_test);
    // Remove only the temp file created here, never an entry put in its place.
    if !left_for_a_restart
        && stat_at(file.directory, file.staged_name)
            .ok()
            .flatten()
            .is_some_and(|entry| entry.same_file(&written))
    {
        let _ = if file.only_new && published.is_ok() {
            // The file has two names now, and the removal below refuses such
            // a file. The open folder keeps this path from leading elsewhere.
            fs::remove_file(&temp)
        } else {
            file.directory.repair_remove_file(file.staged_name)
        };
    }
    published
}
