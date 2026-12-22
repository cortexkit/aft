use super::super::test_support::watchdog_fixture;
use super::*;
use crate::bash_background::persistence::work_counts;
use crate::bash_background::watchdog::run_pass;

const TASKS: usize = 8;

/// Running tasks in one registry, polled only by the passes a test runs.
struct Shells {
    _storage: tempfile::TempDir,
    registry: BgTaskRegistry,
    viewers: Arc<ShellViewers>,
    tasks: Vec<Arc<BgTask>>,
    cache: ShellSnapshotCache,
}

impl Shells {
    fn new(count: usize) -> Self {
        let storage = tempfile::tempdir().unwrap();
        let registry = BgTaskRegistry::default();
        let viewers = Arc::new(ShellViewers::default());
        registry.share_shell_viewers(&viewers);
        let tasks = (0..count)
            .map(|_| {
                let (mut metadata, paths) = watchdog_fixture(storage.path(), "viewers", false, 0);
                metadata.status = BgTaskStatus::Running;
                metadata.finished_at = None;
                metadata.duration_ms = None;
                metadata.exit_code = None;
                metadata.notify_on_completion = false;
                registry
                    .insert_rehydrated_task(metadata, paths.clone(), false)
                    .unwrap();
                let task = registry.task(&paths.task_id).unwrap();
                task.lock_state().unwrap().child_exit_observed = true;
                task
            })
            .collect();
        Self {
            _storage: storage,
            registry,
            viewers,
            tasks,
            cache: Default::default(),
        }
    }

    fn pass(&self) {
        run_pass(&self.registry, WatchdogPassCause::Tick, &mut HashMap::new());
    }

    /// File stats of `passes` watchdog passes.
    fn stats(&self, passes: usize) -> usize {
        work_counts::reset();
        for _ in 0..passes {
            self.pass();
        }
        work_counts::get().stats
    }

    fn append(&self, bytes: &[u8]) {
        use std::io::Write;
        fs::OpenOptions::new()
            .append(true)
            .open(&self.tasks[0].paths.stdout)
            .unwrap()
            .write_all(bytes)
            .unwrap();
    }

    /// The first task's output size as the shells list would read it now.
    fn read(&mut self) -> u64 {
        let snapshots = self
            .registry
            .shell_snapshots_cached(&mut self.cache, |_| true);
        let id = &self.tasks[0].task_id;
        snapshots
            .iter()
            .find(|snapshot| &snapshot.metadata.task_id == id)
            .unwrap()
            .stdout
    }
}

#[test]
fn watchdog_samples_display_output_only_while_an_app_watches() {
    const PASSES: usize = 10;
    let shells = Shells::new(TASKS);
    // Let one-time checks settle, so later passes differ only in the samples.
    shells.stats(3);
    let sampled = || {
        shells
            .tasks
            .iter()
            .filter(|task| task.shell_output.lock().unwrap().revision().is_some())
            .count()
    };

    let unwatched = shells.stats(PASSES);
    assert_eq!(sampled(), 0, "a pass sampled output nobody watches");

    let viewer = shells.viewers.watch();
    let watched = shells.stats(PASSES);
    assert_eq!(sampled(), TASKS);
    assert_eq!(watched, unwatched + PASSES * TASKS * 2);

    let second = shells.viewers.watch();
    drop(viewer);
    assert_eq!(shells.stats(PASSES), watched, "one app still watches");
    drop(second);
    assert_eq!(shells.stats(PASSES), unwatched);
}

#[test]
fn output_written_in_a_viewer_gap_shows_on_the_next_read() {
    let mut shells = Shells::new(1);
    let viewer = shells.viewers.watch();
    shells.append(b"seen");
    shells.pass();
    assert_eq!(shells.read(), 4);

    drop(viewer);
    shells.append(b" gap");
    shells.pass();
    // A direct list with nobody watching.
    assert_eq!(shells.read(), 8);

    shells.append(b" more");
    shells.pass();
    // The first frame of a new watch, before any further watchdog pass.
    let _viewer = shells.viewers.watch();
    assert_eq!(shells.read(), 13);
}

#[test]
fn direct_request_samples_again_while_another_app_watches() {
    let mut shells = Shells::new(1);
    let _viewer = shells.viewers.watch();
    shells.pass();
    assert_eq!(shells.read(), 0);
    work_counts::reset();
    shells.append(b"new");
    // The feed itself still relies on the watchdog's last pass.
    assert_eq!(shells.read(), 0);
    assert_eq!(work_counts::get().stats, 0);

    shells.viewers.expire_samples();
    assert_eq!(shells.read(), 3);
}

/// A pass stamps the files, the last viewer leaves, output arrives, and a new
/// viewer opens the list before the pass stores its stamps.
#[test]
fn stamps_begun_before_a_new_watch_are_not_current_in_it() {
    let mut shells = Shells::new(1);
    let viewer = shells.viewers.watch();
    shells.pass();
    assert_eq!(shells.read(), 0);
    let before = shells.viewers.generation();
    drop(viewer);

    let _viewer = shells.viewers.watch();
    let task = Arc::clone(&shells.tasks[0]);
    task.stamp_shell_output(&BgMode::Pipes, Some(before));
    shells.append(b"late");
    assert_eq!(shells.read(), 4);
}

#[test]
fn watched_output_wakes_the_feed_once_per_change() {
    let shells = Shells::new(1);
    let _viewer = shells.viewers.watch();
    let task = &shells.tasks[0];
    let revision = || task.shell_output.lock().unwrap().revision();
    shells.pass();
    let first = revision();
    shells.pass();
    assert_eq!(revision(), first, "an unchanged file advanced the revision");
    shells.append(b"x");
    shells.pass();
    assert_eq!(revision(), first.map(|revision| revision + 1));
}
