//! Revisioned installer state shared by the coordinator and its readers.

use parking_lot::{Condvar, Mutex};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::watch;

/// Order observations before reading user-level settings, including reads
/// prepared before a configure request enters the executor.
pub fn installer_settings_read_sequence() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

#[derive(Debug, Default, PartialEq, Eq, Clone)]
pub struct InstallerSnapshot {
    pub revision: u64,
    pub folders: Vec<PathBuf>,
    pub folders_epoch: u64,
    pub auto_install_binaries: HashSet<String>,
    pub disabled_install_binaries: HashSet<String>,
    pub path_first_binaries: HashSet<String>,
    pub inflight_by_root: HashMap<PathBuf, HashSet<String>>,
}

/// A PATH program is eligible again when its location, size or timestamp changes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PathProgram {
    pub path: PathBuf,
    size: u64,
    modified: SystemTime,
}

impl PathProgram {
    pub fn read(path: PathBuf) -> Option<Self> {
        let metadata = std::fs::metadata(&path).ok()?;
        Some(Self {
            path,
            size: metadata.len(),
            modified: metadata.modified().ok()?,
        })
    }
}

/// Identifies one bind request. Rebinding the same root issues a distinct ticket.
#[derive(Debug, Clone)]
pub struct BindTicket {
    root: PathBuf,
    request: Arc<()>,
}

#[derive(Debug, Default)]
struct State {
    snapshot: Arc<InstallerSnapshot>,
    folder_digests: HashMap<String, String>,
    pending_binds: HashMap<PathBuf, Arc<()>>,
    shutdown: bool,
}

impl State {
    fn is_pending(&self, ticket: &BindTicket) -> bool {
        self.pending_binds
            .get(&ticket.root)
            .is_some_and(|request| Arc::ptr_eq(request, &ticket.request))
    }
}

#[derive(Debug)]
struct Shared {
    state: Mutex<State>,
    bind_changed: Condvar,
    publications: watch::Sender<u64>,
    path_failures: watch::Sender<HashMap<String, PathProgram>>,
}

impl Default for Shared {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            bind_changed: Condvar::new(),
            publications: watch::channel(0).0,
            path_failures: watch::channel(HashMap::new()).0,
        }
    }
}

/// Access to installer publications and reports of failed PATH starts.
#[derive(Debug, Default, Clone)]
pub struct InstallerStateHandle {
    shared: Arc<Shared>,
}

impl InstallerStateHandle {
    pub fn failed_path_program(&self, binary: &str) -> Option<PathProgram> {
        self.shared.path_failures.borrow().get(binary).cloned()
    }

    pub fn record_path_failure(&self, binary: &str, program: PathProgram) {
        self.shared.path_failures.send_if_modified(|failures| {
            if failures.get(binary) == Some(&program) {
                return false;
            }
            failures.insert(binary.to_owned(), program);
            true
        });
    }

    pub fn subscribe_path_failures(&self) -> watch::Receiver<HashMap<String, PathProgram>> {
        self.shared.path_failures.subscribe()
    }

    pub fn snapshot(&self) -> Arc<InstallerSnapshot> {
        Arc::clone(&self.shared.state.lock().snapshot)
    }

    /// Subscribe before taking a snapshot so a concurrent publication cannot be missed.
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.shared.publications.subscribe()
    }

    /// Wait for a root's pending bind validation, including a replacement bind,
    /// without scheduling a scan or waiting for background installations.
    pub fn wait_root_validated(&self, root: &Path, deadline: Instant) -> bool {
        let mut state = self.shared.state.lock();
        while state.pending_binds.contains_key(root) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            self.shared.bind_changed.wait_for(&mut state, remaining);
        }
        true
    }

    /// Wait until the coordinator finishes or retires this request, or the caller's
    /// generation is no longer current. The generation check runs outside the lock.
    pub fn wait_settled(&self, ticket: &BindTicket, is_current: impl Fn() -> bool) {
        while is_current() {
            let mut state = self.shared.state.lock();
            if !state.is_pending(ticket) {
                return;
            }
            // Generation changes outside installer state need not signal this waiter.
            self.shared
                .bind_changed
                .wait_for(&mut state, Duration::from_millis(100));
        }
    }

    /// Supply an immutable snapshot to a consumer without running a coordinator.
    #[cfg(feature = "test-support")]
    pub fn fixed(snapshot: InstallerSnapshot) -> Self {
        Self {
            shared: Arc::new(Shared {
                state: Mutex::new(State {
                    snapshot: Arc::new(snapshot),
                    ..State::default()
                }),
                ..Shared::default()
            }),
        }
    }
}

/// Editable publication based on a single revision. Only the writer determines
/// the published revision and folder epoch; edits to those fields are ignored.
#[derive(Debug)]
pub struct InstallerStateDraft {
    base_revision: u64,
    pub snapshot: InstallerSnapshot,
    /// Currently published binary digests, keyed by server ID.
    pub folder_digests: HashMap<String, String>,
}

/// The coordinator's writer. Publish a draft before settling the bind that
/// produced it, so a woken reader can see the new state. Rebuild stale drafts
/// from the latest state rather than retrying stale results unchanged.
/// Dropping the writer also closes outstanding bind waits.
#[derive(Debug, Default)]
pub struct InstallerStateWriter {
    handle: InstallerStateHandle,
}

impl InstallerStateWriter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn handle(&self) -> InstallerStateHandle {
        self.handle.clone()
    }

    pub fn draft(&self) -> InstallerStateDraft {
        let state = self.handle.shared.state.lock();
        InstallerStateDraft {
            base_revision: state.snapshot.revision,
            snapshot: (*state.snapshot).clone(),
            folder_digests: state.folder_digests.clone(),
        }
    }

    /// Publish under one lock. Return false only for a stale draft; an unchanged
    /// draft succeeds without advancing the revision or replacing the snapshot.
    pub fn publish(&self, draft: InstallerStateDraft) -> bool {
        let mut state = self.handle.shared.state.lock();
        let current = &state.snapshot;
        if draft.base_revision != current.revision {
            return false;
        }

        let mut next = draft.snapshot;
        let folders_changed =
            next.folders != current.folders || draft.folder_digests != state.folder_digests;
        if folders_changed
            || next.auto_install_binaries != current.auto_install_binaries
            || next.disabled_install_binaries != current.disabled_install_binaries
            || next.path_first_binaries != current.path_first_binaries
            || next.inflight_by_root != current.inflight_by_root
        {
            next.revision = current.revision + 1;
            next.folders_epoch = current.folders_epoch + u64::from(folders_changed);
            let revision = next.revision;
            state.snapshot = Arc::new(next);
            state.folder_digests = draft.folder_digests;
            self.handle.shared.publications.send_replace(revision);
        }
        true
    }

    /// Start a bind, superseding any outstanding request for the same root.
    /// No new requests are accepted after shutdown.
    pub fn bind(&self, root: PathBuf) -> Option<BindTicket> {
        let shared = &self.handle.shared;
        let mut state = shared.state.lock();
        if state.shutdown {
            return None;
        }
        let request = Arc::new(());
        if state
            .pending_binds
            .insert(root.clone(), Arc::clone(&request))
            .is_some()
        {
            shared.bind_changed.notify_all();
        }
        Some(BindTicket { root, request })
    }

    /// Finish this ticket only; a completion from an old bind cannot settle a new one.
    pub fn settle(&self, ticket: &BindTicket) {
        let shared = &self.handle.shared;
        let mut state = shared.state.lock();
        if state.is_pending(ticket) {
            state.pending_binds.remove(&ticket.root);
            shared.bind_changed.notify_all();
        }
    }

    pub fn unbind(&self, root: &Path) {
        let shared = &self.handle.shared;
        if shared.state.lock().pending_binds.remove(root).is_some() {
            shared.bind_changed.notify_all();
        }
    }

    pub fn shutdown(&self) {
        let shared = &self.handle.shared;
        let mut state = shared.state.lock();
        state.shutdown = true;
        state.pending_binds.clear();
        shared.bind_changed.notify_all();
    }
}

impl Drop for InstallerStateWriter {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
    use std::thread::{self, JoinHandle};

    const WAIT_LIMIT: Duration = Duration::from_secs(30);

    #[test]
    fn default_handle_is_empty_and_independent() {
        let handle = InstallerStateHandle::default();
        let original = handle.snapshot();
        let writer = InstallerStateWriter::new();
        let mut draft = writer.draft();
        draft.snapshot.folders.push("managed".into());
        assert!(writer.publish(draft));

        assert_eq!(*original, InstallerSnapshot::default());
        assert!(Arc::ptr_eq(&original, &handle.clone().snapshot()));
    }

    #[cfg(feature = "test-support")]
    #[test]
    fn fixed_handle_preserves_supplied_snapshot() {
        let snapshot = InstallerSnapshot {
            revision: 4,
            folders: vec!["typescript-sdk".into(), "typescript-language-server".into()],
            folders_epoch: 2,
            ..InstallerSnapshot::default()
        };
        let handle = InstallerStateHandle::fixed(snapshot.clone());
        assert_eq!(*handle.snapshot(), snapshot);
    }

    #[test]
    fn publication_rejects_stale_drafts_and_tracks_binary_changes() {
        let writer = InstallerStateWriter::new();
        let handle = writer.handle();
        let mut stale = writer.draft();
        stale.snapshot.folders.push("stale".into());
        let mut fresh = writer.draft();
        fresh.snapshot.folders.push("managed".into());
        fresh
            .folder_digests
            .insert("server".into(), "digest1".into());
        assert!(writer.publish(fresh));
        assert!(!writer.publish(stale));

        let first = handle.snapshot();
        assert_eq!(first.folders, [PathBuf::from("managed")]);
        assert_eq!((first.revision, first.folders_epoch), (1, 1));
        assert!(writer.publish(writer.draft()));
        assert!(Arc::ptr_eq(&first, &handle.snapshot()));

        let mut changed_digest = writer.draft();
        changed_digest.snapshot.revision = 82;
        changed_digest.snapshot.folders_epoch = 99;
        changed_digest
            .folder_digests
            .insert("server".into(), "digest2".into());
        assert!(writer.publish(changed_digest));
        let second = handle.snapshot();
        assert_eq!(second.folders, first.folders);
        assert_eq!((second.revision, second.folders_epoch), (2, 2));

        let mut scheduled = writer.draft();
        scheduled
            .snapshot
            .auto_install_binaries
            .insert("server".into());
        scheduled
            .snapshot
            .inflight_by_root
            .insert("root".into(), HashSet::from(["server".into()]));
        assert!(writer.publish(scheduled));
        let third = handle.snapshot();
        assert!(third.auto_install_binaries.contains("server"));
        assert!(third.inflight_by_root[Path::new("root")].contains("server"));
        assert_eq!((third.revision, third.folders_epoch), (3, 2));
        assert_eq!((first.revision, first.folders_epoch), (1, 1));
    }

    #[test]
    fn wait_ends_on_settlement_supersession_unbind_or_shutdown() {
        let writer = InstallerStateWriter::new();
        let root = PathBuf::from("root");
        let first = writer.bind(root.clone()).unwrap();
        let first_wait = start_wait(&writer, first.clone(), || true);
        let second = writer.bind(root.clone()).unwrap();
        finish_wait(first_wait);

        let second_wait = start_wait(&writer, second.clone(), || true);
        writer.settle(&first);
        assert_eq!(
            second_wait.0.recv_timeout(Duration::from_millis(25)),
            Err(RecvTimeoutError::Timeout)
        );
        writer.settle(&second);
        finish_wait(second_wait);

        let third_wait = start_wait(&writer, writer.bind(root.clone()).unwrap(), || true);
        writer.unbind(&root);
        finish_wait(third_wait);

        let last_wait = start_wait(&writer, writer.bind(root.clone()).unwrap(), || true);
        writer.shutdown();
        finish_wait(last_wait);
        assert!(writer.bind(root).is_none());
    }

    #[test]
    fn wait_rechecks_current_without_a_writer_notification() {
        let writer = InstallerStateWriter::new();
        let current = Arc::new(AtomicBool::new(true));
        let waiter_current = Arc::clone(&current);
        let wait = start_wait(&writer, writer.bind("root".into()).unwrap(), move || {
            waiter_current.load(Ordering::Acquire)
        });
        current.store(false, Ordering::Release);
        finish_wait(wait);
    }

    fn start_wait(
        writer: &InstallerStateWriter,
        ticket: BindTicket,
        current: impl Fn() -> bool + Send + 'static,
    ) -> (Receiver<()>, JoinHandle<()>) {
        let handle = writer.handle();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let thread = thread::spawn(move || {
            let entered = std::cell::Cell::new(Some(entered_tx));
            handle.wait_settled(&ticket, || {
                let result = current();
                if let Some(entered_tx) = entered.take() {
                    entered_tx.send(()).unwrap();
                }
                result
            });
            done_tx.send(()).unwrap();
        });
        entered_rx.recv_timeout(WAIT_LIMIT).expect("wait entered");
        (done_rx, thread)
    }

    fn finish_wait((done, thread): (Receiver<()>, JoinHandle<()>)) {
        done.recv_timeout(WAIT_LIMIT).expect("wait finished");
        thread.join().unwrap();
    }
}
