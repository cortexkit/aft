//! One reader for independent kernel queues. Each root keeps its own queue so
//! an inotify overflow never invalidates another root's watches.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CString, OsStr};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::thread::{self, JoinHandle};

use notify::event::{
    CreateKind, DataChange, Flag, MetadataKind, ModifyKind, RemoveKind, RenameMode,
};
use notify::{Event, EventKind, RecursiveMode};
use parking_lot::Mutex;

#[cfg(test)]
mod tests;

pub(super) const READ_BYTES: usize = 4096;
const READY_FDS: usize = 64;
type ReaderSlot = Mutex<Option<Arc<Reader>>>;
static READER: ReaderSlot = parking_lot::const_mutex(None);
const MASK: u32 = libc::IN_ATTRIB
    | libc::IN_CREATE
    | libc::IN_DELETE
    | libc::IN_DELETE_SELF
    | libc::IN_MODIFY
    | libc::IN_MOVE_SELF
    | libc::IN_MOVED_FROM
    | libc::IN_MOVED_TO;

type Handler = Box<dyn Fn(notify::Result<Event>) + Send + Sync>;

struct Source {
    fd: OwnedFd,
    watches: Mutex<Watches>,
    deliver: Handler,
    failure: Box<dyn Fn(notify::Error) + Send + Sync>,
    failed: AtomicBool,
    #[cfg(test)]
    paused: Arc<std::sync::atomic::AtomicBool>,
    #[cfg(test)]
    overflows: Arc<AtomicU64>,
}

#[derive(Default)]
struct Watches {
    descriptors: BTreeMap<PathBuf, i32>,
    paths: BTreeMap<i32, BTreeSet<PathBuf>>,
    rename: Option<(u32, Vec<PathBuf>)>,
}

struct Reader {
    epoll: OwnedFd,
    stop: OwnedFd,
    join: Mutex<Option<JoinHandle<()>>>,
    registry: Mutex<Registry>,
    next_id: AtomicU64,
    #[cfg(test)]
    force_wait_error: AtomicBool,
}

#[derive(Default)]
struct Registry {
    sources: BTreeMap<u64, Weak<Source>>,
    ended: bool,
}

pub(super) struct NativeWatcher {
    slot: &'static ReaderSlot,
    reader: Arc<Reader>,
    source: Arc<Source>,
    id: u64,
}

impl NativeWatcher {
    pub(super) fn new(
        deliver: impl Fn(notify::Result<Event>) + Send + Sync + 'static,
        failure: impl Fn(notify::Error) + Send + Sync + 'static,
    ) -> notify::Result<Self> {
        Self::new_in(&READER, deliver, failure)
    }

    fn new_in(
        slot: &'static ReaderSlot,
        deliver: impl Fn(notify::Result<Event>) + Send + Sync + 'static,
        failure: impl Fn(notify::Error) + Send + Sync + 'static,
    ) -> notify::Result<Self> {
        // SAFETY: inotify_init1 has no pointer arguments and returns a new descriptor.
        let fd = owned(unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) })?;
        let source = Arc::new(Source {
            fd,
            watches: Mutex::default(),
            deliver: Box::new(deliver),
            failure: Box::new(failure),
            failed: AtomicBool::new(false),
            #[cfg(test)]
            paused: Arc::default(),
            #[cfg(test)]
            overflows: Arc::default(),
        });
        let mut active = slot.lock();
        loop {
            if active.is_none() {
                *active = Some(Reader::start()?);
            }
            let reader = active.as_ref().unwrap().clone();
            let mut registry = reader.registry.lock();
            // Register under the same lock as the exit notification. A root
            // either joins a live reader or gets an error from its exit.
            if registry.ended {
                *active = None;
                continue;
            }
            let id = reader.next_id.fetch_add(1, Ordering::Relaxed);
            if let Err(error) = reader.add(source.fd.as_raw_fd(), id) {
                if registry.sources.is_empty() {
                    *active = None;
                    drop(registry);
                    reader.stop();
                }
                return Err(error);
            }
            // The epoll event may already be ready, but the reader cannot
            // look up this registration until the registry lock is released.
            registry.sources.insert(id, Arc::downgrade(&source));
            drop(registry);
            return Ok(Self {
                slot,
                reader,
                source,
                id,
            });
        }
    }

    pub(super) fn watch(&mut self, path: &Path, mode: RecursiveMode) -> notify::Result<()> {
        debug_assert!(matches!(mode, RecursiveMode::NonRecursive));
        let name = CString::new(path.as_os_str().as_bytes()).map_err(|error| {
            notify::Error::io(io::Error::new(io::ErrorKind::InvalidInput, error))
                .add_path(path.to_path_buf())
        })?;
        let mut watches = self.source.watches.lock();
        // SAFETY: source keeps the descriptor open, and name is NUL terminated.
        let descriptor =
            unsafe { libc::inotify_add_watch(self.source.fd.as_raw_fd(), name.as_ptr(), MASK) };
        if descriptor == -1 {
            let error = io::Error::last_os_error();
            return Err(if error.raw_os_error() == Some(libc::ENOSPC) {
                notify::Error::new(notify::ErrorKind::MaxFilesWatch)
            } else {
                notify::Error::io(error)
            }
            .add_path(path.to_path_buf()));
        }
        if let Some(old) = watches.descriptors.insert(path.to_path_buf(), descriptor) {
            if old != descriptor {
                detach(self.source.fd.as_raw_fd(), &mut watches, old, path);
            }
        }
        watches
            .paths
            .entry(descriptor)
            .or_default()
            .insert(path.to_path_buf());
        Ok(())
    }

    pub(super) fn unwatch(&mut self, path: &Path) -> notify::Result<()> {
        let mut watches = self.source.watches.lock();
        let Some(descriptor) = watches.descriptors.remove(path) else {
            return Err(notify::Error::watch_not_found().add_path(path.to_path_buf()));
        };
        detach(self.source.fd.as_raw_fd(), &mut watches, descriptor, path);
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn pause_reads(&self) -> (ReadPause, Arc<AtomicU64>) {
        self.source.paused.store(true, Ordering::Release);
        (
            ReadPause(self.source.paused.clone()),
            self.source.overflows.clone(),
        )
    }
}

#[cfg(test)]
pub(super) struct ReadPause(Arc<std::sync::atomic::AtomicBool>);

#[cfg(test)]
impl Drop for ReadPause {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl Drop for NativeWatcher {
    fn drop(&mut self) {
        let mut active = self.slot.lock();
        let mut registry = self.reader.registry.lock();
        registry.sources.remove(&self.id);
        let last = registry.sources.is_empty();
        drop(registry);
        self.reader.remove(self.source.fd.as_raw_fd());
        if last {
            if active
                .as_ref()
                .is_some_and(|reader| Arc::ptr_eq(reader, &self.reader))
            {
                *active = None;
            }
            self.reader.stop();
        }
    }
}

impl Reader {
    fn start() -> notify::Result<Arc<Self>> {
        // SAFETY: these calls take only flags and return new descriptors.
        let epoll = owned(unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) })?;
        let stop = owned(unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) })?;
        let reader = Arc::new(Self {
            epoll,
            stop,
            join: Mutex::default(),
            registry: Mutex::default(),
            next_id: AtomicU64::new(1),
            #[cfg(test)]
            force_wait_error: AtomicBool::new(false),
        });
        reader.add(reader.stop.as_raw_fd(), 0)?;
        let worker = reader.clone();
        let join = thread::Builder::new()
            .name("aft-inotify-read".into())
            .spawn(move || worker.run_and_report())
            .map_err(notify::Error::io)?;
        *reader.join.lock() = Some(join);
        Ok(reader)
    }

    fn add(&self, fd: RawFd, id: u64) -> notify::Result<()> {
        let mut event = libc::epoll_event {
            events: libc::EPOLLIN as u32,
            u64: id,
        };
        // SAFETY: both descriptors and the event pointer are valid for the call.
        if unsafe { libc::epoll_ctl(self.epoll.as_raw_fd(), libc::EPOLL_CTL_ADD, fd, &mut event) }
            == -1
        {
            return Err(notify::Error::io(io::Error::last_os_error()));
        }
        Ok(())
    }

    fn remove(&self, fd: RawFd) {
        // SAFETY: both descriptors are still live; EPOLL_CTL_DEL ignores the pointer.
        unsafe {
            libc::epoll_ctl(
                self.epoll.as_raw_fd(),
                libc::EPOLL_CTL_DEL,
                fd,
                std::ptr::null_mut(),
            );
        }
    }

    fn wake(&self) {
        let value = 1u64.to_ne_bytes();
        loop {
            // SAFETY: the live eventfd expects a write of exactly eight bytes.
            let written =
                unsafe { libc::write(self.stop.as_raw_fd(), value.as_ptr().cast(), value.len()) };
            if written != -1 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                break;
            }
        }
    }

    fn stop(&self) {
        self.wake();
        if let Some(join) = self.join.lock().take() {
            let _ = join.join();
        }
    }

    fn run_and_report(&self) {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.run()))
            .unwrap_or_else(|_| Err(io::Error::other("inotify reader panicked")));
        let mut registry = self.registry.lock();
        registry.ended = true;
        let Err(error) = result else { return };
        let sources = registry
            .sources
            .values()
            .filter_map(Weak::upgrade)
            .collect::<Vec<_>>();
        drop(registry);
        for source in sources {
            let error = error.raw_os_error().map_or_else(
                || io::Error::new(error.kind(), error.to_string()),
                io::Error::from_raw_os_error,
            );
            source.fail(notify::Error::io(error));
        }
    }

    fn run(&self) -> io::Result<()> {
        let mut ready = [libc::epoll_event { events: 0, u64: 0 }; READY_FDS];
        let mut bytes = [0u8; READ_BYTES];
        loop {
            // SAFETY: ready is writable for exactly READY_FDS epoll_event records.
            let count = unsafe {
                libc::epoll_wait(
                    self.epoll.as_raw_fd(),
                    ready.as_mut_ptr(),
                    READY_FDS as i32,
                    -1,
                )
            };
            if count == -1 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            let mut progressed = false;
            for event in &ready[..count as usize] {
                let id = event.u64;
                if id == 0 {
                    #[cfg(test)]
                    if self.force_wait_error.load(Ordering::Acquire) {
                        return Err(io::Error::from_raw_os_error(libc::EIO));
                    }
                    return Ok(());
                }
                let source = self
                    .registry
                    .lock()
                    .sources
                    .get(&id)
                    .and_then(Weak::upgrade);
                if let Some(source) = source {
                    // Level-triggered epoll keeps the remainder ready for the
                    // next round; it rotates through ready descriptors even if
                    // there are more than fit in the returned array.
                    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        source.read_once(&mut bytes)
                    })) {
                        Ok(Ok(read)) => progressed |= read,
                        Ok(Err(error)) => {
                            self.remove(source.fd.as_raw_fd());
                            source.fail(notify::Error::io(error));
                        }
                        Err(_) => {
                            self.remove(source.fd.as_raw_fd());
                            source.fail(notify::Error::generic("inotify event delivery panicked"));
                        }
                    }
                }
            }
            if !progressed {
                // A watch syscall can be resolving a path on a slow volume.
                // Retry a busy descriptor without spinning or holding up peers.
                thread::sleep(std::time::Duration::from_millis(1));
            }
        }
    }
}

impl Source {
    fn fail(&self, error: notify::Error) {
        if !self.failed.swap(true, Ordering::AcqRel) {
            // Report independently of the event callback that may have
            // panicked, and don't let a failure callback stop other roots.
            let _ =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (self.failure)(error)));
        }
    }

    fn read_once(&self, bytes: &mut [u8]) -> io::Result<bool> {
        #[cfg(test)]
        if self.paused.load(Ordering::Acquire) {
            return Ok(false);
        }
        let Some(mut watches) = self.watches.try_lock() else {
            return Ok(false);
        };
        // SAFETY: fd is live, and bytes is writable for the requested length.
        let count =
            unsafe { libc::read(self.fd.as_raw_fd(), bytes.as_mut_ptr().cast(), bytes.len()) };
        if count < 0 {
            let error = io::Error::last_os_error();
            drop(watches);
            if !matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) {
                return Err(error);
            }
            return Ok(false);
        }
        let events = watches.decode(&bytes[..count as usize]);
        drop(watches);
        for event in events {
            #[cfg(test)]
            if event.need_rescan() {
                self.overflows.fetch_add(1, Ordering::Relaxed);
            }
            (self.deliver)(Ok(event));
        }
        Ok(true)
    }
}

impl Watches {
    fn decode(&mut self, mut bytes: &[u8]) -> Vec<Event> {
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
                events.push(loss());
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

    fn translate(&mut self, record: libc::inotify_event, name: &[u8], events: &mut Vec<Event>) {
        let is = |bit| record.mask & bit != 0;
        if is(libc::IN_Q_OVERFLOW) || is(libc::IN_UNMOUNT) {
            self.rename = None;
            events.push(loss());
        }
        let Some(watched) = self.paths.get(&record.wd) else {
            return;
        };
        if is(libc::IN_IGNORED | libc::IN_DELETE_SELF) {
            if is(libc::IN_DELETE_SELF) {
                events.push(with_paths(
                    EventKind::Remove(RemoveKind::Any),
                    watched.iter().cloned(),
                ));
            } else {
                // Explicit removals already erased this descriptor. A watch
                // the kernel dropped on its own must be repaired.
                events.push(loss());
            }
            for path in self.paths.remove(&record.wd).unwrap() {
                self.descriptors.remove(&path);
            }
            return;
        }
        let paths = || {
            watched.iter().map(|path| {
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
            events.push(from);
        }
        if is(libc::IN_MOVED_TO) {
            events.push(
                with_paths(rename(RenameMode::To), paths()).set_tracker(record.cookie as usize),
            );
            if self
                .rename
                .as_ref()
                .is_some_and(|(cookie, _)| *cookie == record.cookie)
            {
                let (_, from) = self.rename.take().unwrap();
                // Both carries one source and one destination. The individual
                // events above already reported every alias of each inode.
                if let Some((from, to)) = from.into_iter().next().zip(paths().next()) {
                    events.push(
                        with_paths(rename(RenameMode::Both), [from, to])
                            .set_tracker(record.cookie as usize),
                    );
                }
            }
        }
        if is(libc::IN_MOVE_SELF) {
            events.push(with_paths(rename(RenameMode::From), paths()));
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
                events.push(with_paths(kind, paths()));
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

fn detach(fd: RawFd, watches: &mut Watches, descriptor: i32, path: &Path) {
    if let Some(paths) = watches.paths.get_mut(&descriptor) {
        paths.remove(path);
        if paths.is_empty() {
            watches.paths.remove(&descriptor);
            // SAFETY: the owner keeps fd open; descriptor is an integer watch ID.
            unsafe {
                libc::inotify_rm_watch(fd, descriptor);
            }
        }
    }
}

fn owned(fd: RawFd) -> notify::Result<OwnedFd> {
    if fd == -1 {
        return Err(notify::Error::io(io::Error::last_os_error()));
    }
    // SAFETY: the call returning this descriptor succeeded and transferred ownership.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}
