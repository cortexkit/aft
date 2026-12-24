//! Removes the inspect cache folders of projects that no longer exist.
//!
//! Each project's cache is a folder named after a hash of the project's path.
//! The hash can't be turned back into the path, so a project that opens its
//! folder records the path in it. A folder goes when its recorded project is
//! gone. Folders from builds that recorded nothing go once nobody has used
//! them for [`UNRECORDED_IDLE`].
//!
//! The sweep never removes a folder with a live writer lease or a live reader.

use crate::path_identity::{folder_is_gone, ProjectRootId};
use crate::root_cache::writer_lease_path;
use aft_base::folder_pass::{FolderPass, PassTotals, Visit};
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

/// The file in a project's folder that holds the project's path.
const PROJECT_FILE: &str = "project-path";
/// A folder without a record goes after this long without use.
const UNRECORDED_IDLE: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// A folder is moved to this prefix before its files are deleted, so a project
/// that opens its cache meanwhile gets a new folder instead of one that is
/// being emptied. A leftover from a stopped process is deleted when met again.
const RETIRED_PREFIX: &str = ".retired-";
/// Folders one run looks at, and how long it may take.
const RUN_LIMIT: usize = 100;
const RUN_BUDGET: Duration = Duration::from_secs(5);

/// Record which project `scope_dir` belongs to. Failing only means that the
/// folder is kept longer, so a failure is not the caller's.
pub(super) fn record_project(scope_dir: &Path, project_root: &Path) {
    // The folder is named after this form of the path (`project_scope_key`).
    let Some(root) = ProjectRootId::from_path(project_root)
        .ok()
        .map(ProjectRootId::into_path_buf)
        .filter(|root| root.is_absolute())
    else {
        return;
    };
    let Some(bytes) = path_bytes(&root) else {
        return;
    };
    let record = scope_dir.join(PROJECT_FILE);
    if fs::read(&record).is_ok_and(|recorded| recorded == bytes) {
        return;
    }
    let temporary = scope_dir.join(format!("{PROJECT_FILE}.tmp.{}", unique()));
    let written = crate::private_storage::write(&temporary, &bytes)
        .and_then(|()| crate::fs_lock::rename_over(&temporary, &record));
    if let Err(error) = written {
        let _ = fs::remove_file(&temporary);
        crate::slog_debug!(
            "could not record the project of inspect cache {}: {error}",
            scope_dir.display()
        );
    }
}

fn unique() -> String {
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |now| now.as_nanos());
    format!("{}.{nanos}", std::process::id())
}

#[cfg(unix)]
fn path_bytes(path: &Path) -> Option<Vec<u8>> {
    use std::os::unix::ffi::OsStrExt;
    Some(path.as_os_str().as_bytes().to_vec())
}

#[cfg(unix)]
fn path_from_bytes(bytes: Vec<u8>) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    Some(PathBuf::from(std::ffi::OsString::from_vec(bytes)))
}

#[cfg(not(unix))]
fn path_bytes(path: &Path) -> Option<Vec<u8>> {
    path.to_str().map(|path| path.as_bytes().to_vec())
}

#[cfg(not(unix))]
fn path_from_bytes(bytes: Vec<u8>) -> Option<PathBuf> {
    String::from_utf8(bytes).ok().map(PathBuf::from)
}

/// The project recorded in a folder: `None` when nothing usable is recorded.
fn recorded_project(scope_dir: &Path) -> io::Result<Option<PathBuf>> {
    match fs::read(scope_dir.join(PROJECT_FILE)) {
        Ok(bytes) => Ok(path_from_bytes(bytes).filter(|path| path.is_absolute())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Removes stale folders from one `inspect` folder over many short runs.
#[derive(Debug, Default)]
pub struct InspectScopeSweep {
    pass: FolderPass,
}

impl InspectScopeSweep {
    /// Look at the next project folders under `inspect_root`. Returns the
    /// totals once all of them have been looked at.
    pub fn run(&mut self, inspect_root: &Path) -> io::Result<Option<PassTotals>> {
        self.run_at(inspect_root, SystemTime::now(), RUN_LIMIT)
    }

    fn run_at(
        &mut self,
        inspect_root: &Path,
        now: SystemTime,
        limit: usize,
    ) -> io::Result<Option<PassTotals>> {
        self.pass
            .run(inspect_root, limit, RUN_BUDGET, |entry, deadline| {
                visit(inspect_root, entry, now, deadline)
            })
    }
}

fn visit(inspect_root: &Path, entry: &fs::DirEntry, now: SystemTime, deadline: Instant) -> Visit {
    let name = entry.file_name();
    if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
        return Visit::Skipped;
    }
    let scope_dir = entry.path();
    if name
        .as_encoded_bytes()
        .starts_with(RETIRED_PREFIX.as_bytes())
    {
        let _ = fs::remove_dir_all(&scope_dir);
        return Visit::Skipped;
    }
    if !is_scope_key(&name) {
        return Visit::Skipped;
    }
    let Ok(project) = recorded_project(&scope_dir) else {
        return Visit::Kept;
    };
    let stale = match &project {
        Some(project) => confirmed_gone(project),
        None => unused_since(&scope_dir, now - UNRECORDED_IDLE, deadline),
    };
    if !stale {
        return Visit::Kept;
    }
    match remove(inspect_root, &scope_dir, &name, project.as_deref()) {
        Ok(true) => Visit::Removed,
        Ok(false) => Visit::Kept,
        Err(error) => {
            crate::slog_debug!(
                "could not remove stale inspect cache {}: {error}",
                scope_dir.display()
            );
            Visit::Kept
        }
    }
}

fn is_scope_key(name: &OsStr) -> bool {
    name.len() == 16
        && name
            .as_encoded_bytes()
            .iter()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

/// [`folder_is_gone`], also "can't tell" when the disk doesn't answer in time.
fn confirmed_gone(project: &Path) -> bool {
    crate::bounded_io::run(project, None, |project| Ok(folder_is_gone(&project))).unwrap_or(false)
}

/// Whether nothing in the folder was written after `cutoff`. Reader markers
/// and the writer's lease are renewed while the cache is open, so every file
/// counts. Running out of time means "can't tell".
fn unused_since(folder: &Path, cutoff: SystemTime, deadline: Instant) -> bool {
    let old = |metadata: &fs::Metadata| metadata.modified().is_ok_and(|at| at < cutoff);
    let Ok(entries) = fs::read_dir(folder) else {
        return false;
    };
    let mut empty = true;
    for entry in entries {
        if Instant::now() >= deadline {
            return false;
        }
        empty = false;
        let Ok((entry, metadata)) = entry.and_then(|entry| {
            let metadata = entry.metadata()?;
            Ok((entry, metadata))
        }) else {
            return false;
        };
        let unused = if metadata.is_dir() {
            unused_since(&entry.path(), cutoff, deadline)
        } else {
            old(&metadata)
        };
        if !unused {
            return false;
        }
    }
    // An empty folder has only its own time to go by.
    !empty || fs::symlink_metadata(folder).is_ok_and(|metadata| old(&metadata))
}

/// Windows refuses to rename a folder while anybody has a file in it open. A
/// virus scanner or the search indexer often opens a file just after it was
/// written, so a refusal is tried again for a moment.
fn rename_folder(from: &Path, to: &Path) -> io::Result<()> {
    let give_up = Instant::now() + Duration::from_secs(1);
    loop {
        match fs::rename(from, to) {
            Err(error)
                if cfg!(windows)
                    && error.kind() == io::ErrorKind::PermissionDenied
                    && Instant::now() < give_up =>
            {
                std::thread::sleep(Duration::from_millis(20));
            }
            result => return result,
        }
    }
}

/// Remove `scope_dir` unless somebody uses it. Returns whether it was removed.
fn remove(
    inspect_root: &Path,
    scope_dir: &Path,
    name: &OsStr,
    project: Option<&Path>,
) -> io::Result<bool> {
    // Holding the lease keeps every writer out until the folder has moved.
    let mut lease = match crate::fs_lock::try_acquire_once(&writer_lease_path(scope_dir)) {
        Ok(lease) => lease,
        Err(crate::fs_lock::AcquireError::Timeout) => return Ok(false),
        Err(crate::fs_lock::AcquireError::Io(error)) => return Err(error),
    };
    if crate::root_cache::sweep_all_read_markers(scope_dir).protected {
        return Ok(false);
    }
    // A project that opened the folder since the first look has recorded
    // itself, and a recorded project can have come back.
    if recorded_project(scope_dir)?.as_deref() != project
        || project.is_some_and(|project| !confirmed_gone(project))
    {
        return Ok(false);
    }
    // Windows can't rename a folder that holds an open file.
    lease.stop_heartbeat_for_removal();
    let retired = inspect_root.join(format!(
        "{RETIRED_PREFIX}{}.{}",
        name.to_string_lossy(),
        unique()
    ));
    rename_folder(scope_dir, &retired)?;
    drop(lease);
    if let Err(error) = fs::remove_dir_all(&retired) {
        crate::slog_debug!(
            "a later pass deletes the rest of stale inspect cache {}: {error}",
            retired.display()
        );
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::super::cache::InspectCache;
    use super::*;
    use crate::path_identity::project_scope_key;

    const DAY: Duration = Duration::from_secs(24 * 60 * 60);

    struct Fixture {
        folder: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            Self {
                folder: tempfile::tempdir().unwrap(),
            }
        }

        fn inspect(&self) -> PathBuf {
            self.folder.path().join("inspect")
        }

        /// A project that opened its cache. The cache stays open while the
        /// returned value lives.
        fn project(&self, path: &str) -> (PathBuf, PathBuf, InspectCache) {
            let root = self.folder.path().join(path);
            fs::create_dir_all(&root).unwrap();
            let scope = self.inspect().join(project_scope_key(&root));
            let cache = InspectCache::open(self.inspect(), root.clone()).unwrap();
            assert!(cache.sqlite_path().starts_with(&scope));
            (root, scope, cache)
        }

        /// A folder a build without the record left, last used `idle` ago.
        fn unrecorded(&self, key: &str, idle: Duration) -> PathBuf {
            let scope = self.inspect().join(key);
            fs::create_dir_all(scope.join("nested")).unwrap();
            let file = fs::File::create(scope.join("nested/facts.sqlite")).unwrap();
            file.set_modified(SystemTime::now() - idle).unwrap();
            scope
        }

        fn sweep(&self) -> PassTotals {
            InspectScopeSweep::default()
                .run(&self.inspect())
                .unwrap()
                .expect("the folders fit in one run")
        }
    }

    fn totals(examined: u64, removed: u64) -> PassTotals {
        PassTotals { examined, removed }
    }

    #[test]
    fn a_deleted_project_loses_its_folder_and_an_existing_one_keeps_it() {
        let fixture = Fixture::new();
        let (deleted, stale, cache) = fixture.project("deleted");
        let (_kept, live, kept_cache) = fixture.project("kept");
        drop((cache, kept_cache));
        // Not used for a long time, but the project is still there.
        for entry in fs::read_dir(&live).unwrap() {
            let path = entry.unwrap().path();
            if path.is_file() {
                let file = fs::File::options().write(true).open(path).unwrap();
                file.set_modified(SystemTime::now() - 90 * DAY).unwrap();
            }
        }
        assert_eq!(fixture.sweep(), totals(2, 0));

        fs::remove_dir_all(&deleted).unwrap();
        assert_eq!(fixture.sweep(), totals(2, 1));
        assert!(!stale.exists());
        assert!(live.is_dir());
        assert_eq!(
            fs::read_dir(fixture.inspect()).unwrap().count(),
            1,
            "the moved folder was deleted too"
        );
    }

    #[test]
    fn a_project_on_a_disconnected_disk_keeps_its_folder() {
        let fixture = Fixture::new();
        let (_, scope, cache) = fixture.project("volume/project");
        drop(cache);
        let volume = fixture.folder.path().join("volume");
        let away = fixture.folder.path().join("away");
        fs::rename(&volume, &away).unwrap();
        assert_eq!(fixture.sweep(), totals(1, 0));
        assert!(scope.is_dir());

        // The disk is back without the project.
        fs::create_dir(&volume).unwrap();
        assert_eq!(fixture.sweep(), totals(1, 1));
        assert!(!scope.exists());
    }

    #[test]
    fn a_live_writer_or_reader_keeps_the_folder_of_a_deleted_project() {
        let fixture = Fixture::new();
        let (root, scope, writer) = fixture.project("deleted");
        fs::remove_dir_all(&root).unwrap();
        assert_eq!(fixture.sweep(), totals(1, 0));
        assert!(writer.sqlite_path().is_file());

        let reader = crate::root_cache::ReadMarker::create(&scope, "generation").unwrap();
        drop(writer);
        assert_eq!(fixture.sweep(), totals(1, 0));
        assert!(scope.is_dir());

        drop(reader);
        assert_eq!(fixture.sweep(), totals(1, 1));
        assert!(!scope.exists());
    }

    #[test]
    fn a_folder_without_a_record_goes_after_thirty_unused_days() {
        let fixture = Fixture::new();
        let old = fixture.unrecorded("00000000000000aa", 31 * DAY);
        let recent = fixture.unrecorded("00000000000000bb", 29 * DAY);
        let marked = fixture.unrecorded("00000000000000cc", 31 * DAY);
        let foreign = fixture.unrecorded("unconfigured", 31 * DAY);
        let reader = crate::root_cache::ReadMarker::create(&marked, "generation").unwrap();
        assert_eq!(fixture.sweep(), totals(3, 1));
        assert!(!old.exists());
        assert!(recent.is_dir() && marked.is_dir() && foreign.is_dir());
        drop(reader);
    }

    #[test]
    fn an_old_folder_that_is_opened_again_gets_a_record() {
        let fixture = Fixture::new();
        let root = fixture.folder.path().join("project");
        fs::create_dir_all(&root).unwrap();
        let scope = fixture.unrecorded(&project_scope_key(&root), 90 * DAY);
        assert_eq!(recorded_project(&scope).unwrap(), None);
        drop(InspectCache::open(fixture.inspect(), root.clone()).unwrap());
        let recorded = recorded_project(&scope).unwrap().unwrap();
        assert_eq!(project_scope_key(&recorded), project_scope_key(&root));
        assert_eq!(fixture.sweep(), totals(1, 0));

        // The record also reaches a folder that is only ever read.
        fs::remove_file(scope.join(PROJECT_FILE)).unwrap();
        drop(InspectCache::open_readonly(fixture.inspect(), root).unwrap());
        assert_eq!(recorded_project(&scope).unwrap(), Some(recorded));
    }

    #[test]
    fn many_folders_are_removed_over_several_runs() {
        let fixture = Fixture::new();
        for index in 0..5 {
            fixture.unrecorded(&format!("{index:016x}"), 31 * DAY);
        }
        // What a process stopped in the middle of a removal left behind.
        fs::create_dir_all(fixture.inspect().join(".retired-0.1.2/nested")).unwrap();
        let mut sweep = InspectScopeSweep::default();
        let mut unfinished = 0;
        let done = loop {
            let run = sweep.run_at(&fixture.inspect(), SystemTime::now(), 2);
            match run.unwrap() {
                Some(done) => break done,
                None => unfinished += 1,
            }
            assert!(unfinished < 20);
        };
        assert!(unfinished >= 2);
        assert_eq!(done, totals(5, 5));
        assert_eq!(fs::read_dir(fixture.inspect()).unwrap().count(), 0);
    }
}
