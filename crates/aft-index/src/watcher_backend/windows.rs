use std::collections::BTreeSet;
use std::ffi::{c_void, OsStr, OsString};
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use notify::event::{CreateKind, Flag, ModifyKind, RemoveKind, RenameMode};
use notify::{Event, EventKind};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_INVALID_PARAMETER, ERROR_NOTIFY_ENUM_DIR,
    ERROR_OPERATION_ABORTED, HANDLE, INVALID_HANDLE_VALUE, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadDirectoryChangesW, FILE_ACTION_ADDED, FILE_ACTION_MODIFIED,
    FILE_ACTION_REMOVED, FILE_ACTION_RENAMED_NEW_NAME, FILE_ACTION_RENAMED_OLD_NAME,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY,
    FILE_NOTIFY_CHANGE_ATTRIBUTES, FILE_NOTIFY_CHANGE_CREATION, FILE_NOTIFY_CHANGE_DIR_NAME,
    FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SECURITY,
    FILE_NOTIFY_CHANGE_SIZE, FILE_NOTIFY_INFORMATION, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::{
    CancelIoEx, CreateIoCompletionPort, GetQueuedCompletionStatus, PostQueuedCompletionStatus,
    OVERLAPPED,
};

use crate::watcher_filter::SharedGitignore;

// parcel-watcher starts at 1 MiB (`src/windows/WindowsBackend.cc:8-10,
// 70-80` in the snapshot cited by watcher-backends-reference.md). This is the
// larger reference allocation and gives an ignored build burst room while the
// filter thread drains it.
#[cfg(not(test))]
const WINDOWS_BUFFER_SIZE: usize = 1024 * 1024;
// The native overflow test deliberately constrains the kernel buffer.
#[cfg(test)]
const WINDOWS_BUFFER_SIZE: usize = 256;
const WINDOWS_NETWORK_BUFFER_SIZE: usize = 64 * 1024;
const COMPLETION_POLL_INTERVAL_MS: u32 = 50;
const SHUTDOWN_COMPLETION_KEY: usize = usize::MAX;
const NOTIFY_FILTER: u32 = FILE_NOTIFY_CHANGE_FILE_NAME
    | FILE_NOTIFY_CHANGE_DIR_NAME
    | FILE_NOTIFY_CHANGE_ATTRIBUTES
    | FILE_NOTIFY_CHANGE_SIZE
    | FILE_NOTIFY_CHANGE_LAST_WRITE
    | FILE_NOTIFY_CHANGE_CREATION
    | FILE_NOTIFY_CHANGE_SECURITY;

/// Owned I/O completion port handle, closed exactly once when the last owner
/// drops it.
///
/// Both the watcher and its completion thread hold an `Arc` to the port. The
/// completion thread can exit on its own (the event receiver went away, or a
/// read failed) while the watcher is still alive, and the watcher's `Drop`
/// then posts a shutdown packet to the port. If the thread closed the raw
/// handle on exit, that post would target a stale handle value that Windows
/// may already have handed to an unrelated completion port, such as the one
/// backing a tokio runtime's I/O driver. mio reports a packet with a null
/// OVERLAPPED as an event whose token is the completion key, and tokio turns
/// that token into a pointer; with the shutdown key (`usize::MAX`) this is a
/// dereference of address 0xffff_ffff_ffff_ffff and aborts the process.
/// Shared ownership guarantees the handle stays open for as long as anyone
/// can still post to it.
struct CompletionPort {
    handle: HANDLE,
}

// The completion port is a kernel object designed for concurrent use from
// multiple threads; the wrapper only closes it once, on final drop.
unsafe impl Send for CompletionPort {}
unsafe impl Sync for CompletionPort {}

impl CompletionPort {
    fn create() -> notify::Result<Arc<Self>> {
        let handle = unsafe { CreateIoCompletionPort(INVALID_HANDLE_VALUE, ptr::null_mut(), 0, 1) };
        if handle.is_null() {
            Err(last_notify_error())
        } else {
            Ok(Arc::new(Self { handle }))
        }
    }

    fn raw(&self) -> HANDLE {
        self.handle
    }
}

impl Drop for CompletionPort {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.handle);
        }
    }
}

#[doc(hidden)]
pub struct ProjectWatcher {
    shutdown: Arc<AtomicBool>,
    completion_port: Arc<CompletionPort>,
    join: Option<JoinHandle<()>>,
}

impl ProjectWatcher {
    pub(crate) fn create(
        root: PathBuf,
        extra_watch_paths: Vec<PathBuf>,
        tx: impl Into<crate::watcher_filter::RawEventSender>,
        _matcher: SharedGitignore,
        matcher_generation: Arc<AtomicU64>,
    ) -> notify::Result<Self> {
        let tx = tx.into();
        let root = std::fs::canonicalize(&root).unwrap_or(root);
        tx.set_attachment_root(&root);
        // The handle setup belongs to the matcher state visible at this point.
        // Capture it before spawning: a bump before the backend's first
        // instruction must be observed as new work, not mistaken for the state
        // used to create the watch.
        let observed_generation = matcher_generation.load(Ordering::Acquire);
        let counters = crate::watcher_backend::counters::watcher_counters_for_root(&root);
        counters.set_backend_exclusions(observed_generation, Vec::new(), Vec::new());
        let targets = project_watch_targets(&root, extra_watch_paths);
        Self::start(
            root,
            targets,
            WINDOWS_BUFFER_SIZE,
            tx,
            matcher_generation,
            observed_generation,
            counters,
        )
    }

    /// Spawns the completion thread for `targets` and waits until every
    /// directory read is submitted. `root` names the watch in logs and in the
    /// rescan event sent after a buffer overflow.
    fn start(
        root: PathBuf,
        targets: Vec<WatchTarget>,
        buffer_size: usize,
        tx: impl Into<crate::watcher_filter::RawEventSender>,
        matcher_generation: Arc<AtomicU64>,
        observed_generation: u64,
        counters: Arc<crate::watcher_backend::counters::WatcherCounters>,
    ) -> notify::Result<Self> {
        let tx = tx.into();
        let completion_port = CompletionPort::create()?;
        let thread_port = Arc::clone(&completion_port);
        let shutdown = Arc::new(AtomicBool::new(false));
        let thread_shutdown = Arc::clone(&shutdown);
        let native_exit = {
            let shutdown = Arc::clone(&shutdown);
            let port = Arc::clone(&completion_port);
            tx.register_native_stop(move || request_stop(&shutdown, &port))
        };
        let thread_counters = Arc::clone(&counters);
        let thread_observed_generation = Arc::new(AtomicU64::new(observed_generation));
        let observed_generation_for_thread = Arc::clone(&thread_observed_generation);
        let (start_tx, start_rx) = mpsc::sync_channel(1);

        let join = match thread::Builder::new()
            .name("aft-windows-rdcw".to_string())
            .spawn(move || {
                let _native_exit = native_exit;
                pause_backend_start_for_test(&thread_shutdown);
                let result = run_completion_loop(
                    thread_port.raw(),
                    root,
                    targets,
                    buffer_size,
                    tx,
                    thread_shutdown,
                    matcher_generation,
                    observed_generation,
                    observed_generation_for_thread,
                    thread_counters,
                    start_tx,
                );
                if let Err(error) = result {
                    tracing::warn!(error = %error, "Windows watcher stopped");
                }
                // Deliberately not closing the port here: the watcher may
                // still post its shutdown packet to it. The handle closes
                // when the last `Arc<CompletionPort>` drops.
                drop(thread_port);
            }) {
            Ok(join) => join,
            Err(error) => return Err(notify::Error::io(error)),
        };

        match start_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                shutdown,
                completion_port,
                join: Some(join),
            }),
            Ok(Err(error)) => {
                let _ = join.join();
                Err(error)
            }
            Err(error) => {
                let _ = join.join();
                Err(notify::Error::generic(&format!(
                    "Windows watcher startup channel disconnected: {error}"
                )))
            }
        }
    }
}

fn request_stop(shutdown: &AtomicBool, port: &CompletionPort) {
    if !shutdown.swap(true, Ordering::AcqRel) {
        // The owned port remains open even if the completion thread exited.
        unsafe {
            PostQueuedCompletionStatus(port.raw(), 0, SHUTDOWN_COMPLETION_KEY, ptr::null());
        }
    }
}

impl Drop for ProjectWatcher {
    fn drop(&mut self) {
        request_stop(&self.shutdown, &self.completion_port);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

/// Change notifications for one directory and its immediate children, for
/// watches that follow a single directory around (the config-file watch).
/// `watch` replaces the watched directory; `unwatch` stops it whatever path it
/// names, as on the macOS backend.
///
/// It runs on the same completion-port loop as [`ProjectWatcher`] rather than
/// on notify's Windows watcher. notify 8 stops a read by cancelling it and
/// closing the directory handle, then waits in an alertable state for the
/// read's completion routine. A read that had already completed with changes
/// runs that routine anyway, and it re-arms `ReadDirectoryChangesW` on the
/// closed handle value. When another thread has just been handed that same
/// value for a synchronous handle, the re-armed read blocks in the kernel on
/// that handle, and every later call on it by its owner waits behind it. Here
/// a read that completes during shutdown may still be re-armed, but on the
/// watch's own open handle: the loop cancels and drains every pending read
/// before any handle is closed.
#[doc(hidden)]
pub struct DirectoryWatcher {
    sender: crate::watcher_filter::RawEventSender,
    watcher: Option<ProjectWatcher>,
}

impl DirectoryWatcher {
    #[doc(hidden)]
    pub fn new(
        sender: impl Into<crate::watcher_filter::RawEventSender>,
        _counters: Arc<crate::watcher_backend::counters::WatcherCounters>,
    ) -> Self {
        Self {
            sender: sender.into(),
            watcher: None,
        }
    }

    #[doc(hidden)]
    pub fn watch(&mut self, path: &Path, mode: notify::RecursiveMode) -> notify::Result<()> {
        debug_assert_eq!(mode, notify::RecursiveMode::NonRecursive);
        // Stop the previous directory first: its thread and handle end here.
        self.watcher = None;
        // Event paths are built from this spelling, as notify built them from
        // the path it was given.
        let directory = path.to_path_buf();
        // These watches see only one directory's entries, so a much smaller
        // buffer than the project watch's suffices; the network limit is
        // the largest size every filesystem accepts. Test builds use the
        // same size: the tiny test value of `WINDOWS_BUFFER_SIZE` exists to
        // force overflows in the project watch, and here it would turn one
        // SQLite commit's few events into an overflow rescan, which the
        // callgraph readiness watch does not treat as a readiness hint.
        self.watcher = Some(ProjectWatcher::start(
            directory.clone(),
            vec![(directory, None, false)],
            WINDOWS_NETWORK_BUFFER_SIZE,
            self.sender.clone(),
            // No ignore rules apply here, so the generation never moves, and
            // the counters stay private: they must not overwrite the project
            // watcher's backend state for the same root.
            Arc::new(AtomicU64::new(0)),
            0,
            Arc::new(crate::watcher_backend::counters::WatcherCounters::default()),
        )?);
        Ok(())
    }

    #[doc(hidden)]
    pub fn unwatch(&mut self, _path: &Path) -> notify::Result<()> {
        self.watcher = None;
        Ok(())
    }
}

struct DirectoryWatch {
    directory: PathBuf,
    exact_file: Option<PathBuf>,
    recursive: bool,
    handle: HANDLE,
    buffer: super::notification_buffer::NotificationBuffer,
    completed_buffer: super::notification_buffer::NotificationBuffer,
    overlapped: Box<OVERLAPPED>,
    pending: bool,
}

// The handle and its pinned buffer are used only by the completion thread.
unsafe impl Send for DirectoryWatch {}

impl DirectoryWatch {
    fn open(
        directory: PathBuf,
        exact_file: Option<PathBuf>,
        recursive: bool,
        buffer_size: usize,
        completion_port: HANDLE,
        completion_key: usize,
    ) -> notify::Result<Self> {
        let encoded_path = directory
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>();
        let handle = unsafe {
            CreateFileW(
                encoded_path.as_ptr(),
                FILE_LIST_DIRECTORY,
                FILE_SHARE_READ | FILE_SHARE_DELETE | FILE_SHARE_WRITE,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(last_notify_error().add_path(directory));
        }

        let associated =
            unsafe { CreateIoCompletionPort(handle, completion_port, completion_key, 0) };
        if associated.is_null() {
            let error = last_notify_error().add_path(directory.clone());
            unsafe {
                CloseHandle(handle);
            }
            return Err(error);
        }

        Ok(Self {
            directory,
            exact_file,
            recursive,
            handle,
            buffer: super::notification_buffer::NotificationBuffer::new(buffer_size),
            completed_buffer: super::notification_buffer::NotificationBuffer::new(buffer_size),
            overlapped: Box::new(OVERLAPPED::default()),
            pending: false,
        })
    }

    fn submit(&mut self) -> notify::Result<()> {
        *self.overlapped = OVERLAPPED::default();
        match self.submit_current_buffer() {
            Ok(()) => {
                self.pending = true;
                Ok(())
            }
            Err(error)
                if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32)
                    && self.buffer.len() > WINDOWS_NETWORK_BUFFER_SIZE =>
            {
                // Windows rejects buffers larger than 64 KiB for network
                // handles. parcel-watcher uses the same 64 KiB retry floor.
                self.buffer.resize(WINDOWS_NETWORK_BUFFER_SIZE);
                *self.overlapped = OVERLAPPED::default();
                self.submit_current_buffer().map_err(notify::Error::io)?;
                self.pending = true;
                Ok(())
            }
            Err(error) => Err(notify::Error::io(error).add_path(self.directory.clone())),
        }
    }

    fn submit_current_buffer(&mut self) -> io::Result<()> {
        let accepted = unsafe {
            ReadDirectoryChangesW(
                self.handle,
                self.buffer.as_mut_ptr().cast::<c_void>(),
                self.buffer.len() as u32,
                i32::from(self.recursive),
                NOTIFY_FILTER,
                ptr::null_mut(),
                self.overlapped.as_mut(),
                None,
            )
        };
        if accepted == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

impl Drop for DirectoryWatch {
    fn drop(&mut self) {
        debug_assert!(!self.pending, "dropping a pending directory read");
        unsafe {
            CloseHandle(self.handle);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_completion_loop(
    completion_port: HANDLE,
    root: PathBuf,
    targets: Vec<WatchTarget>,
    buffer_size: usize,
    tx: crate::watcher_filter::RawEventSender,
    shutdown: Arc<AtomicBool>,
    matcher_generation: Arc<AtomicU64>,
    mut observed_generation: u64,
    observed_generation_out: Arc<AtomicU64>,
    counters: Arc<crate::watcher_backend::counters::WatcherCounters>,
    start_tx: mpsc::SyncSender<notify::Result<()>>,
) -> notify::Result<()> {
    let mut watches = match open_watches(completion_port, targets, buffer_size) {
        Ok(watches) => watches,
        Err(error) => {
            let _ = start_tx.send(Err(error));
            return Ok(());
        }
    };
    for watch in &mut watches {
        if let Err(error) = watch.submit() {
            cancel_and_drain(completion_port, &mut watches);
            let _ = start_tx.send(Err(error));
            return Ok(());
        }
    }
    let git_directory = root.join(".git");
    counters.bash_flush.set_marker_directory(
        if std::fs::symlink_metadata(&git_directory).is_ok_and(|metadata| metadata.is_dir()) {
            git_directory
        } else {
            root.clone()
        },
    );
    if start_tx.send(Ok(())).is_err() {
        cancel_and_drain(completion_port, &mut watches);
        return Ok(());
    }

    pause_completion_drain_for_test(&shutdown);
    let measure_drain =
        std::env::var_os("AFT_WINDOWS_WATCHER_DRAIN_METRICS").as_deref() == Some(OsStr::new("1"));
    let mut drain_stats = DrainStats::new(measure_drain);
    let mut loop_result = Ok(());
    while !shutdown.load(Ordering::Acquire) {
        let generation = matcher_generation.load(Ordering::Acquire);
        if generation != observed_generation {
            observed_generation = generation;
            observed_generation_out.store(generation, Ordering::Release);
            counters.set_backend_exclusions(generation, Vec::new(), Vec::new());
        }

        let Some(completion) = wait_for_completion(completion_port)? else {
            continue;
        };
        if completion.key == SHUTDOWN_COMPLETION_KEY && completion.overlapped.is_null() {
            break;
        }
        let Some(watch_index) = completion.key.checked_sub(1) else {
            loop_result = Err(notify::Error::generic(
                "Windows watcher received an invalid completion key",
            ));
            break;
        };
        let Some(watch) = watches.get_mut(watch_index) else {
            loop_result = Err(notify::Error::generic(
                "Windows watcher completion key was outside its watch set",
            ));
            break;
        };
        if !ptr::eq(completion.overlapped, watch.overlapped.as_mut()) {
            loop_result = Err(notify::Error::generic(
                "Windows watcher completion referenced an unknown request",
            ));
            break;
        }
        watch.pending = false;
        let drain_started = Instant::now();

        let buffer_overflow = completion.error == Some(ERROR_NOTIFY_ENUM_DIR)
            || (completion.error.is_none() && completion.bytes_transferred == 0);
        if let Some(error) = completion.error {
            if error == ERROR_OPERATION_ABORTED {
                if !shutdown.load(Ordering::Acquire) {
                    loop_result = Err(os_notify_error(error).add_path(watch.directory.clone()));
                }
                break;
            }
            if !buffer_overflow {
                loop_result = Err(os_notify_error(error).add_path(watch.directory.clone()));
                break;
            }
        }

        let byte_count = if buffer_overflow {
            0
        } else {
            let byte_count = completion.bytes_transferred as usize;
            if byte_count > watch.buffer.len() {
                loop_result = Err(notify::Error::generic(
                    "ReadDirectoryChangesW returned more bytes than its buffer",
                ));
                break;
            }
            watch.buffer.complete_into(&mut watch.completed_buffer);
            byte_count
        };

        // Rearm before translating or filtering the completed batch. Windows
        // cannot exclude target/ at the API, so this bounds the interval in
        // which another ignored burst can overrun the kernel buffer.
        if let Err(error) = watch.submit() {
            loop_result = Err(error);
            break;
        }

        let events = if buffer_overflow {
            vec![buffer_overflow_event(&root)]
        } else {
            match translate_buffer(
                &watch.completed_buffer.as_bytes()[..byte_count],
                &watch.directory,
                watch.exact_file.as_deref(),
            ) {
                Ok(events) => events,
                Err(error) => {
                    loop_result = Err(error);
                    break;
                }
            }
        };
        let event_count = events.len();
        for event in events {
            if tx.send(Ok(event)).is_err() {
                loop_result = Ok(());
                shutdown.store(true, Ordering::Release);
                break;
            }
        }
        drain_stats.note(drain_started.elapsed(), event_count, &root);
    }

    cancel_and_drain(completion_port, &mut watches);
    drain_stats.log(&root);
    if let Err(error) = &loop_result {
        tx.send_terminal_error(notify::Error::generic(&error.to_string()));
    }
    loop_result
}

/// A directory to read changes from: the directory, the one file in it that
/// matters (`None` for all of them), and whether its subtree is included.
type WatchTarget = (PathBuf, Option<PathBuf>, bool);

/// The project root recursively, plus each extra path outside it
/// non-recursively: a directory itself, or a file through its parent directory.
///
/// The read on the root already reports everything below it, ignored or not,
/// so a second handle there would add nothing. It would do harm: Windows
/// refuses to rename a folder while anyone has a folder below it open, even
/// with delete sharing. With a handle in `.git/refs`, `.git` could not be moved
/// away for as long as the project was watched.
fn project_watch_targets(root: &Path, extra_watch_paths: Vec<PathBuf>) -> Vec<WatchTarget> {
    let mut targets = vec![(root.to_path_buf(), None, true)];
    let mut seen = BTreeSet::new();
    seen.insert((root.to_path_buf(), None));

    for path in extra_watch_paths {
        if !path.exists() {
            continue;
        }
        let path = std::fs::canonicalize(&path).unwrap_or(path);
        let (directory, exact_file, recursive) = if path.is_dir() {
            (path, None, false)
        } else {
            let Some(parent) = path.parent() else {
                continue;
            };
            (parent.to_path_buf(), Some(path), false)
        };
        // Both are resolved, so a link that leads out of the root, which the
        // recursive read does not follow, keeps a watch of its own.
        if directory.starts_with(root) {
            continue;
        }
        if seen.insert((directory.clone(), exact_file.clone())) {
            targets.push((directory, exact_file, recursive));
        }
    }
    targets
}

fn open_watches(
    completion_port: HANDLE,
    targets: Vec<WatchTarget>,
    buffer_size: usize,
) -> notify::Result<Vec<DirectoryWatch>> {
    targets
        .into_iter()
        .enumerate()
        .map(|(index, (directory, exact_file, recursive))| {
            DirectoryWatch::open(
                directory,
                exact_file,
                recursive,
                buffer_size,
                completion_port,
                index + 1,
            )
        })
        .collect()
}

struct Completion {
    bytes_transferred: u32,
    key: usize,
    overlapped: *mut OVERLAPPED,
    error: Option<u32>,
}

fn wait_for_completion(completion_port: HANDLE) -> notify::Result<Option<Completion>> {
    let mut bytes_transferred = 0u32;
    let mut key = 0usize;
    let mut overlapped = ptr::null_mut();
    let completed = unsafe {
        GetQueuedCompletionStatus(
            completion_port,
            &mut bytes_transferred,
            &mut key,
            &mut overlapped,
            COMPLETION_POLL_INTERVAL_MS,
        )
    };
    if completed != 0 {
        return Ok(Some(Completion {
            bytes_transferred,
            key,
            overlapped,
            error: None,
        }));
    }

    let error = unsafe { GetLastError() };
    if overlapped.is_null() && error == WAIT_TIMEOUT {
        return Ok(None);
    }
    if overlapped.is_null() {
        return Err(os_notify_error(error));
    }
    Ok(Some(Completion {
        bytes_transferred,
        key,
        overlapped,
        error: Some(error),
    }))
}

fn cancel_and_drain(completion_port: HANDLE, watches: &mut [DirectoryWatch]) {
    let mut remaining = 0usize;
    for watch in watches.iter_mut().filter(|watch| watch.pending) {
        remaining += 1;
        unsafe {
            CancelIoEx(watch.handle, ptr::null());
        }
    }

    while remaining > 0 {
        let mut bytes_transferred = 0u32;
        let mut key = 0usize;
        let mut overlapped = ptr::null_mut();
        unsafe {
            GetQueuedCompletionStatus(
                completion_port,
                &mut bytes_transferred,
                &mut key,
                &mut overlapped,
                u32::MAX,
            );
        }
        if overlapped.is_null() || key == SHUTDOWN_COMPLETION_KEY {
            continue;
        }
        if let Some(watch) = key.checked_sub(1).and_then(|index| watches.get_mut(index)) {
            if watch.pending && ptr::eq(overlapped, watch.overlapped.as_mut()) {
                watch.pending = false;
                remaining -= 1;
            }
        }
    }
}

fn translate_buffer(
    buffer: &[u8],
    directory: &Path,
    exact_file: Option<&Path>,
) -> notify::Result<Vec<Event>> {
    let mut events = Vec::new();
    let mut offset = 0usize;
    let filename_offset = std::mem::offset_of!(FILE_NOTIFY_INFORMATION, FileName);

    loop {
        if offset + filename_offset > buffer.len() {
            return Err(notify::Error::generic(
                "ReadDirectoryChangesW returned a truncated notification header",
            ));
        }
        // Decode the wire fields, not a struct or u16 slice: a completion
        // slice and later record offsets need not have Rust type alignment.
        let next_entry_offset = u32::from_le_bytes(buffer[offset..offset + 4].try_into().unwrap());
        let action = u32::from_le_bytes(buffer[offset + 4..offset + 8].try_into().unwrap());
        let filename_bytes =
            u32::from_le_bytes(buffer[offset + 8..offset + 12].try_into().unwrap()) as usize;
        let filename_start = offset + filename_offset;
        let filename_end = filename_start.saturating_add(filename_bytes);
        if filename_bytes % 2 != 0 || filename_end > buffer.len() {
            return Err(notify::Error::generic(
                "ReadDirectoryChangesW returned a truncated filename",
            ));
        }
        let filename = buffer[filename_start..filename_end]
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect::<Vec<_>>();
        let path = directory.join(PathBuf::from(OsString::from_wide(&filename)));
        if exact_file.is_none_or(|expected| expected == path) {
            if let Some(kind) = event_kind(action) {
                // A directory moved from outside this watch can arrive as ADDED;
                // moves within the watch use RENAMED_NEW_NAME. Neither action
                // lists existing children, so request bounded subtree discovery.
                let directory_arrival =
                    matches!(action, FILE_ACTION_ADDED | FILE_ACTION_RENAMED_NEW_NAME)
                        && !crate::watcher_markers::is_marker_path(&path)
                        && std::fs::symlink_metadata(&path).is_ok_and(|metadata| {
                            metadata.is_dir() && !metadata.file_type().is_symlink()
                        });
                let mut event = Event::new(kind).add_path(path);
                if directory_arrival {
                    event = event.set_info(crate::watcher_filter::DIRECTORY_ARRIVAL_INFO);
                }
                events.push(event);
            }
        }

        if next_entry_offset == 0 {
            break;
        }
        let next = next_entry_offset as usize;
        if next < filename_offset || offset.saturating_add(next) >= buffer.len() {
            return Err(notify::Error::generic(
                "ReadDirectoryChangesW returned an invalid entry offset",
            ));
        }
        offset += next;
    }
    Ok(events)
}

fn event_kind(action: u32) -> Option<EventKind> {
    match action {
        FILE_ACTION_ADDED => Some(EventKind::Create(CreateKind::Any)),
        FILE_ACTION_REMOVED => Some(EventKind::Remove(RemoveKind::Any)),
        FILE_ACTION_MODIFIED => Some(EventKind::Modify(ModifyKind::Any)),
        FILE_ACTION_RENAMED_OLD_NAME => Some(EventKind::Modify(ModifyKind::Name(RenameMode::From))),
        FILE_ACTION_RENAMED_NEW_NAME => Some(EventKind::Modify(ModifyKind::Name(RenameMode::To))),
        _ => None,
    }
}

fn buffer_overflow_event(root: &Path) -> Event {
    Event::new(EventKind::Other)
        .set_flag(Flag::Rescan)
        .set_info("rescan: buffer overflow")
        .add_path(root.to_path_buf())
}

fn last_notify_error() -> notify::Error {
    notify::Error::io(io::Error::last_os_error())
}

fn os_notify_error(error: u32) -> notify::Error {
    notify::Error::io(io::Error::from_raw_os_error(error as i32))
}

#[derive(Default)]
struct DrainStats {
    completions: u64,
    events: u64,
    total_micros: u128,
    max_micros: u128,
    measure_to_stderr: bool,
}

impl DrainStats {
    fn new(measure_to_stderr: bool) -> Self {
        Self {
            measure_to_stderr,
            ..Self::default()
        }
    }

    fn note(&mut self, elapsed: Duration, event_count: usize, root: &Path) {
        let micros = elapsed.as_micros();
        self.completions += 1;
        self.events += event_count as u64;
        self.total_micros += micros;
        self.max_micros = self.max_micros.max(micros);
        if self.measure_to_stderr {
            self.emit("sample", root);
        }
    }

    fn log(&self, root: &Path) {
        let average_micros = self.average_micros();
        crate::slog_info!(
            "Windows watcher drain: root={} completions={} events={} average_us={} max_us={}",
            root.display(),
            self.completions,
            self.events,
            average_micros,
            self.max_micros
        );
    }

    fn emit(&self, label: &str, root: &Path) {
        eprintln!(
            "Windows watcher drain {label}: root={} completions={} events={} average_us={} max_us={}",
            root.display(),
            self.completions,
            self.events,
            self.average_micros(),
            self.max_micros
        );
    }

    fn average_micros(&self) -> u128 {
        if self.completions == 0 {
            0
        } else {
            self.total_micros / u128::from(self.completions)
        }
    }
}

#[cfg(test)]
static PAUSE_BACKEND_START: AtomicBool = AtomicBool::new(false);
#[cfg(test)]
static BACKEND_START_REACHED: AtomicBool = AtomicBool::new(false);
#[cfg(test)]
static PAUSE_COMPLETION_DRAIN: AtomicBool = AtomicBool::new(false);
#[cfg(test)]
static COMPLETION_DRAIN_REACHED: AtomicBool = AtomicBool::new(false);

#[cfg(test)]
fn pause_backend_start_for_test(shutdown: &AtomicBool) {
    BACKEND_START_REACHED.store(true, Ordering::Release);
    while PAUSE_BACKEND_START.load(Ordering::Acquire) && !shutdown.load(Ordering::Acquire) {
        thread::sleep(Duration::from_millis(1));
    }
}

#[cfg(not(test))]
fn pause_backend_start_for_test(_shutdown: &AtomicBool) {}

#[cfg(test)]
fn pause_completion_drain_for_test(shutdown: &AtomicBool) {
    COMPLETION_DRAIN_REACHED.store(true, Ordering::Release);
    while PAUSE_COMPLETION_DRAIN.load(Ordering::Acquire) && !shutdown.load(Ordering::Acquire) {
        thread::sleep(Duration::from_millis(1));
    }
}

#[cfg(not(test))]
fn pause_completion_drain_for_test(_shutdown: &AtomicBool) {}

#[cfg(test)]
mod tests {
    use std::sync::{Mutex, OnceLock, RwLock};

    use super::*;

    fn native_test_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    struct PauseReset;

    impl Drop for PauseReset {
        fn drop(&mut self) {
            PAUSE_BACKEND_START.store(false, Ordering::Release);
            PAUSE_COMPLETION_DRAIN.store(false, Ordering::Release);
        }
    }

    fn wait_until(flag: &AtomicBool, label: &str) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while !flag.load(Ordering::Acquire) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            flag.load(Ordering::Acquire),
            "timed out waiting for {label}"
        );
    }

    #[test]
    fn notification_parser_accepts_unaligned_utf16_and_rejects_short_headers() {
        let filename = "界😀.rs";
        let encoded = filename.encode_utf16().collect::<Vec<_>>();
        let mut bytes = vec![0xff];
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&FILE_ACTION_ADDED.to_le_bytes());
        bytes.extend_from_slice(&(encoded.len() as u32 * 2).to_le_bytes());
        for word in encoded {
            bytes.extend_from_slice(&word.to_le_bytes());
        }
        let root = Path::new(r"C:\project");
        let events = translate_buffer(&bytes[1..], root, None).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].paths, [root.join(filename)]);
        assert!(translate_buffer(&bytes[1..12], root, None).is_err());
        let mut empty = vec![0; 12];
        empty[4..8].copy_from_slice(&FILE_ACTION_ADDED.to_le_bytes());
        assert_eq!(translate_buffer(&empty, root, None).unwrap().len(), 1);
    }

    #[test]
    fn notification_parser_marks_directory_arrivals_only() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("incoming")).unwrap();
        std::fs::write(root.path().join("file.rs"), b"source").unwrap();
        std::fs::create_dir(root.path().join(".aft-flush-12-3")).unwrap();
        std::fs::create_dir(root.path().join(".aft-cookie-12-nonce")).unwrap();
        let notification = |action: u32, name: &str| {
            let filename: Vec<_> = name.encode_utf16().collect();
            let mut bytes = Vec::new();
            bytes.extend_from_slice(&0u32.to_le_bytes());
            bytes.extend_from_slice(&action.to_le_bytes());
            bytes.extend_from_slice(&(filename.len() as u32 * 2).to_le_bytes());
            for word in filename {
                bytes.extend_from_slice(&word.to_le_bytes());
            }
            translate_buffer(&bytes, root.path(), None)
                .unwrap()
                .remove(0)
        };
        for action in [FILE_ACTION_ADDED, FILE_ACTION_RENAMED_NEW_NAME] {
            let directory = notification(action, "incoming");
            assert!(!directory.need_rescan());
            assert_eq!(
                directory.info(),
                Some(crate::watcher_filter::DIRECTORY_ARRIVAL_INFO)
            );
            assert_eq!(notification(action, "file.rs").info(), None);
            assert_eq!(notification(action, ".aft-flush-12-3").info(), None);
            assert_eq!(notification(action, ".aft-cookie-12-nonce").info(), None);
        }
        assert!(!notification(FILE_ACTION_MODIFIED, "incoming").need_rescan());
    }

    /// The project's watch is asked to cover Git's `HEAD`, refs and exclude
    /// file and the project's config folder. It must report their changes
    /// without a handle in those folders, which would keep them from moving.
    #[test]
    fn extra_paths_below_the_root_are_reported_without_holding_their_folders() {
        let _lock = native_test_lock();
        let temp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(temp.path()).unwrap();
        let (root, outside) = (base.join("project"), base.join("outside"));
        let git = root.join(".git");
        let config = root.join(".cortexkit");
        for folder in [
            &git.join("refs/heads"),
            &git.join("info"),
            &config,
            &outside,
        ] {
            std::fs::create_dir_all(folder).unwrap();
        }
        let files = [
            git.join("HEAD"),
            git.join("refs").join("heads").join("main"),
            git.join("info").join("exclude"),
            config.join("aft.jsonc"),
            outside.join("ignore"),
        ];
        for file in &files {
            std::fs::write(file, b"before").unwrap();
        }
        let mut extra = files.to_vec();
        extra.extend([git.join("refs"), config.clone()]);
        let (tx, rx) = mpsc::channel();
        let watcher = ProjectWatcher::create(
            root.clone(),
            extra,
            tx,
            Arc::new(RwLock::new(None)),
            Arc::new(AtomicU64::new(1)),
        )
        .expect("watcher startup");

        let deadline = Instant::now() + Duration::from_secs(30);
        for file in &files {
            let mut seen = false;
            while !seen {
                assert!(Instant::now() < deadline, "no event for {}", file.display());
                // The small buffer of test builds can lose an event, so the
                // file changes until one arrives.
                std::fs::write(file, b"after").unwrap();
                let pause = Instant::now() + Duration::from_millis(200);
                while let Ok(event) =
                    rx.recv_timeout(pause.saturating_duration_since(Instant::now()))
                {
                    seen |= event.is_ok_and(|event: Event| event.paths.contains(file));
                }
            }
        }
        for folder in [&git, &config, &root] {
            let aside = folder.with_extension("aside");
            // A virus scanner can have a file that was just written open.
            while let Err(error) = std::fs::rename(folder, &aside) {
                assert!(
                    Instant::now() < deadline,
                    "{} is held: {error}",
                    folder.display()
                );
                thread::sleep(Duration::from_millis(20));
            }
        }
        drop(watcher);
    }

    #[test]
    fn windows_buffer_overflow_emits_exactly_one_typed_rescan() {
        let _lock = native_test_lock();
        let _reset = PauseReset;
        PAUSE_COMPLETION_DRAIN.store(true, Ordering::Release);
        COMPLETION_DRAIN_REACHED.store(false, Ordering::Release);

        let root = tempfile::tempdir().unwrap();
        let canonical_root = std::fs::canonicalize(root.path()).unwrap();
        let matcher = Arc::new(RwLock::new(None));
        let generation = Arc::new(AtomicU64::new(1));
        let shutdown = Arc::new(AtomicBool::new(false));
        let filter_shutdown = Arc::clone(&shutdown);
        let attach_matcher = Arc::clone(&matcher);
        let attach_generation = Arc::clone(&generation);
        let (dispatch_tx, dispatch_rx) = crate::watcher_filter::watcher_dispatch_channel();
        let filter_thread = thread::spawn(move || {
            crate::watcher_filter::run_watcher_thread(
                crate::watcher_filter::WatcherFilterConfig::new(canonical_root, None),
                Vec::new(),
                matcher,
                generation,
                dispatch_tx,
                filter_shutdown,
                move |root, extra_watch_paths, tx| {
                    ProjectWatcher::create(
                        root,
                        extra_watch_paths,
                        tx,
                        attach_matcher,
                        attach_generation,
                    )
                },
            );
        });
        wait_until(&COMPLETION_DRAIN_REACHED, "completion drain pause");

        for index in 0..5_000 {
            std::fs::write(
                root.path().join(format!(
                    "overflow-{index:05}-abcdefghijklmnopqrstuvwxyz0123456789.tmp"
                )),
                b"overflow",
            )
            .unwrap();
        }
        PAUSE_COMPLETION_DRAIN.store(false, Ordering::Release);

        let deadline = Instant::now() + Duration::from_secs(15);
        let mut rescans = Vec::new();
        while Instant::now() < deadline {
            match dispatch_rx.recv_timeout(Duration::from_millis(100)) {
                Ok(crate::watcher_filter::WatcherDispatchEvent::RescanRequired(reason)) => {
                    rescans.push(reason);
                    if rescans.len() > 1 {
                        break;
                    }
                }
                Ok(_) | Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
            }
            if rescans.len() == 1 {
                thread::sleep(Duration::from_millis(250));
                while let Ok(event) = dispatch_rx.try_recv() {
                    if let crate::watcher_filter::WatcherDispatchEvent::RescanRequired(reason) =
                        event
                    {
                        rescans.push(reason);
                    }
                }
                break;
            }
        }
        shutdown.store(true, Ordering::Release);
        filter_thread.join().unwrap();

        assert_eq!(
            rescans,
            vec![crate::watcher_filter::RescanReason::BufferOverflow]
        );
    }

    #[test]
    fn windows_generation_bump_before_backend_start_is_observed() {
        let _lock = native_test_lock();
        let _reset = PauseReset;
        PAUSE_BACKEND_START.store(true, Ordering::Release);
        BACKEND_START_REACHED.store(false, Ordering::Release);

        let root = tempfile::tempdir().unwrap();
        let canonical_root = std::fs::canonicalize(root.path()).unwrap();
        let counters = crate::watcher_backend::counters::watcher_counters_for_root(&canonical_root);
        let matcher = Arc::new(RwLock::new(None));
        let generation = Arc::new(AtomicU64::new(1));
        let create_generation = Arc::clone(&generation);
        let create_root = canonical_root.clone();
        let (watcher_tx, watcher_rx) = mpsc::sync_channel(1);
        let create_thread = thread::spawn(move || {
            let (tx, _rx) = mpsc::channel();
            let result =
                ProjectWatcher::create(create_root, Vec::new(), tx, matcher, create_generation);
            watcher_tx.send(result).unwrap();
        });

        wait_until(&BACKEND_START_REACHED, "backend start pause");
        generation.store(2, Ordering::Release);
        PAUSE_BACKEND_START.store(false, Ordering::Release);
        let watcher = watcher_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("watcher startup")
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(30);
        while counters.backend_exclusions().matcher_generation != 2 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(counters.backend_exclusions().matcher_generation, 2);
        drop(watcher);
        create_thread.join().unwrap();
    }

    /// The completion thread exits by itself once its event receiver is gone.
    /// The watcher is still alive at that point and will post its shutdown
    /// packet on drop, so the port handle must still be open and still be
    /// this watcher's port. A thread that closes the handle on exit fails the
    /// handle-information assertion here instead of letting `Drop` post into
    /// whatever object reused the handle value.
    #[test]
    fn completion_port_outlives_a_self_terminated_completion_thread() {
        use windows_sys::Win32::Foundation::GetHandleInformation;

        let _lock = native_test_lock();
        let root = tempfile::tempdir().unwrap();
        let canonical_root = std::fs::canonicalize(root.path()).unwrap();
        let (tx, rx) = mpsc::channel();
        let watcher = ProjectWatcher::create(
            canonical_root,
            Vec::new(),
            tx,
            Arc::new(RwLock::new(None)),
            Arc::new(AtomicU64::new(1)),
        )
        .expect("watcher startup");

        // With the receiver gone, the next delivered event makes the
        // completion loop stop and the thread return.
        drop(rx);
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut index = 0usize;
        while !watcher.join.as_ref().unwrap().is_finished() && Instant::now() < deadline {
            std::fs::write(root.path().join(format!("exit-{index}.tmp")), b"x").unwrap();
            index += 1;
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            watcher.join.as_ref().unwrap().is_finished(),
            "completion thread should stop once its receiver is dropped"
        );

        let port = watcher.completion_port.raw();
        let mut flags = 0u32;
        assert_ne!(
            unsafe { GetHandleInformation(port, &mut flags) },
            0,
            "completion port was closed while the watcher can still post to it"
        );

        // Round-trip a packet to prove the handle still names this port.
        const PROBE_KEY: usize = 0x5eed;
        assert_ne!(
            unsafe { PostQueuedCompletionStatus(port, 0, PROBE_KEY, ptr::null()) },
            0
        );
        let mut bytes = 0u32;
        let mut key = 0usize;
        let mut overlapped = ptr::null_mut();
        let dequeued =
            unsafe { GetQueuedCompletionStatus(port, &mut bytes, &mut key, &mut overlapped, 1000) };
        assert_ne!(
            dequeued, 0,
            "probe packet should be dequeued from the same port"
        );
        assert_eq!(key, PROBE_KEY);
        assert!(overlapped.is_null());

        assert_eq!(Arc::strong_count(&watcher.completion_port), 1);
        drop(watcher);
    }
}
