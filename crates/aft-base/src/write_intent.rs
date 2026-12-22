//! Synchronous write intent around every AFT filesystem mutation.
//!
//! An intent is deliberately not cleared when a command fails: formatting,
//! partial writes and rollback can all change bytes before the error returns.
//! Only whoever indexes the paths may resolve it, by reading their bytes again.

use std::cell::{OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

/// Notifications bracket an AFT mutation: Before precedes any filesystem write;
/// After runs when the guard drops, after formatting or rollback even on error.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WritePhase {
    Before,
    After,
}

/// Directory operations invalidate descendants, not just one indexed path.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WriteIntent {
    Paths(Vec<PathBuf>),
    Directory(PathBuf),
}

impl WriteIntent {
    fn paths(&self) -> &[PathBuf] {
        match self {
            Self::Paths(paths) => paths,
            Self::Directory(path) => std::slice::from_ref(path),
        }
    }
}

/// Everything one mutation changes, delivered to each listener in one call per
/// phase. Listeners share resolved paths within a phase; the mutation can
/// change the filesystem between Before and After.
pub struct WriteNotification<'a> {
    changes: &'a [WriteIntent],
    resolved: &'a OnceCell<Vec<PathBuf>>,
}

impl WriteNotification<'_> {
    /// The original events, including the path spelling supplied by the caller.
    pub fn intents(&self) -> &[WriteIntent] {
        self.changes
    }

    /// Paths with canonical parents where available, for comparison to a canonical root.
    /// The first request resolves parents across all directory and file events.
    pub fn resolved_paths(&self) -> &[PathBuf] {
        self.resolved.get_or_init(|| {
            let mut parents = ParentResolver::default();
            self.changes
                .iter()
                .flat_map(|change| parents.resolve(change.paths()))
                .collect()
        })
    }
}

#[derive(Default)]
struct ParentResolver<'a>(HashMap<&'a OsStr, Option<PathBuf>>);

impl<'a> ParentResolver<'a> {
    fn resolve(&mut self, paths: &'a [PathBuf]) -> Vec<PathBuf> {
        paths
            .iter()
            .map(|path| {
                path.parent()
                    .and_then(|parent| {
                        // Key by spelling: Path equality normalizes some path components.
                        self.0
                            .entry(parent.as_os_str())
                            .or_insert_with(|| {
                                #[cfg(test)]
                                PARENT_RESOLUTIONS.with(|count| count.set(count.get() + 1));
                                std::fs::canonicalize(parent).ok()
                            })
                            .as_ref()
                    })
                    // The leaf may have been deleted, or it may itself be a symlink.
                    .map(|parent| parent.join(path.file_name().unwrap_or_default()))
                    .unwrap_or_else(|| path.clone())
            })
            .collect()
    }
}

/// Resolve paths outside a write notification (for example, a batch of watcher
/// events) with the same parent and fallback rules.
pub fn resolve_paths(paths: &[PathBuf]) -> Vec<PathBuf> {
    ParentResolver::default().resolve(paths)
}

/// The runtime uses this to invalidate trigram, semantic and callgraph data
/// under its shared revision/snapshot lock. Listeners filter paths to their
/// owning root. Callbacks must not write files, which would recurse into intent.
pub trait WriteIntentListener: Send + Sync {
    /// Called once per phase of a mutation, however many files and folders it
    /// changes, so a listener that scans can cover all of them in one scan.
    fn record_change(&self, change: &WriteNotification<'_>, phase: WritePhase);
}

fn listeners() -> &'static Mutex<Vec<Weak<dyn WriteIntentListener>>> {
    static LISTENERS: OnceLock<Mutex<Vec<Weak<dyn WriteIntentListener>>>> = OnceLock::new();
    LISTENERS.get_or_init(|| Mutex::new(Vec::new()))
}

/// Register a weak listener reference, so dropping the driver stops callbacks.
pub fn register_listener(listener: &Arc<dyn WriteIntentListener>) {
    let mut registered = listeners().lock().unwrap_or_else(|e| e.into_inner());
    registered.retain(|listener| listener.strong_count() != 0);
    registered.push(Arc::downgrade(listener));
}

fn live_listeners() -> Vec<Weak<dyn WriteIntentListener>> {
    let mut registered = listeners().lock().unwrap_or_else(|e| e.into_inner());
    registered.retain(|listener| listener.strong_count() != 0);
    registered.clone()
}

fn notify(
    registered: &[Weak<dyn WriteIntentListener>],
    changes: &[WriteIntent],
    phase: WritePhase,
) {
    if changes.is_empty() {
        return;
    }
    let resolved = OnceCell::new();
    for listener in registered {
        if let Some(listener) = listener.upgrade() {
            let change = WriteNotification {
                changes,
                resolved: &resolved,
            };
            listener.record_change(&change, phase);
        }
    }
}

/// The files a mutation in progress will report when it ends.
struct Mutation {
    files: HashSet<PathBuf>,
    reported: AtomicBool,
}

thread_local! {
    /// Mutations in progress on this thread. A command that writes several
    /// files holds one guard over all of them while the shared write helper
    /// takes another guard for each file.
    static IN_PROGRESS: RefCell<Vec<Weak<Mutation>>> = const { RefCell::new(Vec::new()) };
}

/// The mutation in progress on this thread that will report every one of
/// `files`, if there is one.
fn enclosing_mutation(files: &[&Path]) -> Option<Arc<Mutation>> {
    IN_PROGRESS.with_borrow_mut(|mutations| {
        mutations.retain(|mutation| mutation.strong_count() != 0);
        mutations.iter().filter_map(Weak::upgrade).find(|mutation| {
            !mutation.reported.load(Ordering::Acquire)
                && files.iter().all(|file| mutation.files.contains(*file))
        })
    })
}

#[cfg(test)]
thread_local! {
    static PARENT_RESOLUTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    pub static CLASSIFICATION_STATS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn is_directory(path: &Path) -> bool {
    #[cfg(any(test, feature = "test-support"))]
    CLASSIFICATION_STATS.with(|count| count.set(count.get() + 1));
    path.is_dir()
}

/// Called before the first possible filesystem mutation, not after success.
/// Directory intents invalidate the whole watcher epoch: their descendants
/// (including newly created names) cannot safely be enumerated from an index.
///
/// A guard taken while another guard on the same thread covers the same files
/// reports nothing itself: the outer guard reports every file once, after the
/// last write. Without this, a patch of N files made each listener scan N + 1
/// times.
pub fn record_paths<'a>(paths: impl IntoIterator<Item = &'a Path>) -> IntentGuard {
    let listener_snapshot = live_listeners();
    if listener_snapshot.is_empty() {
        return IntentGuard::default();
    }
    let (directories, files): (Vec<_>, Vec<_>) =
        paths.into_iter().partition(|path| is_directory(path));
    let covered_by = directories
        .is_empty()
        .then(|| enclosing_mutation(&files))
        .flatten();
    let mut changes = directories
        .into_iter()
        .map(|path| WriteIntent::Directory(path.to_path_buf()))
        .collect::<Vec<_>>();
    let files = files.into_iter().map(Path::to_path_buf).collect::<Vec<_>>();
    if covered_by.is_some() {
        return IntentGuard {
            changes: vec![WriteIntent::Paths(files)],
            covered_by,
            mutation: None,
        };
    }
    let mutation = Arc::new(Mutation {
        files: files.iter().cloned().collect(),
        reported: AtomicBool::new(false),
    });
    if !files.is_empty() {
        changes.push(WriteIntent::Paths(files));
    }
    notify(&listener_snapshot, &changes, WritePhase::Before);
    IN_PROGRESS.with_borrow_mut(|mutations| mutations.push(Arc::downgrade(&mutation)));
    IntentGuard {
        changes,
        covered_by: None,
        mutation: Some(mutation),
    }
}

/// Keeps concurrent reconciliation from resolving pending intent or marking
/// the watcher healthy while a filesystem mutation is still running. Dropping
/// it reports the final bytes, so drop it once the last write is done and
/// before slower work that writes nothing.
#[must_use]
#[derive(Default)]
pub struct IntentGuard {
    changes: Vec<WriteIntent>,
    covered_by: Option<Arc<Mutation>>,
    mutation: Option<Arc<Mutation>>,
}

impl Drop for IntentGuard {
    fn drop(&mut self) {
        if let Some(outer) = &self.covered_by {
            // The outer guard reports after this write, unless it already has.
            if !outer.reported.load(Ordering::Acquire) {
                return;
            }
        }
        if let Some(mutation) = &self.mutation {
            // Set before the listeners read the files, so a covered guard that
            // still sees `false` finished its writes before that read.
            mutation.reported.store(true, Ordering::Release);
        }
        if self.changes.is_empty() {
            return;
        }
        // Ask for the listeners again: one that registered during the mutation
        // may have read a file before it was written.
        notify(&live_listeners(), &self.changes, WritePhase::After);
    }
}

#[cfg(any(test, feature = "test-support"))]
#[cfg_attr(not(test), allow(dead_code, unused_imports))]
pub mod tests {
    use super::*;

    pub fn notify_listener(
        listener: &Arc<dyn WriteIntentListener>,
        intent: &WriteIntent,
        phase: WritePhase,
    ) {
        notify(
            &[Arc::downgrade(listener)],
            std::slice::from_ref(intent),
            phase,
        );
    }

    pub type Events = Arc<Mutex<Vec<(WriteIntent, WritePhase, Vec<u8>)>>>;
    pub struct Listener {
        pub root: PathBuf,
        pub events: Events,
    }
    impl WriteIntentListener for Listener {
        fn record_change(&self, change: &WriteNotification<'_>, phase: WritePhase) {
            for change in change.intents() {
                let paths = change.paths();
                if paths.iter().any(|path| path.starts_with(&self.root)) {
                    let bytes = paths
                        .first()
                        .and_then(|path| std::fs::read(path).ok())
                        .unwrap_or_default();
                    self.events
                        .lock()
                        .unwrap()
                        .push((change.clone(), phase, bytes));
                }
            }
        }
    }

    #[test]
    fn intent_paths_are_classified_once() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("new.rs");
        let listener: Arc<dyn WriteIntentListener> = Arc::new(Listener {
            root: root.path().to_path_buf(),
            events: Arc::new(Mutex::new(Vec::new())),
        });
        register_listener(&listener);
        CLASSIFICATION_STATS.with(|count| count.set(0));
        let guard = record_paths([path.as_path()]);
        assert_eq!(CLASSIFICATION_STATS.with(|count| count.get()), 1);
        drop(guard);
    }

    #[test]
    fn intent_resolves_each_parent_once_across_events_and_listeners() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct ResolvingListener {
            root: PathBuf,
            callbacks: Arc<AtomicUsize>,
        }

        impl WriteIntentListener for ResolvingListener {
            fn record_change(&self, change: &WriteNotification<'_>, phase: WritePhase) {
                let changed = change
                    .intents()
                    .iter()
                    .flat_map(WriteIntent::paths)
                    .cloned()
                    .collect::<Vec<_>>();
                if phase == WritePhase::After && changed[0].starts_with(&self.root) {
                    // The deleted parent falls back to the original path. The other
                    // paths already use canonical spelling.
                    assert_eq!(change.resolved_paths(), changed);
                    self.callbacks.fetch_add(1, Ordering::Relaxed);
                }
            }
        }

        const LISTENERS: usize = 150;
        let temporary = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temporary.path()).unwrap();
        let folder = root.join("folder");
        let removed = root.join("removed");
        std::fs::create_dir(&folder).unwrap();
        std::fs::create_dir(&removed).unwrap();
        let callbacks = Arc::new(AtomicUsize::new(0));
        let listeners: Vec<Arc<dyn WriteIntentListener>> = (0..LISTENERS)
            .map(|_| {
                let listener: Arc<dyn WriteIntentListener> = Arc::new(ResolvingListener {
                    root: root.clone(),
                    callbacks: Arc::clone(&callbacks),
                });
                register_listener(&listener);
                listener
            })
            .collect();

        let paths = [folder, root.join("a"), removed.join("b"), removed.join("c")];
        PARENT_RESOLUTIONS.with(|count| count.set(0));
        let guard = record_paths(paths.iter().map(PathBuf::as_path));
        assert_eq!(PARENT_RESOLUTIONS.with(|count| count.get()), 0);
        std::fs::remove_dir(&removed).unwrap();
        drop(guard);

        // One folder and three files are one mutation, so one call each.
        assert_eq!(callbacks.load(Ordering::Relaxed), LISTENERS);
        assert_eq!(PARENT_RESOLUTIONS.with(|count| count.get()), 2);

        drop(record_paths([paths[1].as_path()]));
        assert_eq!(callbacks.load(Ordering::Relaxed), LISTENERS * 2);
        assert_eq!(PARENT_RESOLUTIONS.with(|count| count.get()), 3);
        drop(listeners);
    }

    fn listen(root: &Path) -> (Arc<dyn WriteIntentListener>, Events) {
        let events = Events::default();
        let listener: Arc<dyn WriteIntentListener> = Arc::new(Listener {
            root: root.to_path_buf(),
            events: Arc::clone(&events),
        });
        register_listener(&listener);
        (listener, events)
    }

    #[test]
    fn a_batch_reports_its_files_once_after_the_last_write() {
        let root = tempfile::tempdir().unwrap();
        let files = ["a", "b"].map(|name| root.path().join(name));
        let (_listener, events) = listen(root.path());
        let batch = record_paths(files.iter().map(PathBuf::as_path));
        for file in &files {
            let each = record_paths([file.as_path()]);
            std::fs::write(file, b"new").unwrap();
            drop(each);
        }
        let whole = WriteIntent::Paths(files.to_vec());
        assert_eq!(
            *events.lock().unwrap(),
            [(whole.clone(), WritePhase::Before, Vec::new())]
        );
        drop(batch);
        assert_eq!(
            events.lock().unwrap()[1..],
            [(whole, WritePhase::After, b"new".to_vec())]
        );
    }

    #[test]
    fn a_write_the_batch_does_not_report_is_reported_by_its_own_guard() {
        let root = tempfile::tempdir().unwrap();
        let inside = root.path().join("inside");
        let other = root.path().join("other");
        let (_listener, events) = listen(root.path());
        let after = |path: &Path| {
            let wanted = WriteIntent::Paths(vec![path.to_path_buf()]);
            events
                .lock()
                .unwrap()
                .iter()
                .filter(|(intent, phase, _)| *phase == WritePhase::After && *intent == wanted)
                .count()
        };
        let batch = record_paths([inside.as_path()]);

        // A file the batch did not name.
        drop(record_paths([other.as_path()]));
        assert_eq!(after(&other), 1);

        // The same file on another thread, whose writes the batch cannot order.
        std::thread::scope(|scope| {
            scope.spawn(|| drop(record_paths([inside.as_path()])));
        });
        assert_eq!(after(&inside), 1);

        // A guard still open when the batch reports, and one taken afterwards.
        let late = record_paths([inside.as_path()]);
        drop(batch);
        assert_eq!(after(&inside), 2);
        drop(late);
        assert_eq!(after(&inside), 3);
        drop(record_paths([inside.as_path()]));
        assert_eq!(after(&inside), 4);
    }

    #[test]
    fn a_listener_registered_during_a_mutation_hears_its_end() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("file");
        let (_first, _) = listen(root.path());
        let batch = record_paths([file.as_path()]);
        let (_second, events) = listen(root.path());
        std::fs::write(&file, b"new").unwrap();
        drop(batch);
        assert_eq!(
            *events.lock().unwrap(),
            [(
                WriteIntent::Paths(vec![file]),
                WritePhase::After,
                b"new".to_vec()
            )]
        );
    }
}
