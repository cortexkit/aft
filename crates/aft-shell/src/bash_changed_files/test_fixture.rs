use super::*;
use std::process::Command;

#[cfg(all(unix, feature = "test-hooks"))]
pub fn extend_marker_wait_for_test(root: &Path) {
    std::fs::write(root.join(EXTENDED_MARKER_WAIT_FILE), b"").unwrap();
}

pub fn git(root: &Path, args: &[&str]) {
    assert!(Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .status()
        .unwrap()
        .success());
}
pub fn repo() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    git(root.path(), &["init", "-q"]);
    git(
        root.path(),
        &["config", "user.email", "test@example.invalid"],
    );
    git(root.path(), &["config", "user.name", "Test"]);
    std::fs::write(root.path().join("clean.txt"), "old\n").unwrap();
    std::fs::write(root.path().join("deleted.txt"), "gone\n").unwrap();
    git(root.path(), &["add", "."]);
    git(root.path(), &["commit", "-qm", "initial"]);
    root
}
/// A watcher that gives every wait this answer at once.
#[derive(Debug)]
pub struct FlushAnswer(pub bool);
impl WatcherFlush for FlushAnswer {
    fn wait(&self, _root: &Path, _deadline: Instant) -> bool {
        self.0
    }
}

/// A path-only report of a project without a running watcher.
pub fn unwatched_capture(root: PathBuf, journal: &Arc<Journal>) -> Arc<Capture> {
    let flush = Arc::new(FlushAnswer(false));
    Capture::begin(root, journal.clone(), BashChangedFiles::List, false, flush)
}

/// Records an event as the watcher's rules would have admitted it.
pub fn event(journal: &Journal, root: &Path, name: &str, kind: notify::EventKind) {
    journal.event(&notify::Event::new(kind).add_path(root.join(name)));
}

#[cfg(feature = "test-support")]
pub fn with_capture_for_spawn<T>(capture: Option<Arc<Capture>>, spawn: impl FnOnce() -> T) -> T {
    let _capture = scope(capture);
    spawn()
}

/// Override the time allowed to capture the pre-launch Git state on the calling thread.
pub fn with_git_capture_budget<T>(budget: Duration, capture: impl FnOnce() -> T) -> T {
    struct Restore(Option<Duration>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_GIT_CAPTURE_BUDGET.set(self.0);
        }
    }
    let _restore = Restore(TEST_GIT_CAPTURE_BUDGET.replace(Some(budget)));
    capture()
}

pub const GIT_UNAVAILABLE_TEXT: &str = GIT_UNAVAILABLE;
pub const OVERFLOW_TEXT: &str = OVERFLOW;
pub const NOT_SHOWN_TEXT: &str = NOT_SHOWN;

impl Capture {
    pub fn root_for_test(&self) -> &Path {
        &self.root
    }
    pub fn journal_for_test(&self) -> &Arc<Journal> {
        &self.journal
    }

    pub fn deadline_for_test(&self) -> Option<Instant> {
        *self.call_deadline.0.lock().unwrap()
    }

    pub fn report_for_test(&self) -> &Report {
        self.finish()
    }
}
