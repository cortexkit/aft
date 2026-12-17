//! Synchronous write intent around every AFT filesystem mutation.
//!
//! An intent is deliberately not cleared when a command fails: formatting,
//! partial writes and rollback can all change bytes before the error returns.
//! Only whoever indexes the paths may resolve it, by reading their bytes again.

use std::cell::OnceCell;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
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

/// One event in a dispatch. Listeners share resolved paths within each phase;
/// the mutation can change the filesystem between Before and After.
pub struct WriteNotification<'a> {
    changes: &'a [WriteIntent],
    resolved: &'a OnceCell<Vec<Vec<PathBuf>>>,
    index: usize,
}

impl WriteNotification<'_> {
    /// The original event, including the path spelling supplied by the caller.
    pub fn intent(&self) -> &WriteIntent {
        &self.changes[self.index]
    }

    /// Paths with canonical parents where available, for comparison to a canonical root.
    /// The first request resolves parents across both directory and file events.
    pub fn resolved_paths(&self) -> &[PathBuf] {
        &self.resolved.get_or_init(|| {
            let mut parents = ParentResolver::default();
            self.changes
                .iter()
                .map(|change| parents.resolve(change.paths()))
                .collect()
        })[self.index]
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

fn notify(
    registered: &[Weak<dyn WriteIntentListener>],
    changes: &[WriteIntent],
    phase: WritePhase,
) {
    let resolved = OnceCell::new();
    for listener in registered {
        if let Some(listener) = listener.upgrade() {
            for index in 0..changes.len() {
                let change = WriteNotification {
                    changes,
                    resolved: &resolved,
                    index,
                };
                listener.record_change(&change, phase);
            }
        }
    }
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
pub fn record_paths<'a>(paths: impl IntoIterator<Item = &'a Path>) -> IntentGuard {
    let listener_snapshot = {
        let mut registered = listeners().lock().unwrap_or_else(|e| e.into_inner());
        registered.retain(|listener| listener.strong_count() != 0);
        registered.clone()
    };
    if listener_snapshot.is_empty() {
        return IntentGuard {
            listeners: Vec::new(),
            changes: Vec::new(),
        };
    }
    let paths = paths
        .into_iter()
        .map(|path| (path, is_directory(path)))
        .collect::<Vec<_>>();
    let mut changes = paths
        .iter()
        .filter(|(_, is_dir)| *is_dir)
        .map(|(path, _)| WriteIntent::Directory(path.to_path_buf()))
        .collect::<Vec<_>>();
    let files = paths
        .iter()
        .filter(|(_, is_dir)| !*is_dir)
        .map(|(path, _)| path.to_path_buf())
        .collect::<Vec<_>>();
    if !files.is_empty() {
        changes.push(WriteIntent::Paths(files));
    }
    notify(&listener_snapshot, &changes, WritePhase::Before);
    IntentGuard {
        listeners: listener_snapshot,
        changes,
    }
}

/// Keeps concurrent reconciliation from resolving pending intent or marking
/// the watcher healthy while a filesystem mutation is still running.
#[must_use]
pub struct IntentGuard {
    listeners: Vec<Weak<dyn WriteIntentListener>>,
    changes: Vec<WriteIntent>,
}

impl Drop for IntentGuard {
    fn drop(&mut self) {
        notify(&self.listeners, &self.changes, WritePhase::After);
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
            let change = change.intent();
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
                if phase == WritePhase::After && change.intent().paths()[0].starts_with(&self.root)
                {
                    // The deleted parent falls back to the original path. The other
                    // paths already use canonical spelling.
                    assert_eq!(change.resolved_paths(), change.intent().paths());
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

        assert_eq!(callbacks.load(Ordering::Relaxed), LISTENERS * 2);
        assert_eq!(PARENT_RESOLUTIONS.with(|count| count.get()), 2);

        drop(record_paths([paths[1].as_path()]));
        assert_eq!(callbacks.load(Ordering::Relaxed), LISTENERS * 3);
        assert_eq!(PARENT_RESOLUTIONS.with(|count| count.get()), 3);
        drop(listeners);
    }
}
