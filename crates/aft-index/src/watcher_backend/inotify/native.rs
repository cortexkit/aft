//! One reader for the kernel queues. Projects get independent queues unless
//! the kernel refuses another instance.

use std::collections::BTreeMap;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::thread::{self, JoinHandle};

use notify::{Event, RecursiveMode};
use parking_lot::Mutex;

mod watches;
use watches::Watches;

#[cfg(test)]
mod tests;

pub(super) const READ_BYTES: usize = 4096;
const READY_FDS: usize = 64;
type ReaderSlot = Mutex<Option<Arc<Reader>>>;
static READER: ReaderSlot = parking_lot::const_mutex(None);
type Handler = Box<dyn Fn(notify::Result<Event>) + Send + Sync>;

struct Source {
    fd: OwnedFd,
    watches: Mutex<Watches>,
    projects: Mutex<Arc<BTreeMap<u64, Arc<Project>>>>,
    failed: AtomicBool,
    #[cfg(test)]
    paused: Arc<std::sync::atomic::AtomicBool>,
    #[cfg(test)]
    overflows: Arc<AtomicU64>,
}

struct Project {
    deliver: Handler,
    failure: Box<dyn Fn(notify::Error) + Send + Sync>,
    failed: AtomicBool,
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
    source_id: u64,
    id: u64,
}

impl NativeWatcher {
    pub(super) fn new(
        deliver: impl Fn(notify::Result<Event>) + Send + Sync + 'static,
        failure: impl Fn(notify::Error) + Send + Sync + 'static,
    ) -> notify::Result<Self> {
        Self::new_with_init(&READER, deliver, failure, open_inotify)
    }

    fn new_with_init(
        slot: &'static ReaderSlot,
        deliver: impl Fn(notify::Result<Event>) + Send + Sync + 'static,
        failure: impl Fn(notify::Error) + Send + Sync + 'static,
        init: impl FnOnce() -> io::Result<OwnedFd>,
    ) -> notify::Result<Self> {
        let mut active = slot.lock();
        let fd = match init() {
            Ok(fd) => Some(fd),
            Err(error) if error.raw_os_error() == Some(libc::EMFILE) => None,
            Err(error) => return Err(notify::Error::io(error)),
        };
        let exhausted = || notify::Error::io(io::Error::from_raw_os_error(libc::EMFILE));
        loop {
            if active.is_none() {
                if fd.is_none() {
                    return Err(exhausted());
                }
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
            let project = Arc::new(Project {
                deliver: Box::new(deliver),
                failure: Box::new(failure),
                failed: AtomicBool::new(false),
            });
            let (source_id, source) = if let Some(fd) = fd {
                let source = Arc::new(Source::new(fd, id, project));
                if let Err(error) = reader.add(source.fd.as_raw_fd(), id) {
                    if registry.sources.is_empty() {
                        *active = None;
                        drop(registry);
                        reader.stop();
                    }
                    return Err(error);
                }
                registry.sources.insert(id, Arc::downgrade(&source));
                (id, source)
            } else {
                registry.share(id, project).ok_or_else(exhausted)?
            };
            drop(registry);
            return Ok(Self {
                slot,
                reader,
                source,
                source_id,
                id,
            });
        }
    }

    pub(super) fn watch(&mut self, path: &Path, mode: RecursiveMode) -> notify::Result<()> {
        debug_assert!(matches!(mode, RecursiveMode::NonRecursive));
        self.source
            .watches
            .lock()
            .add(&self.source.fd, self.id, path)
    }

    pub(super) fn unwatch(&mut self, path: &Path) -> notify::Result<()> {
        self.source
            .watches
            .lock()
            .remove(&self.source.fd, self.id, path)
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
        let last_project = {
            let mut projects = self.source.projects.lock();
            Arc::make_mut(&mut projects).remove(&self.id);
            projects.is_empty()
        };
        if last_project {
            registry.sources.remove(&self.source_id);
            self.reader.remove(self.source.fd.as_raw_fd());
        }
        if registry.sources.is_empty() {
            drop(registry);
            if active
                .as_ref()
                .is_some_and(|reader| Arc::ptr_eq(reader, &self.reader))
            {
                *active = None;
            }
            self.reader.stop();
        } else if !last_project {
            // Removing watches can contend with a slow filesystem, so don't
            // hold the reader registry or block other projects from joining.
            drop(registry);
            drop(active);
            self.source
                .watches
                .lock()
                .remove_project(&self.source.fd, self.id);
        }
    }
}

impl Registry {
    fn share(&self, id: u64, project: Arc<Project>) -> Option<(u64, Arc<Source>)> {
        loop {
            let (source_id, source) = self
                .sources
                .iter()
                .filter_map(|(&source_id, source)| Some((source_id, source.upgrade()?)))
                .filter(|(_, source)| !source.failed.load(Ordering::Acquire))
                .min_by_key(|(_, source)| source.projects.lock().len())?;
            {
                let mut projects = source.projects.lock();
                if source.failed.load(Ordering::Acquire) {
                    // The reader can report a failed queue while we select one.
                    continue;
                }
                Arc::make_mut(&mut projects).insert(id, project);
            }
            return Some((source_id, source));
        }
    }
}

impl Reader {
    fn start() -> notify::Result<Arc<Self>> {
        // SAFETY: these calls take only flags and return new descriptors.
        let epoll = owned(unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) })
            .map_err(notify::Error::io)?;
        let stop = owned(unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) })
            .map_err(notify::Error::io)?;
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
            source.fail_io(&error);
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
                            source.fail_io(&error);
                        }
                        Err(_) => {
                            self.remove(source.fd.as_raw_fd());
                            source.fail(|| notify::Error::generic("inotify queue reader panicked"));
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
    fn new(fd: OwnedFd, id: u64, project: Arc<Project>) -> Self {
        Self {
            fd,
            watches: Mutex::default(),
            projects: Mutex::new(Arc::new(BTreeMap::from([(id, project)]))),
            failed: AtomicBool::new(false),
            #[cfg(test)]
            paused: Arc::default(),
            #[cfg(test)]
            overflows: Arc::default(),
        }
    }

    fn fail(&self, error: impl Fn() -> notify::Error) {
        let projects = {
            let projects = self.projects.lock();
            self.failed.store(true, Ordering::Release);
            projects.clone()
        };
        for project in projects.values() {
            project.fail(error());
        }
    }

    fn fail_io(&self, error: &io::Error) {
        self.fail(|| {
            notify::Error::io(error.raw_os_error().map_or_else(
                || io::Error::new(error.kind(), error.to_string()),
                io::Error::from_raw_os_error,
            ))
        });
    }

    fn read_once(&self, bytes: &mut [u8]) -> io::Result<bool> {
        #[cfg(test)]
        if self.paused.load(Ordering::Acquire) {
            return Ok(false);
        }
        let Some(watches) = self.watches.try_lock() else {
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
        self.dispatch(watches, &bytes[..count as usize]);
        Ok(true)
    }

    fn dispatch(&self, mut watches: parking_lot::MutexGuard<'_, Watches>, bytes: &[u8]) {
        let events = watches.decode(bytes);
        if events.is_empty() {
            return;
        }
        let projects = self.projects.lock().clone();
        // Callbacks must not hold up registration on this or another queue.
        drop(watches);
        for (target, event) in events {
            #[cfg(test)]
            if target.is_none() {
                self.overflows.fetch_add(1, Ordering::Relaxed);
            }
            if let Some(target) = target {
                if let Some(project) = projects.get(&target) {
                    project.deliver(event);
                }
            } else {
                for project in projects.values() {
                    project.deliver(event.clone());
                }
            }
        }
    }
}

impl Project {
    fn deliver(&self, event: Event) {
        if !self.failed.load(Ordering::Acquire)
            && std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (self.deliver)(Ok(event))))
                .is_err()
        {
            self.fail(notify::Error::generic("inotify event delivery panicked"));
        }
    }

    fn fail(&self, error: notify::Error) {
        if !self.failed.swap(true, Ordering::AcqRel) {
            // Report independently of the event callback that may have panicked.
            let _ =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (self.failure)(error)));
        }
    }
}

fn open_inotify() -> io::Result<OwnedFd> {
    // SAFETY: inotify_init1 has no pointer arguments and returns a new descriptor.
    owned(unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) })
}

fn owned(fd: RawFd) -> io::Result<OwnedFd> {
    if fd == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call returning this descriptor succeeded and transferred ownership.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}
