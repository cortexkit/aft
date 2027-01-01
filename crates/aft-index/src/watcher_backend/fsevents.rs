use std::ffi::{CStr, OsString};
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use fsevent_sys as fs;
use fsevent_sys::core_foundation as cf;
use notify::event::{
    CreateKind, DataChange, Flag, MetadataKind, ModifyKind, RemoveKind, RenameMode,
};
use notify::{Event, EventKind, RecursiveMode};

use super::mailbox::{self, next_deadline, Message, NativeSender, Wake, NATIVE_BATCH_EVENT_LIMIT};
use crate::watcher_filter::{
    derive_watcher_exclusion_plan, watcher_exclusion_paths, SharedGitignore,
    WATCHER_EXCLUSION_LIMIT,
};

mod marker_directory;
use marker_directory::MarkerDirectory;

const FSEVENTS_LATENCY_SECONDS: f64 = 0.03;
const FLUSH_RETRY_INTERVAL: Duration = Duration::from_millis(10);

#[derive(Clone)]
enum NativeEventSender {
    Events(crate::watcher_filter::RawEventSender),
    Batches(NativeSender),
}

impl NativeEventSender {
    fn send_batch(&self, events: Vec<notify::Result<Event>>) -> Result<bool, ()> {
        if events.is_empty() {
            return Ok(true);
        }
        match self {
            Self::Events(sender) => {
                for event in events {
                    sender.send(event).map_err(|_| ())?;
                }
                Ok(true)
            }
            Self::Batches(sender) => sender.send(events),
        }
    }

    #[cfg(test)]
    fn send(&self, event: notify::Result<Event>) -> Result<(), ()> {
        self.send_batch(vec![event]).map(|_| ())
    }
}

#[cfg(test)]
struct HandoffWriteForTest {
    root: PathBuf,
    path: PathBuf,
    written: bool,
    observed_by_old: Arc<AtomicBool>,
}

#[cfg(test)]
static HANDOFF_WRITE_FOR_TEST: std::sync::Mutex<Option<HandoffWriteForTest>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
fn write_during_stream_handoff_for_test(root: &Path) {
    let hook = {
        let mut guard = HANDOFF_WRITE_FOR_TEST.lock().unwrap();
        guard
            .as_mut()
            .filter(|hook| hook.root == root && !hook.written)
            .map(|hook| {
                hook.written = true;
                (hook.path.clone(), Arc::clone(&hook.observed_by_old))
            })
    };
    if let Some((path, observed_by_old)) = hook {
        std::fs::write(&path, b"handoff-visible-marker").unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        while !observed_by_old.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            observed_by_old.load(Ordering::Acquire),
            "old stream did not observe handoff write"
        );
    }
}

#[doc(hidden)]
pub struct ProjectWatcher {
    shutdown: Arc<AtomicBool>,
    wake: Arc<Wake>,
    join: Option<JoinHandle<()>>,
    #[cfg(test)]
    raw_sender: NativeEventSender,
    #[cfg(test)]
    batch_lstats: Arc<std::sync::Mutex<Vec<(usize, usize)>>>,
}

impl ProjectWatcher {
    pub(crate) fn create(
        root: PathBuf,
        extra_watch_paths: Vec<PathBuf>,
        tx: impl Into<crate::watcher_filter::RawEventSender>,
        matcher: SharedGitignore,
        matcher_generation: Arc<AtomicU64>,
    ) -> notify::Result<Self> {
        let tx = tx.into();
        let root = std::fs::canonicalize(&root).unwrap_or(root);
        tx.set_attachment_root(&root);
        // Same rule as the inotify backend: the exclusion set describes the
        // matcher at this generation, so the generation is captured beside it
        // rather than on the backend thread after spawn.
        let (backend_tx, backend_rx, wake) = mailbox::channel();
        let counters = crate::watcher_backend::counters::watcher_counters_for_root(&root);
        let generation = counters.register_matcher_wake(&matcher_generation, &wake);
        let flush_rx = counters.bash_flush.register_native(&wake);
        let mut planning = crate::watcher_filter::WatcherExclusionRetry::default();
        let outcome = planning
            .attempt(&root, generation, &counters, || {
                derive_watcher_exclusion_plan(&root, &matcher, Some(WATCHER_EXCLUSION_LIMIT))
            })
            .expect("initial exclusion attempt is due");
        let observed_generation = outcome.is_ok().then_some(generation);
        let plan = outcome.unwrap_or_default();
        let exclusions = plan.selected;
        let exclusion_state = crate::watcher_filter::WatcherExclusionPaths::new(&root, &exclusions);
        let exclusion_paths = exclusion_state.paths();
        super::log_exclusions(&root, &exclusions, generation);

        let backend_tx = NativeEventSender::Batches(backend_tx);
        #[cfg(test)]
        let stream_sender_for_test = backend_tx.clone();
        // Capture the journal cursor before starting the first stream. If no
        // callback has run by the time exclusions change, this still precedes
        // every event that might be waiting in the old stream's latency window.
        let last_delivered_id =
            Arc::new(AtomicU64::new(unsafe { fs::FSEventsGetCurrentEventId() }));
        // A marker must be on the recursive stream that observes project writes.
        // Auxiliary streams cannot order it, and `.git` can be excluded by a
        // later plan. If private scratch is unavailable, the root is the only
        // in-project directory guaranteed to stay watched.
        let mut marker_directory = MarkerDirectory::create(&root);
        let mut recursive_paths = vec![root.clone()];
        if let Some(directory) = &marker_directory {
            recursive_paths.push(directory.path().to_path_buf());
        }
        let start = |paths: &[PathBuf]| {
            FsEventsStream::start_project(
                paths,
                &exclusion_paths,
                backend_tx.clone(),
                fs::kFSEventStreamEventIdSinceNow,
                Arc::clone(&last_delivered_id),
            )
        };
        let stream = match start(&recursive_paths) {
            Err(_) if marker_directory.is_some() => {
                recursive_paths.pop();
                marker_directory = None;
                start(&recursive_paths)?
            }
            stream => stream?,
        };
        counters.set_backend_exclusions(
            observed_generation.unwrap_or(0),
            exclusion_paths.clone(),
            watcher_exclusion_paths(&plan.dropped),
        );
        // Auxiliary watches use the same stream owner as the recursive watch:
        // notify restarts its entire stream on each watch() and purges the
        // device journal when stopping it. Neither is needed for these paths.
        let extra_watch_paths = extra_watch_paths
            .into_iter()
            .filter(|path| path.exists())
            .collect::<Vec<_>>();
        let mut external_watcher = DirectoryWatcher {
            stream: None,
            sender: backend_tx.clone(),
            counters: Arc::clone(&counters),
        };
        external_watcher.watch_paths(&extra_watch_paths)?;
        counters.bash_flush.set_marker_directory(
            recursive_paths
                .last()
                .expect("at least the project root")
                .clone(),
        );

        let shutdown = Arc::new(AtomicBool::new(false));
        let thread_shutdown = Arc::clone(&shutdown);
        let native_exit = {
            let shutdown = Arc::clone(&shutdown);
            let wake = Arc::clone(&wake);
            tx.register_native_stop(move || request_stop(&shutdown, &wake))
        };
        #[cfg(test)]
        let batch_lstats = Arc::new(std::sync::Mutex::new(Vec::new()));
        #[cfg(test)]
        let thread_lstats = Arc::clone(&batch_lstats);
        let join = thread::Builder::new()
            .name("aft-fsevents-backend".to_string())
            .spawn(move || {
                let _native_exit = native_exit;
                // Drop the stream before retiring the directory it watches.
                let _marker_directory = marker_directory;
                let mut stream = stream;
                let _external_watcher = external_watcher;
                let mut exclusions = exclusions;
                let mut installed_paths = exclusion_paths;
                let mut exclusion_state = exclusion_state;
                let mut dropped_paths = watcher_exclusion_paths(&plan.dropped);
                let mut observed_generation = observed_generation;
                let mut active_flushes: Vec<super::flush::FlushRequest> = Vec::new();
                let mut next_flush = Instant::now();

                while !thread_shutdown.load(Ordering::Acquire) {
                    for request in flush_rx.try_iter() {
                        #[cfg(test)]
                        if request.marker_id.is_none() && Instant::now() < request.deadline {
                            unsafe {
                                fs::FSEventStreamFlushSync(stream.stream as fs::FSEventStreamRef);
                            }
                            if let Some(flushed) = request.flushed {
                                let _ = flushed.send(());
                            }
                            continue;
                        }
                        active_flushes.push(request);
                    }
                    active_flushes.retain(|request| {
                        Instant::now() < request.deadline
                            && request
                                .marker_id
                                .is_some_and(|id| counters.bash_flush.is_pending(id))
                    });
                    if !active_flushes.is_empty() && Instant::now() >= next_flush {
                        // FlushSync only drains events already in the service pipeline.
                        // Retry while the marker is pending, never treating a flush alone
                        // as proof that the filesystem service delivered earlier writes.
                        unsafe {
                            fs::FSEventStreamFlushSync(stream.stream as fs::FSEventStreamRef);
                        }
                        next_flush = Instant::now() + FLUSH_RETRY_INTERVAL;
                    }
                    let generation = matcher_generation.load(Ordering::Acquire);
                    if let Some(update) = planning.replacement(
                        &root,
                        generation,
                        &counters,
                        &mut exclusion_state,
                        &matcher,
                        || {
                            derive_watcher_exclusion_plan(
                                &root,
                                &matcher,
                                Some(WATCHER_EXCLUSION_LIMIT),
                            )
                        },
                    ) {
                        let replacement_paths = exclusion_state.paths();
                        let replacement_exclusions = match update {
                            crate::watcher_filter::WatcherExclusionUpdate::Planned(plan) => {
                                dropped_paths = watcher_exclusion_paths(&plan.dropped);
                                plan.selected
                            }
                            crate::watcher_filter::WatcherExclusionUpdate::Reduced => exclusions
                                .iter()
                                .filter(|entry| {
                                    replacement_paths.iter().any(|path| path == entry.path())
                                })
                                .cloned()
                                .collect(),
                        };
                        // Starting a replacement with SinceNow can lose file events
                        // delivered between the old stream's last callback and the
                        // new stream's first callback. A new matcher generation alone
                        // does not require a new stream when its backend exclusions
                        // are unchanged.
                        if replacement_paths != installed_paths {
                            if let Err(error) = replace_stream_exclusions(
                                &mut stream,
                                &recursive_paths,
                                &replacement_paths,
                                &last_delivered_id,
                                &tx,
                            ) {
                                tx.send_terminal_error(error);
                                return;
                            }
                        }
                        observed_generation = Some(generation);
                        installed_paths = replacement_paths;
                        counters.set_backend_exclusions(
                            observed_generation.unwrap_or(0),
                            installed_paths.clone(),
                            dropped_paths.clone(),
                        );
                        if replacement_exclusions != exclusions {
                            super::log_exclusions(&root, &replacement_exclusions, generation);
                            exclusions = replacement_exclusions;
                        }
                    }

                    #[cfg(any(test, feature = "test-support"))]
                    super::activity_tests::note_backend_wait(&counters);
                    let deadline = next_deadline(
                        (!active_flushes.is_empty()).then_some(next_flush),
                        planning.retry_deadline(),
                    );
                    match backend_rx.receive(deadline) {
                        Ok(Message::Events(events)) => {
                            // The native callback only translates and hands off a
                            // batch. Filesystem topology probes belong here, once
                            // per distinct covering directory, off its run loop.
                            #[cfg(test)]
                            let probes_before = crate::watcher_filter::EXCLUSION_TEST_LSTATS
                                .with(|calls| calls.get());
                            let changed = !exclusion_state
                                .refresh_events(
                                    events.iter().filter_map(|event| event.as_ref().ok()),
                                )
                                .is_empty();
                            #[cfg(test)]
                            thread_lstats.lock().unwrap().push((
                                events.len(),
                                crate::watcher_filter::EXCLUSION_TEST_LSTATS
                                    .with(|calls| calls.get())
                                    - probes_before,
                            ));
                            if changed {
                                let paths = exclusion_state.paths();
                                if let Err(error) = replace_stream_exclusions(
                                    &mut stream,
                                    &recursive_paths,
                                    &paths,
                                    &last_delivered_id,
                                    &tx,
                                ) {
                                    tx.send_terminal_error(error);
                                    return;
                                }
                                installed_paths = paths;
                                counters.set_backend_exclusions(
                                    observed_generation.unwrap_or(0),
                                    installed_paths.clone(),
                                    dropped_paths.clone(),
                                );
                                // Writes made while a newly local directory had
                                // an external exclusion may not be reported by
                                // the event signaling its directory replacement;
                                // rescan to recover those writes.
                                if tx
                                    .send(Ok(Event::new(EventKind::Other)
                                        .set_flag(Flag::Rescan)
                                        .set_info("rescan: external watcher boundary changed")))
                                    .is_err()
                                {
                                    return;
                                }
                            }
                            for event in events {
                                if tx.send(event).is_err() {
                                    return;
                                }
                            }
                        }
                        Ok(Message::Loss) => {
                            if tx.send(Ok(mailbox::loss_event())).is_err() {
                                return;
                            }
                        }
                        Ok(Message::Wake) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    }
                }
            })
            .map_err(notify::Error::io)?;

        Ok(Self {
            shutdown,
            wake,
            join: Some(join),
            #[cfg(test)]
            raw_sender: stream_sender_for_test,
            #[cfg(test)]
            batch_lstats,
        })
    }
}

fn replace_stream_exclusions(
    stream: &mut FsEventsStream,
    recursive_paths: &[PathBuf],
    paths: &[PathBuf],
    last_delivered_id: &Arc<AtomicU64>,
    tx: &crate::watcher_filter::RawEventSender,
) -> notify::Result<()> {
    let since_when = last_delivered_id.load(Ordering::Acquire);
    #[cfg(test)]
    write_during_stream_handoff_for_test(&recursive_paths[0]);
    let replacement = FsEventsStream::start_project(
        recursive_paths,
        paths,
        stream.sender(),
        if since_when == 0 {
            fs::kFSEventStreamEventIdSinceNow
        } else {
            since_when
        },
        Arc::clone(last_delivered_id),
    )?;
    // Keep the old stream active until its replacement starts, then replay
    // from its last delivered cursor to cover events buffered during handoff.
    *stream = replacement;
    if since_when == 0 {
        let _ = tx.send(Ok(Event::new(EventKind::Other)
            .set_flag(Flag::Rescan)
            .set_info("rescan: missing event cursor")));
    }
    Ok(())
}

fn request_stop(shutdown: &AtomicBool, wake: &Wake) {
    if !shutdown.swap(true, Ordering::AcqRel) {
        wake.signal();
    }
}

impl Drop for ProjectWatcher {
    fn drop(&mut self) {
        request_stop(&self.shutdown, &self.wake);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

/// One native stream owns a batch of non-recursive attachments. A nonempty
/// `watch_paths` call replaces the entire batch atomically; `watch` replaces it
/// with a single attachment, and `unwatch` stops the whole stream regardless of
/// its path argument. Incremental multi-path watch/unwatch is not supported.
/// FSEvents itself is recursive; the callback admits only each attachment and
/// its immediate children.
#[doc(hidden)]
pub struct DirectoryWatcher {
    stream: Option<FsEventsStream>,
    sender: NativeEventSender,
    counters: Arc<crate::watcher_backend::counters::WatcherCounters>,
}

impl DirectoryWatcher {
    #[doc(hidden)]
    pub fn new(
        sender: impl Into<crate::watcher_filter::RawEventSender>,
        counters: Arc<crate::watcher_backend::counters::WatcherCounters>,
    ) -> Self {
        Self {
            stream: None,
            sender: NativeEventSender::Events(sender.into()),
            counters,
        }
    }

    fn watch_paths(&mut self, paths: &[PathBuf]) -> notify::Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        let paths = paths
            .iter()
            .map(std::fs::canonicalize)
            .collect::<Result<Vec<_>, _>>()
            .map_err(notify::Error::io)?;
        self.stream = Some(FsEventsStream::start_paths(
            &paths,
            &[],
            self.sender.clone(),
            fs::kFSEventStreamEventIdSinceNow,
            Arc::new(AtomicU64::new(unsafe { fs::FSEventsGetCurrentEventId() })),
            WatchScope::Nonrecursive(paths.clone()),
            Arc::clone(&self.counters),
        )?);
        Ok(())
    }

    #[doc(hidden)]
    pub fn watch(&mut self, path: &Path, mode: RecursiveMode) -> notify::Result<()> {
        debug_assert_eq!(mode, RecursiveMode::NonRecursive);
        self.watch_paths(&[path.to_path_buf()])
    }

    #[doc(hidden)]
    pub fn unwatch(&mut self, _path: &Path) -> notify::Result<()> {
        self.stream.take();
        Ok(())
    }
}

struct FsEventsStream {
    stream: usize,
    queue: usize,
    sender: NativeEventSender,
    #[cfg(test)]
    context_release_calls: Arc<AtomicU64>,
}

/// All streams deliver on one serial queue. Only native event translation runs
/// here; topology probes, exclusion replanning and per-root backpressure remain
/// on their existing workers. The queue lives for the process, not for a root.
fn delivery_queue() -> notify::Result<usize> {
    static QUEUE: OnceLock<usize> = OnceLock::new();
    let queue = *QUEUE.get_or_init(|| unsafe {
        dispatch_queue_create(c"aft-fsevents-delivery".as_ptr(), ptr::null()) as usize
    });
    if queue == 0 {
        Err(notify::Error::generic(
            "failed to create FSEvents delivery queue",
        ))
    } else {
        Ok(queue)
    }
}

struct StreamAction {
    stream: usize,
    start: bool,
    started: bool,
}

extern "C" fn act_on_stream(context: *mut libc::c_void) {
    unsafe {
        let action = &mut *context.cast::<StreamAction>();
        let stream = action.stream as fs::FSEventStreamRef;
        if action.start {
            action.started = fs::FSEventStreamStart(stream) != 0;
        } else {
            fs::FSEventStreamStop(stream);
            fs::FSEventStreamInvalidate(stream);
            fs::FSEventStreamRelease(stream);
        }
    }
}

fn stream_action(queue: usize, stream: usize, start: bool) -> bool {
    let mut action = StreamAction {
        stream,
        start,
        started: false,
    };
    // Serialize lifecycle changes with native delivery. Invalidation stops
    // callbacks, but FSEvents may retain the stream until queued work drains,
    // releasing its context after this synchronous call returns. Stream owners
    // are backend/config workers, never native callbacks.
    unsafe {
        dispatch_sync_f(
            queue as *mut _,
            (&mut action as *mut StreamAction).cast(),
            act_on_stream,
        );
    }
    action.started
}

impl FsEventsStream {
    #[cfg(test)]
    fn start(
        root: &Path,
        exclusions: &[PathBuf],
        sender: impl Into<crate::watcher_filter::RawEventSender>,
        since_when: fs::FSEventStreamEventId,
        last_delivered_id: Arc<AtomicU64>,
    ) -> notify::Result<Self> {
        Self::start_project(
            &[root.to_path_buf()],
            exclusions,
            NativeEventSender::Events(sender.into()),
            since_when,
            last_delivered_id,
        )
    }

    fn start_project(
        paths: &[PathBuf],
        exclusions: &[PathBuf],
        sender: NativeEventSender,
        since_when: fs::FSEventStreamEventId,
        last_delivered_id: Arc<AtomicU64>,
    ) -> notify::Result<Self> {
        let root = &paths[0];
        Self::start_paths(
            paths,
            exclusions,
            sender,
            since_when,
            last_delivered_id,
            WatchScope::Project {
                root: root.clone(),
                markers: paths.get(1).cloned(),
            },
            crate::watcher_backend::counters::watcher_counters_for_root(root),
        )
    }

    fn start_paths(
        paths: &[PathBuf],
        exclusions: &[PathBuf],
        sender: NativeEventSender,
        since_when: fs::FSEventStreamEventId,
        last_delivered_id: Arc<AtomicU64>,
        scope: WatchScope,
        counters: Arc<crate::watcher_backend::counters::WatcherCounters>,
    ) -> notify::Result<Self> {
        let watched_paths = create_cf_path_array(paths)?;
        #[cfg(test)]
        let context_release_calls = Arc::new(AtomicU64::new(0));
        let context_info = Box::into_raw(Box::new(CallbackContext {
            sender: sender.clone(),
            #[cfg(test)]
            release_calls: Arc::clone(&context_release_calls),
            last_delivered_id,
            scope,
            #[cfg(test)]
            replay_stream: since_when != fs::kFSEventStreamEventIdSinceNow,
        }));
        let context = fs::FSEventStreamContext {
            version: 0,
            info: context_info.cast(),
            retain: None,
            release: Some(release_context),
            copy_description: None,
        };
        let stream = unsafe {
            fs::FSEventStreamCreate(
                cf::kCFAllocatorDefault,
                callback,
                &context,
                watched_paths,
                since_when,
                FSEVENTS_LATENCY_SECONDS,
                fs::kFSEventStreamCreateFlagFileEvents,
            )
        };
        unsafe {
            cf::CFRelease(watched_paths);
        }
        if stream.is_null() {
            unsafe {
                drop(Box::from_raw(context_info));
            }
            return Err(notify::Error::generic("FSEventStreamCreate returned null"));
        }
        // Count successful native allocations, not matcher publications or
        // rescans. Auxiliary and config streams are attributed to their root too.
        counters.note_fsevents_stream_creation();

        let exclusions_set = if exclusions.is_empty() {
            true
        } else {
            let exclusion_paths = match create_cf_path_array(exclusions) {
                Ok(paths) => paths,
                Err(error) => {
                    unsafe {
                        fs::FSEventStreamInvalidate(stream);
                        fs::FSEventStreamRelease(stream);
                    }
                    return Err(error);
                }
            };
            let accepted =
                unsafe { fs::FSEventStreamSetExclusionPaths(stream, exclusion_paths) != 0 };
            unsafe {
                cf::CFRelease(exclusion_paths);
            }
            accepted
        };

        if !exclusions_set {
            unsafe {
                fs::FSEventStreamInvalidate(stream);
                fs::FSEventStreamRelease(stream);
            }
            return Err(notify::Error::generic(
                "FSEventStreamSetExclusionPaths rejected the exclusion list",
            ));
        }

        let queue = match delivery_queue() {
            Ok(queue) => queue,
            Err(error) => {
                unsafe {
                    fs::FSEventStreamInvalidate(stream);
                    fs::FSEventStreamRelease(stream);
                }
                return Err(error);
            }
        };
        unsafe {
            FSEventStreamSetDispatchQueue(stream, queue as *mut _);
        }
        let stream_address = stream as usize;
        if !stream_action(queue, stream_address, true) {
            stream_action(queue, stream_address, false);
            return Err(notify::Error::generic("FSEventStreamStart failed"));
        }

        Ok(Self {
            stream: stream_address,
            queue,
            sender,
            #[cfg(test)]
            context_release_calls,
        })
    }

    fn sender(&self) -> NativeEventSender {
        self.sender.clone()
    }
}

impl Drop for FsEventsStream {
    fn drop(&mut self) {
        stream_action(self.queue, self.stream, false);
    }
}

enum WatchScope {
    Project {
        root: PathBuf,
        markers: Option<PathBuf>,
    },
    Nonrecursive(Vec<PathBuf>),
}

impl WatchScope {
    fn contains(&self, path: &Path) -> bool {
        match self {
            Self::Project { root, markers } => {
                path.starts_with(root)
                    || (markers
                        .as_deref()
                        .is_some_and(|dir| path.parent() == Some(dir))
                        && crate::watcher_markers::is_marker_path(path))
            }
            Self::Nonrecursive(roots) => roots
                .iter()
                .any(|root| path == root || path.parent() == Some(root.as_path())),
        }
    }
}

struct CallbackContext {
    sender: NativeEventSender,
    #[cfg(test)]
    release_calls: Arc<AtomicU64>,
    last_delivered_id: Arc<AtomicU64>,
    scope: WatchScope,
    #[cfg(test)]
    replay_stream: bool,
}

extern "C" fn release_context(info: *const libc::c_void) {
    unsafe {
        let context = Box::from_raw(info as *mut CallbackContext);
        #[cfg(test)]
        context.release_calls.fetch_add(1, Ordering::SeqCst);
        drop(context);
    }
}

extern "C" fn callback(
    _stream: fs::FSEventStreamRef,
    info: *mut libc::c_void,
    event_count: usize,
    event_paths: *mut libc::c_void,
    event_flags: *const fs::FSEventStreamEventFlags,
    event_ids: *const fs::FSEventStreamEventId,
) {
    unsafe {
        let context = &*(info as *const CallbackContext);
        let paths = event_paths as *const *const libc::c_char;
        let mut events = Vec::new();
        let mut wrapped = false;
        let mut delivered_id = 0;
        let handoff = |events, wrapped| match context.sender.send_batch(events) {
            Ok(true) => true,
            Ok(false) if wrapped => {
                context.last_delivered_id.store(0, Ordering::Release);
                false
            }
            _ => false,
        };
        for index in 0..event_count {
            let bytes = CStr::from_ptr(*paths.add(index)).to_bytes().to_vec();
            let path = PathBuf::from(OsString::from_vec(bytes));
            #[cfg(test)]
            if !context.replay_stream {
                // The handoff test withholds this file from the old stream so
                // only journal replay by the replacement can deliver it.
                let guard = HANDOFF_WRITE_FOR_TEST.lock().unwrap();
                if let Some(hook) = guard
                    .as_ref()
                    .filter(|hook| hook.path == path && hook.written)
                {
                    hook.observed_by_old.store(true, Ordering::Release);
                    continue;
                }
            }
            let flags = *event_flags.add(index);
            if has_flag(flags, fs::kFSEventStreamEventFlagEventIdsWrapped) {
                wrapped = true;
                delivered_id = 0;
            } else if !has_flag(flags, fs::kFSEventStreamEventFlagHistoryDone) {
                delivered_id = delivered_id.max(*event_ids.add(index));
            }
            let in_scope = context.scope.contains(&path);
            for event in translate_event(flags, &path) {
                // FSEvents can report a stream-wide loss on an out-of-scope
                // path. Preserve the rescan even when dropping its file event.
                if !in_scope && !event.need_rescan() {
                    continue;
                }
                events.push(Ok(event));
                // Bound the translated events before enqueueing, and stop
                // translating the native batch as soon as the queue is full.
                if events.len() == NATIVE_BATCH_EVENT_LIMIT
                    && !handoff(std::mem::take(&mut events), wrapped)
                {
                    return;
                }
            }
        }
        if !handoff(events, wrapped) {
            return;
        }
        // Publish the replay cursor only after handing off the entire batch.
        if wrapped {
            context.last_delivered_id.store(0, Ordering::Release);
        }
        context
            .last_delivered_id
            .fetch_max(delivered_id, Ordering::Release);
    }
}

fn translate_event(flags: fs::FSEventStreamEventFlags, path: &Path) -> Vec<Event> {
    if has_flag(flags, fs::kFSEventStreamEventFlagEventIdsWrapped) {
        return vec![Event::new(EventKind::Other)
            .set_flag(Flag::Rescan)
            .set_info("rescan: event IDs wrapped")];
    }
    if has_flag(flags, fs::kFSEventStreamEventFlagHistoryDone) {
        return Vec::new();
    }

    let mut events = Vec::new();
    if has_flag(flags, fs::kFSEventStreamEventFlagMustScanSubDirs)
        || has_flag(flags, fs::kFSEventStreamEventFlagUserDropped)
        || has_flag(flags, fs::kFSEventStreamEventFlagKernelDropped)
    {
        let event = Event::new(EventKind::Other).set_flag(Flag::Rescan);
        events.push(if has_flag(flags, fs::kFSEventStreamEventFlagUserDropped) {
            event.set_info("rescan: user dropped")
        } else if has_flag(flags, fs::kFSEventStreamEventFlagKernelDropped) {
            event.set_info("rescan: kernel dropped")
        } else {
            event
        });
    }
    if has_flag(flags, fs::kFSEventStreamEventFlagRootChanged) {
        events.push(
            Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::From)))
                .set_info("root changed"),
        );
    }
    if has_flag(flags, fs::kFSEventStreamEventFlagMount) {
        events.push(Event::new(EventKind::Create(CreateKind::Other)).set_info("mount"));
    }
    if has_flag(flags, fs::kFSEventStreamEventFlagUnmount) {
        events.push(Event::new(EventKind::Remove(RemoveKind::Other)).set_info("unmount"));
    }
    if has_flag(flags, fs::kFSEventStreamEventFlagItemIsDir)
        && (has_flag(flags, fs::kFSEventStreamEventFlagItemCreated)
            || has_flag(flags, fs::kFSEventStreamEventFlagItemRenamed))
        && !crate::watcher_markers::is_marker_path(path)
    {
        // A populated directory can arrive without child notifications. One
        // arrival marker discovers its files; redundant data flags must not
        // also send the directory itself through per-file invalidation.
        // When one notification says that a folder was removed and created, the
        // folder there now is not the one seen before. Say so as for a rename,
        // because no other event reports the removal.
        let kind = if has_flag(flags, fs::kFSEventStreamEventFlagItemRenamed)
            || has_flag(flags, fs::kFSEventStreamEventFlagItemRemoved)
        {
            EventKind::Modify(ModifyKind::Name(RenameMode::Any))
        } else {
            EventKind::Create(CreateKind::Folder)
        };
        events.push(Event::new(kind).set_info(crate::watcher_filter::DIRECTORY_ARRIVAL_INFO));
        return events
            .into_iter()
            .map(|event| event.add_path(path.to_path_buf()))
            .collect();
    }
    if has_flag(flags, fs::kFSEventStreamEventFlagItemCreated) {
        events.push(Event::new(EventKind::Create(item_create_kind(flags))));
    }
    if has_flag(flags, fs::kFSEventStreamEventFlagItemRemoved) {
        events.push(Event::new(EventKind::Remove(item_remove_kind(flags))));
    }
    if has_flag(flags, fs::kFSEventStreamEventFlagItemRenamed) {
        events.push(Event::new(EventKind::Modify(ModifyKind::Name(
            RenameMode::Any,
        ))));
    }
    if has_flag(flags, fs::kFSEventStreamEventFlagItemInodeMetaMod) {
        events.push(Event::new(EventKind::Modify(ModifyKind::Metadata(
            MetadataKind::Any,
        ))));
    }
    if has_flag(flags, fs::kFSEventStreamEventFlagItemFinderInfoMod) {
        events.push(
            Event::new(EventKind::Modify(ModifyKind::Metadata(MetadataKind::Other)))
                .set_info("meta: finder info"),
        );
    }
    if has_flag(flags, fs::kFSEventStreamEventFlagItemChangeOwner) {
        events.push(Event::new(EventKind::Modify(ModifyKind::Metadata(
            MetadataKind::Ownership,
        ))));
    }
    if has_flag(flags, fs::kFSEventStreamEventFlagItemXattrMod) {
        events.push(Event::new(EventKind::Modify(ModifyKind::Metadata(
            MetadataKind::Extended,
        ))));
    }
    if has_flag(flags, fs::kFSEventStreamEventFlagItemModified) {
        events.push(Event::new(EventKind::Modify(ModifyKind::Data(
            DataChange::Content,
        ))));
    }
    if events.is_empty() {
        events.push(Event::new(EventKind::Any));
    }

    events
        .into_iter()
        .map(|event| event.add_path(path.to_path_buf()))
        .collect()
}

fn item_create_kind(flags: fs::FSEventStreamEventFlags) -> CreateKind {
    if has_flag(flags, fs::kFSEventStreamEventFlagItemIsDir) {
        CreateKind::Folder
    } else if has_flag(flags, fs::kFSEventStreamEventFlagItemIsFile) {
        CreateKind::File
    } else {
        CreateKind::Any
    }
}

fn item_remove_kind(flags: fs::FSEventStreamEventFlags) -> RemoveKind {
    if has_flag(flags, fs::kFSEventStreamEventFlagItemIsDir) {
        RemoveKind::Folder
    } else if has_flag(flags, fs::kFSEventStreamEventFlagItemIsFile) {
        RemoveKind::File
    } else {
        RemoveKind::Any
    }
}

fn has_flag(flags: fs::FSEventStreamEventFlags, flag: fs::FSEventStreamEventFlags) -> bool {
    flags & flag != 0
}

fn create_cf_path_array(paths: &[PathBuf]) -> notify::Result<cf::CFMutableArrayRef> {
    let array =
        unsafe { cf::CFArrayCreateMutable(cf::kCFAllocatorDefault, 0, &cf::kCFTypeArrayCallBacks) };
    if array.is_null() {
        return Err(notify::Error::generic("CFArrayCreateMutable returned null"));
    }

    for path in paths {
        let Some(path) = path.to_str() else {
            unsafe {
                cf::CFRelease(array);
            }
            return Err(notify::Error::generic("FSEvents paths must be valid UTF-8"));
        };
        let mut error = ptr::null_mut();
        let value = unsafe { cf::str_path_to_cfstring_ref(path, &mut error) };
        if value.is_null() {
            unsafe {
                if !error.is_null() {
                    cf::CFRelease(error.cast());
                }
                cf::CFRelease(array);
            }
            return Err(notify::Error::generic("failed to create FSEvents path"));
        }
        unsafe {
            cf::CFArrayAppendValue(array, value);
            cf::CFRelease(value);
        }
    }
    Ok(array)
}

extern "C" {
    fn FSEventStreamSetDispatchQueue(stream: fs::FSEventStreamRef, queue: *mut libc::c_void);
    fn dispatch_queue_create(
        label: *const libc::c_char,
        attr: *const libc::c_void,
    ) -> *mut libc::c_void;
    fn dispatch_sync_f(
        queue: *mut libc::c_void,
        context: *mut libc::c_void,
        work: extern "C" fn(*mut libc::c_void),
    );
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::process::Command;
    use std::sync::RwLock;
    use std::time::{Duration, Instant};

    use ignore::gitignore::GitignoreBuilder;

    use super::*;
    use crate::watcher_filter::{
        derive_excluded_subtrees, derive_watcher_exclusion_plan, filter_watcher_raw_paths_for_test,
        run_watcher_thread, watcher_dispatch_channel, WatcherDispatchEvent, WatcherFilterConfig,
    };

    fn run_git(directory: &Path, args: &[&str]) {
        assert!(
            Command::new("git")
                .current_dir(directory)
                .args(args)
                .status()
                .expect("run git")
                .success(),
            "git {args:?} failed in {}",
            directory.display()
        );
    }

    /// A real linked worktree shaped like a TypeScript monorepo: `.git` is a
    /// file, the only heavy ignored directory is `packages/plugin/node_modules`,
    /// and the ignore file lists eight boundaries that exist ahead of it. The
    /// root names a Rust repository would spend slots on (`target`, `build`,
    /// `.cache`, `coverage`) never exist here.
    fn specimen_typescript_worktree() -> (tempfile::TempDir, PathBuf) {
        let container = tempfile::tempdir().unwrap();
        let main = container.path().join("main");
        std::fs::create_dir(&main).unwrap();
        run_git(&main, &["init"]);
        std::fs::write(main.join("package.json"), "{}\n").unwrap();
        let contested = (0..8)
            .map(|index| format!("logs-{index}/\n"))
            .collect::<String>();
        std::fs::write(
            main.join(".gitignore"),
            format!(
                "{contested}node_modules\ndist\npackages/plugin/dist\npackages/pi-plugin/dist\n"
            ),
        )
        .unwrap();
        run_git(&main, &["add", "."]);
        run_git(
            &main,
            &[
                "-c",
                "user.name=AFT Test",
                "-c",
                "user.email=aft@example.invalid",
                "commit",
                "-m",
                "fixture",
            ],
        );
        let worktree = container.path().join("pool");
        run_git(
            &main,
            &[
                "worktree",
                "add",
                "-b",
                "watcher-specimen",
                worktree.to_str().unwrap(),
            ],
        );

        for index in 0..8 {
            std::fs::create_dir(worktree.join(format!("logs-{index}"))).unwrap();
        }
        for existing in [
            "packages/plugin/node_modules",
            "packages/plugin/src",
            "packages/plugin/dist",
            "packages/pi-plugin/dist",
        ] {
            std::fs::create_dir_all(worktree.join(existing)).unwrap();
        }
        assert!(worktree.join(".git").is_file(), "a linked worktree");
        for absent in ["target", "build", "dist", ".cache", "coverage"] {
            assert!(!worktree.join(absent).exists());
        }
        let worktree = std::fs::canonicalize(worktree).unwrap();
        (container, worktree)
    }

    #[test]
    fn marker_folder_keeps_git_status_silent_and_orders_project_edits() {
        use crate::watcher_backend::{cookie, counters::watcher_counters_for_root};

        let (container, linked) = specimen_typescript_worktree();
        let main = container.path().join("main").canonicalize().unwrap();
        assert!(main.join(".git").is_dir());
        assert!(linked.join(".git").is_file());
        for root in [&main, &linked] {
            let counters = watcher_counters_for_root(root);
            let (tx, rx) = mpsc::channel();
            let watcher = ProjectWatcher::create(
                root.clone(),
                vec![],
                tx,
                Arc::new(RwLock::new(None)),
                Arc::new(AtomicU64::new(0)),
            )
            .unwrap();
            if root == &main {
                assert!(counters
                    .backend_exclusions()
                    .paths
                    .contains(&root.join(".git")));
            }
            assert_eq!(counters.snapshot().fsevents_stream_creations_total, 1);
            let markers = cookie::folder(&counters, root);
            assert!(
                !markers.starts_with(root),
                "markers must stay out of Git's scan"
            );

            for check_git in [true, false] {
                let cookie = cookie::new_path(&counters, root);
                let edit = root.join("previous-edit.txt");
                if !check_git {
                    // The marker path is watched, but its non-marker children,
                    // descendants, and siblings must not feed the project.
                    std::fs::write(markers.join("not-a-marker"), "out of scope").unwrap();
                    std::fs::create_dir(markers.join("nested")).unwrap();
                    std::fs::create_dir(markers.join("nested/.aft-cookie-1-decoy")).unwrap();
                    std::fs::write(container.path().join("outside.txt"), "out of scope").unwrap();
                    std::fs::write(&edit, "prior edit").unwrap();
                }
                std::fs::create_dir(&cookie).unwrap();
                let control = counters.bash_flush.clone();
                let deadline = Instant::now() + Duration::from_secs(20);
                thread::scope(|scope| {
                    let flush = scope.spawn(|| control.wait(root, deadline));
                    let mut saw_edit = false;
                    let mut saw_cookie = false;
                    let mut flush_event = None;
                    while !saw_cookie || flush_event.is_none() {
                        let event = rx
                            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                            .unwrap_or_else(|error| panic!("missing marker for {root:?}: {error}"))
                            .unwrap();
                        for path in &event.paths {
                            assert!(
                                path.starts_with(root)
                                    || (path.parent() == Some(markers.as_path())
                                        && crate::watcher_markers::is_marker_path(path)),
                                "out-of-scope change: {event:?}"
                            );
                            saw_edit |= *path == edit;
                            if *path == cookie {
                                assert!(check_git || saw_edit, "cookie came before the edit");
                                saw_cookie |= matches!(event.kind, EventKind::Create(_));
                            }
                            if crate::watcher_markers::is_flush_marker_path(path) && path.is_dir() {
                                assert!(check_git || saw_edit, "flush came before the edit");
                                assert_eq!(path.parent(), Some(markers.as_path()));
                                flush_event = Some(event.clone());
                            }
                        }
                    }
                    if check_git {
                        // Neither marker is allowed to disappear before Git runs.
                        assert!(cookie.is_dir());
                        let status = Command::new("git")
                            .current_dir(root)
                            .args(["status", "--porcelain", "--untracked-files=all"])
                            .output()
                            .unwrap();
                        assert!(status.status.success(), "{status:?}");
                        assert!(
                            status.stdout.is_empty() && status.stderr.is_empty(),
                            "{status:?}"
                        );
                    }
                    std::fs::remove_dir(&cookie).unwrap();
                    assert!(control.observe(&flush_event.unwrap()));
                    assert!(flush.join().unwrap(), "flush was not acknowledged");
                });
            }
            std::fs::remove_file(markers.join("not-a-marker")).unwrap();
            std::fs::remove_dir(markers.join("nested/.aft-cookie-1-decoy")).unwrap();
            std::fs::remove_dir(markers.join("nested")).unwrap();
            // A cookie still in flight must not keep the private directory alive.
            std::fs::create_dir(cookie::new_path(&counters, root)).unwrap();
            drop(watcher);
            assert!(!markers.exists(), "watcher leaked its marker directory");
        }
    }

    fn count_events_under(
        rx: &mpsc::Receiver<notify::Result<Event>>,
        prefix: &Path,
    ) -> notify::Result<usize> {
        let mut count = 0;
        for event in rx.try_iter() {
            let event = event?;
            if event.paths.iter().any(|path| path.starts_with(prefix)) {
                count += 1;
            }
        }
        Ok(count)
    }

    fn wait_for_raw_path(rx: &mpsc::Receiver<notify::Result<Event>>, path: &Path) {
        // The native callback shares a serial queue with other streams, so it
        // can take longer to receive an event than the configured FSEvents latency.
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let event = rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|_| panic!("never reported: {}", path.display()))
                .expect("backend should remain available");
            if event.paths.iter().any(|reported| reported == path) {
                return;
            }
        }
    }

    fn wait_for_context_release(rx: &mpsc::Receiver<notify::Result<Event>>, releases: &AtomicU64) {
        let start = Instant::now();
        let deadline = start + Duration::from_secs(5);
        loop {
            assert!(
                Instant::now() < deadline,
                "stream sender retained after five seconds; release_context calls={}",
                releases.load(Ordering::SeqCst)
            );
            match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(_) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => panic!(
                    "stream sender retained after five seconds; release_context calls={}",
                    releases.load(Ordering::SeqCst)
                ),
            }
        }
        assert_eq!(
            releases.load(Ordering::SeqCst),
            1,
            "release_context must run exactly once per stream"
        );
        eprintln!(
            "stream disconnected after {:?}; release_context calls=1",
            start.elapsed()
        );
    }

    fn prove_context_release_after_drop(deliver_events: bool) {
        let root = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(root.path()).unwrap();
        let (tx, rx) = mpsc::channel();
        let stream = FsEventsStream::start(
            &root,
            &[],
            tx,
            fs::kFSEventStreamEventIdSinceNow,
            Arc::new(AtomicU64::new(0)),
        )
        .unwrap();
        let releases = Arc::clone(&stream.context_release_calls);
        if deliver_events {
            let path = root.join("before-drop.rs");
            std::fs::write(&path, b"pub fn before() {}\n").unwrap();
            wait_for_raw_path(&rx, &path);
        } else {
            assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
        }
        assert_eq!(releases.load(Ordering::SeqCst), 0);
        drop(stream);
        eprintln!(
            "after drop: delivered_events={deliver_events}, release_context calls={}, channel={:?}",
            releases.load(Ordering::SeqCst),
            rx.try_recv()
        );
        wait_for_context_release(&rx, &releases);
    }

    #[test]
    fn stream_context_released_once_after_eventful_drop() {
        prove_context_release_after_drop(true);
    }

    #[test]
    fn stream_context_released_once_after_eventless_drop() {
        prove_context_release_after_drop(false);
    }

    #[test]
    fn streams_share_delivery_queue_and_drop_independently() {
        let roots = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        let mut streams = Vec::new();
        let mut receivers = Vec::new();
        let mut paths = Vec::new();
        let mut releases = Vec::new();
        for root in &roots {
            let root = std::fs::canonicalize(root.path()).unwrap();
            let (tx, rx) = mpsc::channel();
            let stream = FsEventsStream::start(
                &root,
                &[],
                tx,
                fs::kFSEventStreamEventIdSinceNow,
                Arc::new(AtomicU64::new(0)),
            )
            .unwrap();
            assert_eq!(stream.queue, delivery_queue().unwrap());
            releases.push(Arc::clone(&stream.context_release_calls));
            paths.push(root.join("before-drop.rs"));
            streams.push(stream);
            receivers.push(rx);
        }
        for (path, rx) in paths.iter().zip(&receivers) {
            std::fs::write(path, b"pub fn before() {}\n").unwrap();
            wait_for_raw_path(rx, path);
        }
        drop(streams.remove(0));
        // FSEvents can retain a stream until queued work drains, so its context
        // may be released after Drop returns. Bound that deferred release and
        // verify that context release runs exactly once and drops its sender.
        wait_for_context_release(&receivers[0], &releases[0]);
        let survivor = paths[1].with_file_name("after-drop.rs");
        std::fs::write(&survivor, b"pub fn after() {}\n").unwrap();
        wait_for_raw_path(&receivers[1], &survivor);
        drop(streams);
        wait_for_context_release(&receivers[1], &releases[1]);
    }

    fn symlink_replacement_fixture(
        starts_as_directory: bool,
    ) -> (
        tempfile::TempDir,
        tempfile::TempDir,
        PathBuf,
        ProjectWatcher,
        mpsc::Receiver<notify::Result<Event>>,
    ) {
        let temp = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let foo = root.join("foo");
        if starts_as_directory {
            std::fs::create_dir(&foo).unwrap();
        } else {
            std::os::unix::fs::symlink(external.path(), &foo).unwrap();
        }
        let (tx, rx) = mpsc::channel();
        let watcher = ProjectWatcher::create(
            root.clone(),
            Vec::new(),
            tx,
            Arc::new(RwLock::new(None)),
            Arc::new(AtomicU64::new(1)),
        )
        .unwrap();
        let marker = root.join("ready.rs");
        std::fs::write(&marker, "ready\n").unwrap();
        wait_for_raw_path(&rx, &marker);
        (temp, external, root, watcher, rx)
    }

    #[test]
    #[ignore = "requires a live macOS FSEvents service"]
    fn fsevents_symlink_replaced_by_source_directory_reports_later_edits() {
        let (_temp, _external, root, _watcher, rx) = symlink_replacement_fixture(false);
        let foo = root.join("foo");
        std::fs::remove_file(&foo).unwrap();
        std::fs::create_dir(&foo).unwrap();
        let source = foo.join("source.rs");
        std::fs::write(&source, "pub fn before() {}\n").unwrap();
        wait_for_raw_path(&rx, &foo);
        assert!(
            !crate::watcher_backend::counters::watcher_counters_for_root(&root)
                .backend_exclusions()
                .paths
                .contains(&foo)
        );
        // Drain creation events and journal replay before writing again. A
        // queued event for the first write must not satisfy the assertion
        // that the second write is reported.
        while let Ok(event) = rx.recv_timeout(Duration::from_millis(200)) {
            event.expect("backend should remain available");
        }
        std::fs::write(&source, "pub fn after() {}\n").unwrap();
        wait_for_raw_path(&rx, &source);
    }

    #[test]
    #[ignore = "requires a live macOS FSEvents service"]
    fn fsevents_symlink_replaced_by_symlink_stays_excluded() {
        let (_temp, _first, root, _watcher, rx) = symlink_replacement_fixture(false);
        let second = tempfile::tempdir().unwrap();
        let foo = root.join("foo");
        std::fs::remove_file(&foo).unwrap();
        std::os::unix::fs::symlink(second.path(), &foo).unwrap();
        wait_for_raw_path(&rx, &foo);
        assert!(
            crate::watcher_backend::counters::watcher_counters_for_root(&root)
                .backend_exclusions()
                .paths
                .contains(&foo)
        );
    }

    #[test]
    #[ignore = "requires a live macOS FSEvents service"]
    fn fsevents_source_directory_replaced_by_symlink_becomes_excluded() {
        let (_temp, external, root, _watcher, rx) = symlink_replacement_fixture(true);
        let foo = root.join("foo");
        std::fs::remove_dir(&foo).unwrap();
        std::os::unix::fs::symlink(external.path(), &foo).unwrap();
        wait_for_raw_path(&rx, &foo);
        assert!(
            crate::watcher_backend::counters::watcher_counters_for_root(&root)
                .backend_exclusions()
                .paths
                .contains(&foo)
        );
    }

    struct LinkedWorktree {
        repository_root: PathBuf,
        path: PathBuf,
        _container: tempfile::TempDir,
    }

    impl Drop for LinkedWorktree {
        fn drop(&mut self) {
            let _ = Command::new("git")
                .current_dir(&self.repository_root)
                .args(["worktree", "remove", "--force"])
                .arg(&self.path)
                .status();
        }
    }

    fn fresh_linked_worktree() -> LinkedWorktree {
        let manifest_dir = Path::new(crate::test_support::manifest_dir());
        let output = Command::new("git")
            .current_dir(manifest_dir)
            .args(["rev-parse", "--show-toplevel"])
            .output()
            .expect("locate repository root");
        assert!(output.status.success(), "git rev-parse failed");
        let repository_root = PathBuf::from(
            String::from_utf8(output.stdout)
                .expect("repository root is UTF-8")
                .trim(),
        );
        let container = tempfile::tempdir().unwrap();
        let path = container.path().join("linked");
        assert!(
            Command::new("git")
                .current_dir(&repository_root)
                .args(["worktree", "add", "--detach"])
                .arg(&path)
                .arg("HEAD")
                .status()
                .expect("create linked worktree")
                .success(),
            "git worktree add failed"
        );
        LinkedWorktree {
            repository_root,
            path,
            _container: container,
        }
    }

    #[test]
    fn fsevents_drop_flags_preserve_typed_rescan_reason() {
        let path = Path::new("/tmp/root");
        let user = translate_event(
            fs::kFSEventStreamEventFlagMustScanSubDirs | fs::kFSEventStreamEventFlagUserDropped,
            path,
        );
        let kernel = translate_event(
            fs::kFSEventStreamEventFlagMustScanSubDirs | fs::kFSEventStreamEventFlagKernelDropped,
            path,
        );

        assert!(user[0].need_rescan());
        assert_eq!(
            crate::watcher_filter::RescanReason::from_event_info(user[0].info()).as_str(),
            "user_dropped"
        );
        assert!(kernel[0].need_rescan());
        assert_eq!(kernel[0].info(), Some("rescan: kernel dropped"));
        let wrapped = translate_event(fs::kFSEventStreamEventFlagEventIdsWrapped, path);
        assert!(wrapped[0].need_rescan());
        assert!(translate_event(fs::kFSEventStreamEventFlagHistoryDone, path).is_empty());
    }

    #[test]
    fn fsevents_marker_folders_are_not_directory_arrivals() {
        let dir_flags = |flag| flag | fs::kFSEventStreamEventFlagItemIsDir;
        for name in [".aft-flush-12-3", ".aft-cookie-12-bind-3"] {
            let path = Path::new("/project").join(name);
            let created = translate_event(dir_flags(fs::kFSEventStreamEventFlagItemCreated), &path);
            assert!(created
                .iter()
                .any(|event| matches!(event.kind, EventKind::Create(CreateKind::Folder))));
            assert!(created
                .iter()
                .all(|event| event.info() != Some(crate::watcher_filter::DIRECTORY_ARRIVAL_INFO)));
            let removed = translate_event(dir_flags(fs::kFSEventStreamEventFlagItemRemoved), &path);
            assert!(removed
                .iter()
                .any(|event| matches!(event.kind, EventKind::Remove(RemoveKind::Folder))));
            assert!(removed
                .iter()
                .all(|event| event.info() != Some(crate::watcher_filter::DIRECTORY_ARRIVAL_INFO)));
        }
        let git_marker = Path::new("/project/.git/aft-flush-12-3");
        let events = translate_event(
            dir_flags(fs::kFSEventStreamEventFlagItemCreated),
            git_marker,
        );
        assert!(events
            .iter()
            .all(|event| event.info() != Some(crate::watcher_filter::DIRECTORY_ARRIVAL_INFO)));
    }

    #[test]
    fn fsevents_directory_rename_requires_child_reconciliation() {
        let renamed = fs::kFSEventStreamEventFlagItemRenamed;
        let directory = translate_event(
            renamed | fs::kFSEventStreamEventFlagItemIsDir,
            Path::new("/project/crates/new-crate"),
        );
        assert!(directory
            .iter()
            .any(|event| event.info() == Some(crate::watcher_filter::DIRECTORY_ARRIVAL_INFO)));
        assert!(directory.iter().all(|event| !event.need_rescan()));
        assert!(directory.iter().any(|event| {
            event.paths == [PathBuf::from("/project/crates/new-crate")]
                && matches!(event.kind, EventKind::Modify(ModifyKind::Name(_)))
        }));
        let file = translate_event(
            renamed | fs::kFSEventStreamEventFlagItemIsFile,
            Path::new("/project/crates/file.rs"),
        );
        assert!(file.iter().all(|event| !event.need_rescan()));
        assert!(file
            .iter()
            .all(|event| event.info() != Some(crate::watcher_filter::DIRECTORY_ARRIVAL_INFO)));
    }

    #[test]
    fn fsevents_item_topology_flags_refresh_exclusions_even_with_modified_flag() {
        for (flag, expected_kind) in [
            (
                fs::kFSEventStreamEventFlagItemCreated,
                EventKind::Create(CreateKind::Folder),
            ),
            (
                fs::kFSEventStreamEventFlagItemRemoved,
                EventKind::Remove(RemoveKind::Folder),
            ),
            (
                fs::kFSEventStreamEventFlagItemRenamed,
                EventKind::Modify(ModifyKind::Name(RenameMode::Any)),
            ),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let external = tempfile::tempdir().unwrap();
            let root = std::fs::canonicalize(temp.path()).unwrap();
            let foo = root.join("foo");
            std::os::unix::fs::symlink(external.path(), &foo).unwrap();
            let selected = derive_excluded_subtrees(&root, &Arc::new(RwLock::new(None)), None);
            let mut state = crate::watcher_filter::WatcherExclusionPaths::new(&root, &selected);
            std::fs::remove_file(&foo).unwrap();
            std::fs::create_dir(&foo).unwrap();
            let events = translate_event(
                flag | fs::kFSEventStreamEventFlagItemModified
                    | fs::kFSEventStreamEventFlagItemIsDir,
                &foo,
            );
            assert!(events.iter().any(|event| event.kind == expected_kind));
            if flag == fs::kFSEventStreamEventFlagItemRemoved {
                assert!(events
                    .iter()
                    .any(|event| matches!(event.kind, EventKind::Modify(ModifyKind::Data(_)))));
            } else {
                assert_eq!(
                    events.len(),
                    1,
                    "one directory arrival must start only one discovery"
                );
            }
            let changed: Vec<_> = events
                .iter()
                .flat_map(|event| state.refresh_event(event))
                .collect();
            assert_eq!(changed, vec![foo]);
            assert!(state.paths().is_empty());
        }
    }

    #[test]
    fn fsevents_plain_modified_and_metadata_flags_do_not_probe_boundaries() {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let path = root.join("a/b/c/d/e/source.rs");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "pub fn source() {}\n").unwrap();
        let mut state = crate::watcher_filter::WatcherExclusionPaths::new(&root, &[]);
        crate::watcher_filter::EXCLUSION_TEST_LSTATS.with(|calls| calls.set(0));
        crate::watcher_filter::EXCLUSION_TEST_CLASSIFICATIONS.with(|calls| calls.set(0));
        for flag in [
            fs::kFSEventStreamEventFlagItemModified,
            fs::kFSEventStreamEventFlagItemInodeMetaMod,
            fs::kFSEventStreamEventFlagItemModified | fs::kFSEventStreamEventFlagItemXattrMod,
        ] {
            for event in translate_event(flag, &path) {
                assert!(state.refresh_event(&event).is_empty());
            }
        }
        crate::watcher_filter::EXCLUSION_TEST_LSTATS.with(|calls| assert_eq!(calls.get(), 0));
        crate::watcher_filter::EXCLUSION_TEST_CLASSIFICATIONS
            .with(|calls| assert_eq!(calls.get(), 0));
    }

    #[test]
    fn watcher_user_dropped_rescans_keep_recursive_stream_with_unchanged_exclusions() {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let matcher = Arc::new(RwLock::new(None));
        let generation = Arc::new(AtomicU64::new(1));
        let counters = crate::watcher_backend::counters::watcher_counters_for_root(&root);
        let shutdown = Arc::new(AtomicBool::new(false));
        let thread_shutdown = Arc::clone(&shutdown);
        let backend_matcher = Arc::clone(&matcher);
        let backend_generation = Arc::clone(&generation);
        let (raw_tx, raw_rx) = mpsc::channel();
        // Keep real streams alive to exercise matcher/exclusion updates, but
        // isolate their unsolicited OS events from the injected callback feed.
        // A system-wide kernel drop must not replace the UserDropped under test.
        let (native_tx, native_rx) = mpsc::channel();
        let (dispatch_tx, dispatch_rx) = watcher_dispatch_channel();
        let config = WatcherFilterConfig::new(root.clone(), None);
        let filter_generation = Arc::clone(&generation);
        let join = thread::spawn(move || {
            run_watcher_thread(
                config,
                Vec::new(),
                matcher,
                filter_generation,
                dispatch_tx,
                thread_shutdown,
                move |root, extra, tx| {
                    let native_noise =
                        translate_event(fs::kFSEventStreamEventFlagKernelDropped, &root);
                    let watcher = ProjectWatcher::create(
                        root,
                        extra,
                        native_tx,
                        backend_matcher,
                        backend_generation,
                    )?;
                    for event in native_noise {
                        watcher.raw_sender.send(Ok(event)).unwrap();
                    }
                    raw_tx.send(tx).unwrap();
                    Ok::<_, notify::Error>(watcher)
                },
            );
        });
        let sender = raw_rx.recv_timeout(Duration::from_secs(30)).unwrap();
        while !native_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("native noise must be acknowledged outside the injected event feed")
            .is_ok_and(|event| event.info() == Some("rescan: kernel dropped"))
        {}
        let initial = counters.snapshot().fsevents_stream_creations_total;
        assert_eq!(initial, 1);
        // Inject native callback flags into the live backend/filter pipeline.
        // Each acknowledged rescan republishes an unchanged matcher, as a real
        // overflow drain does, exercising the replacement-stream decision too.
        let mut context = CallbackContext {
            release_calls: Arc::new(AtomicU64::new(0)),
            sender: NativeEventSender::Events(sender),
            last_delivered_id: Arc::new(AtomicU64::new(0)),
            scope: WatchScope::Project {
                root: root.clone(),
                markers: None,
            },
            replay_stream: false,
        };
        let path = std::ffi::CString::new(root.as_os_str().as_encoded_bytes()).unwrap();
        let paths = [path.as_ptr()];
        for index in 0..8 {
            let flags =
                fs::kFSEventStreamEventFlagUserDropped | fs::kFSEventStreamEventFlagMustScanSubDirs;
            callback(
                ptr::null_mut(),
                (&mut context as *mut CallbackContext).cast(),
                1,
                paths.as_ptr().cast_mut().cast(),
                &flags,
                &index,
            );
            assert_eq!(
                dispatch_rx.recv_timeout(Duration::from_secs(30)).unwrap(),
                WatcherDispatchEvent::RescanRequired(
                    crate::watcher_filter::RescanReason::UserDropped
                )
            );
            counters.begin_rescan(crate::watcher_filter::RescanReason::UserDropped);
            counters.finish_rescan(0, None);
            let published = generation.fetch_add(1, Ordering::AcqRel) + 1;
            counters.wake_for_matcher(&generation);
            let deadline = Instant::now() + Duration::from_secs(15);
            while counters.backend_exclusions().matcher_generation != published {
                assert!(
                    Instant::now() < deadline,
                    "backend did not observe rescan matcher"
                );
                thread::sleep(Duration::from_millis(5));
            }
        }
        assert_eq!(counters.snapshot().overflows_total, 8);
        assert_eq!(counters.snapshot().rescans_user_dropped_total, 8);
        assert_eq!(
            counters.snapshot().fsevents_stream_creations_total - initial,
            0
        );
        shutdown.store(true, Ordering::SeqCst);
        join.join().unwrap();
    }

    /// The filter skips a new folder that it has just listed through its
    /// parent, unless the event says that the folder may be another one.
    #[test]
    fn a_folder_removed_and_created_in_one_notification_is_not_a_plain_creation() {
        let created = fs::kFSEventStreamEventFlagItemIsDir | fs::kFSEventStreamEventFlagItemCreated;
        for (flags, plain) in [
            (created, true),
            (created | fs::kFSEventStreamEventFlagItemRemoved, false),
            (created | fs::kFSEventStreamEventFlagItemRenamed, false),
        ] {
            let events = translate_event(flags, Path::new("/project/folder"));
            assert_eq!(events.len(), 1);
            assert_eq!(
                events[0].info(),
                Some(crate::watcher_filter::DIRECTORY_ARRIVAL_INFO)
            );
            assert_eq!(matches!(events[0].kind, EventKind::Create(_)), plain);
        }
    }

    #[test]
    fn watcher_backend_topology_batch_stats_follow_covering_directories() {
        const EVENTS: usize = 512;
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let target = root.join("target");
        std::fs::create_dir(&target).unwrap();
        let mut builder = GitignoreBuilder::new(&root);
        builder.add_line(None, "target/").unwrap();
        let matcher = Arc::new(RwLock::new(Some(Arc::new(builder.build().unwrap().into()))));
        let (tx, rx) = mpsc::channel();
        let watcher = ProjectWatcher::create(
            root.clone(),
            Vec::new(),
            tx,
            matcher,
            Arc::new(AtomicU64::new(0)),
        )
        .unwrap();
        assert!(
            crate::watcher_backend::counters::watcher_counters_for_root(&root)
                .backend_exclusions()
                .paths
                .contains(&target)
        );
        let events: Vec<_> = (0..EVENTS)
            .map(|index| {
                Ok(Event::new(EventKind::Create(CreateKind::File))
                    .add_path(target.join(format!("object-{index}.o"))))
            })
            .collect();
        watcher.raw_sender.send_batch(events).unwrap();
        for index in 0..EVENTS {
            let event = rx.recv_timeout(Duration::from_secs(30)).unwrap().unwrap();
            assert_eq!(event.kind, EventKind::Create(CreateKind::File));
            assert_eq!(event.paths, vec![target.join(format!("object-{index}.o"))]);
        }
        let batches = watcher.batch_lstats.lock().unwrap();
        let probes: Vec<_> = batches
            .iter()
            .filter(|(events, _)| *events == EVENTS)
            .map(|(_, probes)| *probes)
            .collect();
        assert_eq!(
            probes,
            vec![1],
            "one covering directory lstat for a complete native batch: {batches:?}"
        );
    }

    #[test]
    fn watcher_callback_hands_off_one_batch_without_lstat() {
        const EVENTS: usize = 512;
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let names: Vec<_> = (0..EVENTS)
            .map(|index| {
                std::ffi::CString::new(
                    root.join(format!("target/object-{index}.o"))
                        .as_os_str()
                        .as_encoded_bytes(),
                )
                .unwrap()
            })
            .collect();
        let paths: Vec<_> = names.iter().map(|name| name.as_ptr()).collect();
        let flags = vec![
            fs::kFSEventStreamEventFlagItemCreated
                | fs::kFSEventStreamEventFlagItemIsFile;
            EVENTS
        ];
        let ids: Vec<_> = (1..=EVENTS as u64).collect();
        let (sender, rx, _wake) = mailbox::channel();
        let cursor = Arc::new(AtomicU64::new(0));
        let mut context = CallbackContext {
            release_calls: Arc::new(AtomicU64::new(0)),
            sender: NativeEventSender::Batches(sender),
            last_delivered_id: Arc::clone(&cursor),
            scope: WatchScope::Project {
                root: root.clone(),
                markers: None,
            },
            replay_stream: false,
        };
        crate::watcher_filter::EXCLUSION_TEST_LSTATS.with(|calls| calls.set(0));
        callback(
            ptr::null_mut(),
            (&mut context as *mut CallbackContext).cast(),
            EVENTS,
            paths.as_ptr().cast_mut().cast(),
            flags.as_ptr(),
            ids.as_ptr(),
        );
        crate::watcher_filter::EXCLUSION_TEST_LSTATS.with(|calls| assert_eq!(calls.get(), 0));
        let receive = || rx.receive(Some(Instant::now()));
        let Message::Events(batch) = receive().unwrap() else {
            panic!("callback did not send an event batch");
        };
        assert_eq!(batch.len(), EVENTS);
        assert!(matches!(receive(), Err(mpsc::RecvTimeoutError::Timeout)));
        for (index, event) in batch.into_iter().enumerate() {
            let event = event.unwrap();
            assert_eq!(event.kind, EventKind::Create(CreateKind::File));
            assert_eq!(
                event.paths,
                vec![root.join(format!("target/object-{index}.o"))]
            );
            assert!(!event.need_rescan());
        }
        assert_eq!(cursor.load(Ordering::Acquire), EVENTS as u64);

        let flags = [
            fs::kFSEventStreamEventFlagItemCreated
                | fs::kFSEventStreamEventFlagItemModified
                | fs::kFSEventStreamEventFlagItemIsFile,
            fs::kFSEventStreamEventFlagHistoryDone,
            fs::kFSEventStreamEventFlagEventIdsWrapped,
            fs::kFSEventStreamEventFlagItemCreated | fs::kFSEventStreamEventFlagItemIsFile,
        ];
        let ids = [1024, 4096, 4, 5];
        callback(
            ptr::null_mut(),
            (&mut context as *mut CallbackContext).cast(),
            flags.len(),
            paths.as_ptr().cast_mut().cast(),
            flags.as_ptr(),
            ids.as_ptr(),
        );
        let Message::Events(batch) = receive().unwrap() else {
            panic!("callback did not send an event batch");
        };
        let events: Vec<_> = batch.into_iter().map(Result::unwrap).collect();
        assert_eq!(events.len(), 4);
        assert_eq!(events[0].kind, EventKind::Create(CreateKind::File));
        assert_eq!(
            events[1].kind,
            EventKind::Modify(ModifyKind::Data(DataChange::Content))
        );
        assert!(events[2].need_rescan());
        assert_eq!(events[3].kind, EventKind::Create(CreateKind::File));
        assert_eq!(
            cursor.load(Ordering::Acquire),
            5,
            "a wrapped ID resets the cursor before later records advance it"
        );
        callback(
            ptr::null_mut(),
            (&mut context as *mut CallbackContext).cast(),
            1,
            paths.as_ptr().cast_mut().cast(),
            &fs::kFSEventStreamEventFlagHistoryDone,
            &4096,
        );
        assert_eq!(cursor.load(Ordering::Acquire), 5);
        assert!(matches!(receive(), Err(mpsc::RecvTimeoutError::Timeout)));
    }

    #[test]
    fn watcher_auxiliary_stream_filters_children_but_preserves_drop_controls() {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let (sender, rx) = mpsc::channel();
        let mut context = CallbackContext {
            release_calls: Arc::new(AtomicU64::new(0)),
            sender: NativeEventSender::Events(sender.into()),
            last_delivered_id: Arc::new(AtomicU64::new(0)),
            scope: WatchScope::Nonrecursive(vec![root.clone()]),
            replay_stream: false,
        };
        let paths = [
            root.join("aft.jsonc"),
            root.join("build/nested.js"),
            root.join("build/deep"),
        ];
        for (index, path) in paths.iter().enumerate() {
            let path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
            let paths = [path.as_ptr()];
            let flags = if index == 2 {
                fs::kFSEventStreamEventFlagUserDropped
            } else {
                fs::kFSEventStreamEventFlagItemModified
            };
            callback(
                ptr::null_mut(),
                (&mut context as *mut CallbackContext).cast(),
                1,
                paths.as_ptr().cast_mut().cast(),
                &flags,
                &(index as u64),
            );
        }
        let events = rx.try_iter().map(Result::unwrap).collect::<Vec<_>>();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].paths, vec![root.join("aft.jsonc")]);
        assert!(events[1].need_rescan());
    }

    #[test]
    #[ignore = "measures live FSEvents exclusion coverage"]
    fn watcher_unexcluded_auxiliary_stream_receives_excluded_build_burst() {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let target = root.join("target");
        std::fs::create_dir_all(target.join("debug")).unwrap();
        let (excluded_tx, excluded_rx) = mpsc::channel();
        let (unexcluded_tx, unexcluded_rx) = mpsc::channel();
        let cursor = Arc::new(AtomicU64::new(unsafe { fs::FSEventsGetCurrentEventId() }));
        let excluded = FsEventsStream::start(
            &root,
            &[target.clone()],
            excluded_tx,
            fs::kFSEventStreamEventIdSinceNow,
            Arc::clone(&cursor),
        )
        .unwrap();
        let unexcluded = FsEventsStream::start(
            &root,
            &[],
            unexcluded_tx,
            fs::kFSEventStreamEventIdSinceNow,
            cursor,
        )
        .unwrap();
        thread::sleep(Duration::from_millis(200));
        for index in 0..200 {
            std::fs::write(target.join(format!("debug/artifact-{index}.o")), b"object").unwrap();
        }
        std::fs::write(root.join("kept.rs"), b"fn kept() {}\n").unwrap();
        thread::sleep(Duration::from_secs(1));
        let excluded_events = excluded_rx
            .try_iter()
            .map(Result::unwrap)
            .collect::<Vec<_>>();
        let unexcluded_events = unexcluded_rx
            .try_iter()
            .map(Result::unwrap)
            .collect::<Vec<_>>();
        let build_count = |events: &[Event]| {
            events
                .iter()
                .flat_map(|event| &event.paths)
                // The folder itself was made just before the streams started.
                .filter(|path| path.starts_with(&target) && **path != target)
                .count()
        };
        let kept_count = |events: &[Event]| {
            events
                .iter()
                .filter(|event| event.paths.contains(&root.join("kept.rs")))
                .count()
        };
        eprintln!(
            "target/debug burst: excluded={} unexcluded={} excluded_kept={} unexcluded_kept={}",
            build_count(&excluded_events),
            build_count(&unexcluded_events),
            kept_count(&excluded_events),
            kept_count(&unexcluded_events)
        );
        assert_eq!(build_count(&excluded_events), 0);
        assert!(build_count(&unexcluded_events) >= 200);
        assert!(excluded_events
            .iter()
            .any(|event| event.paths.contains(&root.join("kept.rs"))));
        assert!(unexcluded_events
            .iter()
            .any(|event| event.paths.contains(&root.join("kept.rs"))));
        drop((excluded, unexcluded));
    }

    /// The backend half of a matcher loaded after the watcher started: the
    /// first plan can only see `.git`, and publishing the matcher (which always
    /// bumps the generation) must make the running backend re-derive and
    /// install `target/` without losing an event at the stream handoff.
    #[test]
    #[ignore = "requires a live macOS FSEvents service"]
    fn backend_rederives_exclusions_when_matcher_is_published_after_start() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join(".git")).unwrap();
        std::fs::write(root.path().join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(root.path().join(".gitignore"), "/target/\n").unwrap();
        std::fs::create_dir_all(root.path().join("target/debug")).unwrap();
        let canonical_root = std::fs::canonicalize(root.path()).unwrap();
        let target = canonical_root.join("target");
        let matcher: SharedGitignore = Arc::new(RwLock::new(None));
        let generation = Arc::new(AtomicU64::new(0));
        let counters = crate::watcher_backend::counters::watcher_counters_for_root(&canonical_root);
        let (tx, rx) = mpsc::channel();
        let watcher = ProjectWatcher::create(
            canonical_root.clone(),
            Vec::new(),
            tx,
            Arc::clone(&matcher),
            Arc::clone(&generation),
        )
        .unwrap();
        let before = counters.backend_exclusions();
        assert_eq!(before.matcher_generation, 0);
        assert_eq!(before.paths, vec![canonical_root.join(".git")]);
        let marker_directory = counters.bash_flush.marker_directory().unwrap();
        assert!(!marker_directory.starts_with(&canonical_root));

        let mut builder = GitignoreBuilder::new(&canonical_root);
        builder.add(canonical_root.join(".gitignore"));
        *matcher.write().unwrap() = Some(Arc::new(builder.build().unwrap().into()));
        // Deliver the write to the old callback before starting the new
        // stream; that callback is suppressed in this test so replay must
        // recover the event from the journal without a full rescan.
        let handoff_file = canonical_root.join("handoff-visible.txt");
        *HANDOFF_WRITE_FOR_TEST.lock().unwrap() = Some(HandoffWriteForTest {
            root: canonical_root.clone(),
            path: handoff_file.clone(),
            written: false,
            observed_by_old: Arc::new(AtomicBool::new(false)),
        });
        generation.fetch_add(1, Ordering::SeqCst);
        counters.wake_for_matcher(&generation);

        let deadline = Instant::now() + Duration::from_secs(30);
        while counters.backend_exclusions().matcher_generation != 1 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        let after = counters.backend_exclusions();
        assert_eq!(after.matcher_generation, 1);
        assert!(
            after.paths.contains(&target),
            "published matcher never reached the running backend: {:?}",
            after.paths
        );
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut saw_handoff_file = false;
        while Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(Ok(event)) => {
                    assert!(
                        !event.need_rescan(),
                        "journal replay should avoid a rescan: {event:?}"
                    );
                    saw_handoff_file |= event.paths.contains(&handoff_file);
                    if saw_handoff_file {
                        break;
                    }
                }
                Ok(Err(error)) => panic!("backend error: {error}"),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(error) => panic!("backend disconnected: {error}"),
            }
        }
        assert!(saw_handoff_file, "handoff write was not delivered");
        while let Ok(event) = rx.recv_timeout(Duration::from_millis(100)) {
            assert!(
                !event.expect("backend event should succeed").need_rescan(),
                "journal replay must not request a full rescan"
            );
        }
        assert!(
            HANDOFF_WRITE_FOR_TEST
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .written
        );
        HANDOFF_WRITE_FOR_TEST.lock().unwrap().take();
        assert_eq!(counters.snapshot().fsevents_stream_creations_total, 2);
        let cookie = crate::watcher_backend::cookie::new_path(&counters, &canonical_root);
        assert_eq!(cookie.parent(), Some(marker_directory.as_path()));
        std::fs::create_dir(&cookie).unwrap();
        wait_for_raw_path(&rx, &cookie);
        drop(watcher);
        assert!(!marker_directory.exists());
    }

    #[test]
    #[ignore = "requires a live macOS FSEvents service"]
    fn fsevents_excludes_directory_created_after_stream_start() {
        let root = tempfile::tempdir().unwrap();
        let canonical_root = std::fs::canonicalize(root.path()).unwrap();
        let excluded = canonical_root.join("node_modules");
        assert!(!excluded.exists());

        let (tx, rx) = mpsc::channel();
        let stream = FsEventsStream::start(
            &canonical_root,
            std::slice::from_ref(&excluded),
            tx,
            fs::kFSEventStreamEventIdSinceNow,
            Arc::new(AtomicU64::new(unsafe { fs::FSEventsGetCurrentEventId() })),
        )
        .unwrap();
        thread::sleep(Duration::from_millis(100));
        let _startup_events = rx.try_iter().collect::<Vec<_>>();

        std::fs::create_dir(&excluded).unwrap();
        for index in 0..200 {
            std::fs::write(
                excluded.join(format!("package-{index}.js")),
                b"export {};\n",
            )
            .unwrap();
        }
        thread::sleep(Duration::from_millis(500));

        let events = rx.try_iter().collect::<Vec<_>>();
        for event in &events {
            if let Err(error) = event {
                panic!("watcher error during exclusion measurement: {error}");
            }
        }
        let delivered_for_excluded_prefix = events
            .iter()
            .filter_map(|event| event.as_ref().ok())
            .filter(|event| event.paths.iter().any(|path| path.starts_with(&excluded)))
            .count();
        let delivered_for_excluded_descendants = events
            .iter()
            .filter_map(|event| event.as_ref().ok())
            .filter(|event| {
                event
                    .paths
                    .iter()
                    .any(|path| path.starts_with(&excluded) && path != &excluded)
            })
            .count();
        eprintln!(
            "absent FSEvents exclusion delivered {delivered_for_excluded_prefix} events for {}",
            excluded.display()
        );
        drop(stream);

        assert_eq!(delivered_for_excluded_prefix, 1);
        assert_eq!(delivered_for_excluded_descendants, 0);
    }

    #[test]
    #[ignore = "requires a live macOS FSEvents service"]
    fn ecosystem_seed_drops_fresh_target_debug_burst_from_raw_stream() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(root.path().join("package.json"), "{}\n").unwrap();
        std::fs::create_dir(root.path().join("node_modules")).unwrap();
        let nested_node_modules = [
            "packages/plugin/node_modules",
            "packages/pi-plugin/node_modules",
            "packages/cli/node_modules",
            "packages/dashboard/node_modules",
            "packages/e2e-tests/node_modules",
            "packages/docs/node_modules",
            "packages/retina-local-fs/node_modules",
        ];
        for relative in nested_node_modules {
            std::fs::create_dir_all(root.path().join(relative)).unwrap();
        }
        let nested_ignores = nested_node_modules
            .iter()
            .map(|relative| format!("/{relative}/\n"))
            .collect::<String>();
        std::fs::write(
            root.path().join(".gitignore"),
            format!("/node_modules/\n{nested_ignores}/target/\n"),
        )
        .unwrap();
        let canonical_root = std::fs::canonicalize(root.path()).unwrap();
        let target = canonical_root.join("target");
        let mut builder = GitignoreBuilder::new(&canonical_root);
        builder.add(root.path().join(".gitignore"));
        let matcher = Arc::new(RwLock::new(Some(Arc::new(builder.build().unwrap().into()))));
        let exclusions =
            derive_excluded_subtrees(&canonical_root, &matcher, Some(WATCHER_EXCLUSION_LIMIT));
        let exclusion_paths = watcher_exclusion_paths(&exclusions);
        // Although eight existing `node_modules` paths could consume every
        // exclusion slot, retaining the absent `target` path reserves one for
        // Rust and lets FSEvents apply it if the build creates `target` later.
        assert!(
            exclusion_paths.contains(&target),
            "absent target seed lost its slot: {exclusion_paths:?}"
        );
        assert!(exclusion_paths.contains(&canonical_root.join("node_modules")));
        assert!(!target.exists());

        let (tx, rx) = mpsc::channel();
        let stream = FsEventsStream::start(
            &canonical_root,
            &exclusion_paths,
            tx,
            fs::kFSEventStreamEventIdSinceNow,
            Arc::new(AtomicU64::new(unsafe { fs::FSEventsGetCurrentEventId() })),
        )
        .unwrap();
        thread::sleep(Duration::from_millis(100));
        let _startup_events = rx.try_iter().collect::<Vec<_>>();
        let debug = target.join("debug");
        std::fs::create_dir_all(&debug).unwrap();
        thread::sleep(Duration::from_millis(500));
        let _boundary_events = rx.try_iter().collect::<Vec<_>>();

        for index in 0..200 {
            std::fs::write(debug.join(format!("artifact-{index}.o")), b"object\n").unwrap();
        }
        thread::sleep(Duration::from_millis(500));
        let events = rx.try_iter().collect::<Vec<_>>();
        drop(stream);

        for event in &events {
            if let Err(error) = event {
                panic!("watcher error during excluded target burst: {error}");
            }
        }
        assert_eq!(
            events.len(),
            0,
            "the excluded target/debug burst must not reach the raw stream"
        );
    }

    #[test]
    #[ignore = "requires a live macOS FSEvents service"]
    fn fresh_root_node_modules_burst_has_no_overflow_or_rescan() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join(".gitignore"), "node_modules/\n").unwrap();
        // A fresh JS checkout has a package manifest before its first install.
        // An absent node_modules is seeded only when that marker is present.
        std::fs::write(root.path().join("package.json"), "{}\n").unwrap();
        let canonical_root = std::fs::canonicalize(root.path()).unwrap();
        assert!(!canonical_root.join("node_modules").exists());
        let excluded = canonical_root.join("node_modules");
        let mut builder = GitignoreBuilder::new(&canonical_root);
        builder.add(root.path().join(".gitignore"));
        let matcher = Arc::new(RwLock::new(Some(Arc::new(builder.build().unwrap().into()))));
        let generation = Arc::new(AtomicU64::new(1));
        let config = WatcherFilterConfig::new(canonical_root.clone(), None);
        let counters = crate::watcher_backend::counters::watcher_counters_for_root(&canonical_root);
        let shutdown = Arc::new(AtomicBool::new(false));
        let thread_shutdown = Arc::clone(&shutdown);
        let backend_matcher = Arc::clone(&matcher);
        let backend_generation = Arc::clone(&generation);
        let (dispatch_tx, dispatch_rx) = watcher_dispatch_channel();
        let watcher_thread = thread::spawn(move || {
            run_watcher_thread(
                config,
                Vec::new(),
                matcher,
                generation,
                dispatch_tx,
                thread_shutdown,
                move |root, extra_paths, tx| {
                    ProjectWatcher::create(
                        root,
                        extra_paths,
                        tx,
                        backend_matcher,
                        backend_generation,
                    )
                },
            );
        });
        let startup_deadline = Instant::now() + Duration::from_secs(30);
        while counters.backend_exclusions().matcher_generation != 1
            && Instant::now() < startup_deadline
        {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(counters.backend_exclusions().matcher_generation, 1);

        std::fs::create_dir(&excluded).unwrap();
        for index in 0..2_000 {
            std::fs::write(
                excluded.join(format!("package-{index}.js")),
                b"export {};\n",
            )
            .unwrap();
        }

        let observation_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < observation_deadline {
            match dispatch_rx.recv_timeout(Duration::from_millis(100)) {
                Ok(WatcherDispatchEvent::RescanRequired(reason)) => {
                    let _ = counters.begin_rescan(reason);
                }
                Ok(
                    WatcherDispatchEvent::Paths(_)
                    | WatcherDispatchEvent::ContentOnlyPaths(_)
                    | WatcherDispatchEvent::PathsWithRemovals { .. }
                    | WatcherDispatchEvent::CookieObserved(_)
                    | WatcherDispatchEvent::IgnoreRulesChanged { .. }
                    | WatcherDispatchEvent::RootDeleted,
                ) => {}
                Ok(WatcherDispatchEvent::Error(error)) => panic!("watcher error: {error}"),
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
            }
        }
        shutdown.store(true, Ordering::SeqCst);
        watcher_thread.join().unwrap();

        let snapshot = counters.snapshot();
        assert_eq!(snapshot.overflows_total, 0);
        assert_eq!(snapshot.rescans_buffer_overflow_total, 0);
        assert_eq!(snapshot.rescans_kernel_dropped_total, 0);
        assert_eq!(snapshot.rescans_user_dropped_total, 0);
        assert_eq!(snapshot.rescans_unknown_total, 0);
        assert!(counters.backend_exclusions().paths.contains(&excluded));
    }

    #[test]
    #[ignore = "requires a live macOS FSEvents service and Cargo"]
    fn fsevents_exclusions_drop_fresh_worktree_cargo_build() {
        let worktree = fresh_linked_worktree();
        let root = &worktree.path;
        let probe = root.join("watcher-exclusion-probe");
        std::fs::create_dir(root.join("target")).unwrap();
        for directory in [
            "node_modules",
            "dist",
            "build",
            ".next",
            ".venv",
            "venv",
            "__pycache__",
            "coverage",
            ".turbo",
        ] {
            std::fs::create_dir(root.join(directory)).unwrap();
        }
        std::fs::create_dir_all(probe.join("src")).unwrap();
        std::fs::write(
            probe.join("Cargo.toml"),
            "[package]\nname = \"watcher-exclusion-probe\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n[workspace]\n",
        )
        .unwrap();
        std::fs::write(
            probe.join("Cargo.lock"),
            "# This file is automatically @generated by Cargo.\nversion = 4\n\n[[package]]\nname = \"watcher-exclusion-probe\"\nversion = \"0.0.0\"\n",
        )
        .unwrap();
        std::fs::write(probe.join("src/main.rs"), "fn main() {}\n").unwrap();

        let canonical_root = std::fs::canonicalize(root).unwrap();
        let mut builder = GitignoreBuilder::new(&canonical_root);
        builder.add(root.join(".gitignore"));
        let matcher = Arc::new(RwLock::new(Some(Arc::new(builder.build().unwrap().into()))));
        let generation = Arc::new(AtomicU64::new(1));
        let (tx, rx) = mpsc::channel();
        let watcher = ProjectWatcher::create(
            canonical_root.clone(),
            Vec::new(),
            tx,
            Arc::clone(&matcher),
            generation,
        )
        .unwrap();
        thread::sleep(Duration::from_millis(100));
        assert_eq!(
            rx.try_iter().count(),
            0,
            "watcher must start with an empty stream"
        );

        let build = Command::new(env!("CARGO"))
            .current_dir(root)
            .args(["build", "--locked", "--offline", "--manifest-path"])
            .arg(probe.join("Cargo.toml"))
            .arg("--target-dir")
            .arg(root.join("target"))
            .output()
            .expect("run tiny Cargo build");
        assert!(
            build.status.success(),
            "tiny Cargo build failed: {}",
            String::from_utf8_lossy(&build.stderr)
        );

        thread::sleep(Duration::from_millis(500));
        let excluded_raw_events = rx.try_iter().collect::<Vec<_>>();
        for event in &excluded_raw_events {
            if let Err(error) = event {
                panic!("watcher error during excluded build: {error}");
            }
        }
        eprintln!("excluded build raw events: {}", excluded_raw_events.len());
        assert_eq!(
            excluded_raw_events.len(),
            0,
            "the excluded target build must not reach the raw channel"
        );

        let expected = (0..3)
            .map(|index| {
                canonical_root
                    .join("watcher-exclusion-probe/src")
                    .join(format!("kept-{index}.rs"))
            })
            .collect::<BTreeSet<_>>();
        for path in &expected {
            std::fs::write(path, b"pub fn kept() {}\n").unwrap();
        }

        let deadline = Instant::now() + Duration::from_secs(15);
        let mut events = Vec::new();
        let mut last_event = Instant::now();
        while Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(Ok(event)) => {
                    events.push(event);
                    last_event = Instant::now();
                }
                Ok(Err(error)) => panic!("watcher error: {error}"),
                Err(mpsc::RecvTimeoutError::Timeout)
                    if !events.is_empty() && last_event.elapsed() >= Duration::from_millis(300) =>
                {
                    break;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        drop(watcher);

        let raw_event_count = events.len();
        let raw_paths = events
            .into_iter()
            .filter(|event| crate::watcher_filter::watcher_event_invalidates(&event.kind))
            .flat_map(|event| event.paths);
        let filtered = filter_watcher_raw_paths_for_test(
            &WatcherFilterConfig::new(canonical_root, None),
            &matcher,
            raw_paths,
        );
        assert!(
            raw_event_count < 100,
            "control writes delivered {raw_event_count} raw events"
        );
        assert_eq!(filtered.changed, expected);
    }

    #[test]
    #[ignore = "requires a live macOS FSEvents service"]
    fn issue645_fsevents_nested_git_churn_never_reaches_stream() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        for name in ["service-a", "service-b"] {
            let repo = root.join(name);
            std::fs::create_dir(&repo).unwrap();
            assert!(std::process::Command::new("git")
                .args(["init", "--quiet"])
                .arg(&repo)
                .status()
                .unwrap()
                .success());
        }
        let matcher = Arc::new(RwLock::new(None));
        let plan =
            derive_watcher_exclusion_plan(&root, &matcher, Some(WATCHER_EXCLUSION_LIMIT)).unwrap();
        let exclusions = watcher_exclusion_paths(&plan.selected);
        for excluded in [true, false] {
            let (tx, rx) = mpsc::channel();
            let paths = if excluded {
                exclusions.clone()
            } else {
                Vec::new()
            };
            let stream = FsEventsStream::start(
                &root,
                &paths,
                tx,
                fs::kFSEventStreamEventIdSinceNow,
                Arc::new(AtomicU64::new(unsafe { fs::FSEventsGetCurrentEventId() })),
            )
            .unwrap();
            thread::sleep(Duration::from_millis(100));
            let _ = rx.try_iter().count();
            for name in ["service-a", "service-b"] {
                let git = root.join(name).join(".git");
                for index in 0..64 {
                    std::fs::write(git.join(format!("churn-{index}")), "churn").unwrap();
                }
            }
            let source = root.join("service-a/source.rs");
            std::fs::write(&source, "fn visible() {}\n").unwrap();
            thread::sleep(Duration::from_millis(500));
            let events = rx.try_iter().map(Result::unwrap).collect::<Vec<_>>();
            let git_events = events
                .iter()
                .flat_map(|event| &event.paths)
                .filter(|path| path.components().any(|part| part.as_os_str() == ".git"))
                .count();
            assert!(
                events.iter().any(|event| event.paths.contains(&source)),
                "source-event control missing: {events:?}"
            );
            if excluded {
                assert_eq!(git_events, 0, "metadata reached FSEvents: {events:?}");
            } else {
                assert!(git_events > 0, "unexcluded control saw no metadata churn");
            }
            drop(stream);
        }
    }

    /// The install burst that drove a fleet worktree into repeated watcher
    /// overflow, measured live: a `bun install` into
    /// `packages/plugin/node_modules` must deliver nothing, and the control
    /// shows the same churn is delivered when that path holds no slot.
    #[test]
    #[ignore = "requires a live macOS FSEvents service"]
    fn nested_node_modules_install_burst_never_reaches_the_stream() {
        let (_container, root) = specimen_typescript_worktree();
        let nested = root.join("packages/plugin/node_modules");
        let mut builder = GitignoreBuilder::new(&root);
        builder.add(root.join(".gitignore"));
        let matcher = Arc::new(RwLock::new(Some(Arc::new(builder.build().unwrap().into()))));
        let plan =
            derive_watcher_exclusion_plan(&root, &matcher, Some(WATCHER_EXCLUSION_LIMIT)).unwrap();
        let exclusion_paths = watcher_exclusion_paths(&plan.selected);

        let (tx, rx) = mpsc::channel();
        let stream = FsEventsStream::start(
            &root,
            &exclusion_paths,
            tx,
            fs::kFSEventStreamEventIdSinceNow,
            Arc::new(AtomicU64::new(unsafe { fs::FSEventsGetCurrentEventId() })),
        )
        .unwrap();
        thread::sleep(Duration::from_millis(100));
        let _startup_events = rx.try_iter().count();
        for index in 0..200 {
            std::fs::write(nested.join(format!("module-{index}.js")), b"export {};\n").unwrap();
        }
        thread::sleep(Duration::from_millis(500));
        let excluded_events = count_events_under(&rx, &nested).unwrap();
        drop(stream);
        assert_eq!(
            excluded_events, 0,
            "the install burst reached the raw stream; installed exclusions: {exclusion_paths:?}"
        );
        assert!(
            exclusion_paths.contains(&nested),
            "the directory that floods holds no slot: {exclusion_paths:?}"
        );

        // Same churn, same fixture, one slot removed: if this stream were also
        // silent the zero above would be measuring a quiet directory instead of
        // the exclusion.
        let control_exclusions = exclusion_paths
            .into_iter()
            .filter(|path| path != &nested)
            .collect::<Vec<_>>();
        let (tx, rx) = mpsc::channel();
        let stream = FsEventsStream::start(
            &root,
            &control_exclusions,
            tx,
            fs::kFSEventStreamEventIdSinceNow,
            Arc::new(AtomicU64::new(unsafe { fs::FSEventsGetCurrentEventId() })),
        )
        .unwrap();
        thread::sleep(Duration::from_millis(100));
        let _startup_events = rx.try_iter().count();
        for index in 200..400 {
            std::fs::write(nested.join(format!("module-{index}.js")), b"export {};\n").unwrap();
        }
        thread::sleep(Duration::from_millis(500));
        let control_events = count_events_under(&rx, &nested).unwrap();
        drop(stream);
        assert!(
            control_events > 0,
            "the unexcluded control stream saw no churn at all"
        );
    }
}
