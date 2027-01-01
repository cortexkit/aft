use std::collections::BTreeMap;
use std::ffi::{CString, OsStr};
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use notify::event::{
    CreateKind, DataChange, Flag, MetadataKind, ModifyKind, RemoveKind, RenameMode,
};
use notify::{Event, EventKind};

const MASK: u32 = libc::IN_ATTRIB
    | libc::IN_CREATE
    | libc::IN_DELETE
    | libc::IN_DELETE_SELF
    | libc::IN_MODIFY
    | libc::IN_MOVE_SELF
    | libc::IN_MOVED_FROM
    | libc::IN_MOVED_TO;

#[derive(Default)]
pub(super) struct Watches {
    projects: BTreeMap<u64, ProjectWatches>,
    // The kernel assigns a descriptor to an inode, not to a project or path.
    paths: BTreeMap<i32, Vec<Subscription>>,
}

// Sorted by project and path. Most descriptors have just one subscription.
type Subscription = (u64, PathBuf);

#[derive(Default)]
struct ProjectWatches {
    descriptors: BTreeMap<PathBuf, i32>,
    rename: Option<(u32, Vec<PathBuf>)>,
}

impl Watches {
    pub(super) fn add(&mut self, fd: &OwnedFd, project: u64, path: &Path) -> notify::Result<()> {
        let name = CString::new(path.as_os_str().as_bytes()).map_err(|error| {
            notify::Error::io(io::Error::new(io::ErrorKind::InvalidInput, error))
                .add_path(path.to_path_buf())
        })?;
        // SAFETY: fd is live and name is NUL terminated. Add to an existing
        // mask rather than replacing it when another subscription shares the inode.
        let descriptor = unsafe {
            libc::inotify_add_watch(fd.as_raw_fd(), name.as_ptr(), MASK | libc::IN_MASK_ADD)
        };
        if descriptor == -1 {
            let error = io::Error::last_os_error();
            return Err(if error.raw_os_error() == Some(libc::ENOSPC) {
                notify::Error::new(notify::ErrorKind::MaxFilesWatch)
            } else {
                notify::Error::io(error)
            }
            .add_path(path.to_path_buf()));
        }
        let descriptors = &mut self.projects.entry(project).or_default().descriptors;
        if let Some(old) = descriptors.insert(path.to_path_buf(), descriptor) {
            if old != descriptor {
                self.detach(fd, old, project, path);
            }
        }
        let paths = self.paths.entry(descriptor).or_default();
        if let Err(index) =
            paths.binary_search_by(|(id, watched)| (*id, watched.as_path()).cmp(&(project, path)))
        {
            paths.insert(index, (project, path.to_path_buf()));
        }
        Ok(())
    }

    pub(super) fn remove(&mut self, fd: &OwnedFd, project: u64, path: &Path) -> notify::Result<()> {
        let Some(descriptor) = self
            .projects
            .get_mut(&project)
            .and_then(|watches| watches.descriptors.remove(path))
        else {
            return Err(notify::Error::watch_not_found().add_path(path.to_path_buf()));
        };
        self.detach(fd, descriptor, project, path);
        Ok(())
    }

    pub(super) fn remove_project(&mut self, fd: &OwnedFd, project: u64) {
        if let Some(watches) = self.projects.remove(&project) {
            for (path, descriptor) in watches.descriptors {
                self.detach(fd, descriptor, project, &path);
            }
        }
    }

    fn detach(&mut self, fd: &OwnedFd, descriptor: i32, project: u64, path: &Path) {
        if let Some(paths) = self.paths.get_mut(&descriptor) {
            if let Ok(index) = paths
                .binary_search_by(|(id, watched)| (*id, watched.as_path()).cmp(&(project, path)))
            {
                paths.remove(index);
            }
            if paths.is_empty() {
                self.paths.remove(&descriptor);
                // SAFETY: fd is live; descriptor is an integer watch ID.
                unsafe { libc::inotify_rm_watch(fd.as_raw_fd(), descriptor) };
            }
        }
    }

    /// A target of `None` broadcasts a queue-wide loss to every project.
    pub(super) fn decode(&mut self, mut bytes: &[u8]) -> Vec<(Option<u64>, Event)> {
        let mut events = Vec::new();
        let header = std::mem::size_of::<libc::inotify_event>();
        while bytes.len() >= header {
            // SAFETY: there are at least header bytes. The buffer need not be aligned.
            let record = unsafe {
                bytes
                    .as_ptr()
                    .cast::<libc::inotify_event>()
                    .read_unaligned()
            };
            let Some(name) = bytes.get(header..header + record.len as usize) else {
                self.queue_loss(&mut events);
                break;
            };
            bytes = &bytes[header + name.len()..];
            let name = &name[..name
                .iter()
                .position(|byte| *byte == 0)
                .unwrap_or(name.len())];
            self.translate(record, name, &mut events);
        }
        events
    }

    fn queue_loss(&mut self, events: &mut Vec<(Option<u64>, Event)>) {
        for project in self.projects.values_mut() {
            project.rename = None;
        }
        events.push((None, loss()));
    }

    fn translate(
        &mut self,
        record: libc::inotify_event,
        name: &[u8],
        events: &mut Vec<(Option<u64>, Event)>,
    ) {
        let is = |bit| record.mask & bit != 0;
        if is(libc::IN_Q_OVERFLOW) {
            self.queue_loss(events);
            return;
        }
        if is(libc::IN_IGNORED | libc::IN_DELETE_SELF) {
            if let Some(watched) = self.paths.remove(&record.wd) {
                for paths in watched.chunk_by(|a, b| a.0 == b.0) {
                    let id = paths[0].0;
                    let event = if is(libc::IN_DELETE_SELF) {
                        with_paths(
                            EventKind::Remove(RemoveKind::Any),
                            paths.iter().map(|(_, path)| path.clone()),
                        )
                    } else {
                        // Explicit removals already erased this descriptor; an
                        // unexpected removal means the project needs repair.
                        loss()
                    };
                    events.push((Some(id), event));
                    let project = self.projects.get_mut(&id).unwrap();
                    for (_, path) in paths {
                        project.descriptors.remove(path);
                    }
                }
            }
            return;
        }
        if let Some(watched) = self.paths.get(&record.wd) {
            for paths in watched.chunk_by(|a, b| a.0 == b.0) {
                let id = paths[0].0;
                let project = self.projects.get_mut(&id).unwrap();
                if is(libc::IN_UNMOUNT) {
                    project.rename = None;
                    events.push((Some(id), loss()));
                }
                project.translate(record, name, paths, |event| events.push((Some(id), event)));
            }
        }
    }
}

impl ProjectWatches {
    fn translate(
        &mut self,
        record: libc::inotify_event,
        name: &[u8],
        watched: &[Subscription],
        mut emit: impl FnMut(Event),
    ) {
        let is = |bit| record.mask & bit != 0;
        let paths = || {
            watched.iter().map(|(_, path)| {
                if name.is_empty() {
                    path.clone()
                } else {
                    path.join(OsStr::from_bytes(name))
                }
            })
        };
        let rename = |mode| EventKind::Modify(ModifyKind::Name(mode));
        if is(libc::IN_MOVED_FROM) {
            let from =
                with_paths(rename(RenameMode::From), paths()).set_tracker(record.cookie as usize);
            self.rename = Some((record.cookie, from.paths.clone()));
            emit(from);
        }
        if is(libc::IN_MOVED_TO) {
            emit(with_paths(rename(RenameMode::To), paths()).set_tracker(record.cookie as usize));
            if self
                .rename
                .as_ref()
                .is_some_and(|(cookie, _)| *cookie == record.cookie)
            {
                let (_, from) = self.rename.take().unwrap();
                // Both carries one source and one destination. The individual
                // events above already reported every alias of each inode.
                if let Some((from, to)) = from.into_iter().next().zip(paths().next()) {
                    emit(
                        with_paths(rename(RenameMode::Both), [from, to])
                            .set_tracker(record.cookie as usize),
                    );
                }
            }
        }
        if is(libc::IN_MOVE_SELF) {
            emit(with_paths(rename(RenameMode::From), paths()));
        }
        let directory = is(libc::IN_ISDIR);
        for (flag, kind) in [
            (
                libc::IN_CREATE,
                EventKind::Create(if directory {
                    CreateKind::Folder
                } else {
                    CreateKind::File
                }),
            ),
            (
                libc::IN_DELETE,
                EventKind::Remove(if directory {
                    RemoveKind::Folder
                } else {
                    RemoveKind::File
                }),
            ),
            (
                libc::IN_MODIFY,
                EventKind::Modify(ModifyKind::Data(DataChange::Any)),
            ),
            (
                libc::IN_ATTRIB,
                EventKind::Modify(ModifyKind::Metadata(MetadataKind::Any)),
            ),
        ] {
            if is(flag) {
                emit(with_paths(kind, paths()));
            }
        }
    }
}

fn with_paths(kind: EventKind, paths: impl IntoIterator<Item = PathBuf>) -> Event {
    let mut event = Event::new(kind);
    event.paths.extend(paths);
    event
}

fn loss() -> Event {
    Event::new(EventKind::Other).set_flag(Flag::Rescan)
}
