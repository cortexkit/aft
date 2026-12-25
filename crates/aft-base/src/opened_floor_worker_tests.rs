use super::*;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

const WATCHDOG: Duration = Duration::from_secs(15);
type Build = Box<dyn FnOnce(&Roots, Duration, &AtomicBool) -> Index + Send>;

/// Walk with limits no test folder reaches.
fn walk(roots: &Roots) -> Index {
    walk_entries(roots, WALK_ENTRY_LIMIT)
}

fn walk_entries(roots: &Roots, entry_limit: usize) -> Index {
    Index::build(roots, entry_limit, WATCHDOG, &AtomicBool::new(false))
}

// Gate the real worker just before walking and just after publishing. The
// opener tests can then observe a wait while no build is able to complete.
struct Harness {
    worker: Arc<IndexWorker>,
    started: Receiver<(Roots, Duration)>,
    build: Sender<Build>,
    published: Receiver<()>,
    resume: Sender<()>,
}

impl Harness {
    fn started(&self) -> Roots {
        self.started_with_limit().0
    }

    fn started_with_limit(&self) -> (Roots, Duration) {
        self.started
            .recv_timeout(WATCHDOG)
            .expect("walk did not start")
    }

    fn finish(&self, entry_limit: usize) {
        self.finish_with(move |roots, _| walk_entries(roots, entry_limit));
    }

    /// Finish the walk that started with a result made from its roots and
    /// time limit.
    fn finish_with(&self, build: impl FnOnce(&Roots, Duration) -> Index + Send + 'static) {
        self.send(Box::new(move |roots, limit, _| build(roots, limit)));
        self.published();
    }

    fn send(&self, build: Build) {
        self.build
            .send(build)
            .ok()
            .expect("worker stopped before the walk");
    }

    /// Finish a walk that fails for `reason` after finding what is there.
    fn fail(&self, reason: WalkStop) {
        self.finish_with(move |roots, _| Index {
            stopped: Some(reason),
            ..walk(roots)
        });
    }

    /// Let the worker go on after a publish and walk again without a pause.
    /// Returns the time limit of the new walk.
    fn walk_again(&self) -> Duration {
        self.worker.state.lock().next_build = Some(Instant::now());
        self.resume.send(()).unwrap();
        self.started_with_limit().1
    }

    /// Judge a file without waiting for any walk.
    fn check_now(&self, path: &Path, metadata: &Metadata) -> io::Result<()> {
        self.worker.check(path, metadata, Some(Instant::now()))
    }

    fn published(&self) {
        self.published
            .recv_timeout(WATCHDOG)
            .expect("walk did not publish");
    }

    fn wait_for_open(&self) {
        let mut state = self.worker.state.lock();
        let deadline = Instant::now() + WATCHDOG;
        while state.waiting_opens == 0 {
            assert!(
                !self
                    .worker
                    .changed
                    .wait_until(&mut state, deadline)
                    .timed_out(),
                "multi-link open did not wait for the worker"
            );
        }
    }
}

fn with_worker(test: impl FnOnce(&Harness)) {
    let (starting, started) = mpsc::channel();
    let (build, entry_limits) = mpsc::channel();
    let (publishing, published) = mpsc::channel();
    let (resume, resuming) = mpsc::channel();
    let harness = Harness {
        worker: Arc::new(IndexWorker::default()),
        started,
        build,
        published,
        resume,
    };
    thread::scope(|scope| {
        struct Stop<'a>(&'a Harness);
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                self.0.worker.stop();
                let _ = self.0.build.send(Box::new(|roots, _, _| walk(roots)));
                let _ = self.0.resume.send(());
            }
        }
        let worker = &harness.worker;
        let _stop = Stop(&harness);
        scope.spawn(move || {
            while worker.run_one(|roots, time_limit, interrupted| {
                starting.send((roots.clone(), time_limit)).unwrap();
                let build = entry_limits.recv_timeout(WATCHDOG).unwrap();
                build(roots, time_limit, interrupted)
            }) {
                publishing.send(()).unwrap();
                if resuming.recv_timeout(WATCHDOG).is_err() {
                    break;
                }
            }
        });
        test(&harness);
    });
}

fn multi_link(dir: &Path) -> (PathBuf, Metadata) {
    let path = dir.join("ordinary.txt");
    std::fs::write(&path, "ordinary").unwrap();
    std::fs::hard_link(&path, dir.join("ordinary-link.txt")).unwrap();
    let metadata = File::open(&path).unwrap().metadata().unwrap();
    (path, metadata)
}

#[test]
fn multi_link_open_waits_for_an_in_flight_walk_then_is_admitted() {
    let temp = tempfile::tempdir().unwrap();
    let (path, metadata) = multi_link(temp.path());
    with_worker(|h| {
        h.worker.register([temp.path().join("protected")], []);
        h.started();
        thread::scope(|scope| {
            let worker = &h.worker;
            let opened = scope.spawn(|| worker.check(&path, &metadata, None));
            h.wait_for_open();
            h.finish(WALK_ENTRY_LIMIT);
            opened.join().unwrap().unwrap();
        });
    });
}

#[test]
fn capped_walk_refuses_unknown_alias_until_request_free_retry_completes() {
    let temp = tempfile::tempdir().unwrap();
    let protected = temp.path().join("protected");
    std::fs::create_dir(&protected).unwrap();
    let extra = protected.join("extra");
    std::fs::write(&extra, "extra").unwrap();
    let (path, metadata) = multi_link(temp.path());
    with_worker(|h| {
        h.worker.register([protected], []);
        h.started();
        h.finish(1);
        {
            let state = h.worker.state.lock();
            let index = &state.index.as_ref().unwrap().1;
            assert_eq!(index.stopped, Some(WalkStop::EntryCap));
            assert_eq!(index.examined, 1);
        }
        let error = h.worker.check(&path, &metadata, None).unwrap_err();
        assert_eq!(protected_alias(&error).unwrap().protected(), None);
        assert_eq!(error.to_string(), refusal(&path, None).to_string());

        std::fs::remove_file(extra).unwrap();
        h.resume.send(()).unwrap();
        // No open or registration drives the retry.
        h.started();
        h.finish(1);
        let state = h.worker.state.lock();
        let index = &state.index.as_ref().unwrap().1;
        assert_eq!(index.summary(), (true, 1));
        assert_eq!(index.verdict((metadata.dev(), metadata.ino())), None);
        assert_eq!(state.next_build, None);
        assert_eq!(state.retry_delay, None);
    });
}

#[test]
fn registration_discards_an_in_flight_walk_for_the_old_roots() {
    let temp = tempfile::tempdir().unwrap();
    let old = temp.path().join("old");
    let protected = temp.path().join("protected");
    std::fs::create_dir(&protected).unwrap();
    let secret = protected.join("credential");
    std::fs::write(&secret, "secret").unwrap();
    let alias = temp.path().join("alias.txt");
    std::fs::hard_link(&secret, &alias).unwrap();
    let metadata = File::open(&alias).unwrap().metadata().unwrap();
    with_worker(|h| {
        h.worker.register([old.clone()], []);
        assert_eq!(h.started().trees, [old.clone()].into());

        h.worker.register([protected.clone()], []);
        h.finish(WALK_ENTRY_LIMIT);
        assert!(h.worker.state.lock().index.is_none());
        h.resume.send(()).unwrap();
        // The new root set starts a replacement walk even before any open.
        assert_eq!(h.started().trees, [old, protected].into());
        thread::scope(|scope| {
            let worker = &h.worker;
            let opened = scope.spawn(|| worker.check(&alias, &metadata, None));
            h.wait_for_open();
            h.finish(WALK_ENTRY_LIMIT);
            assert!(h.worker.state.lock().index.as_ref().unwrap().1.summary().0);
            let error = opened.join().unwrap().unwrap_err();
            assert_eq!(
                protected_alias(&error).unwrap().protected(),
                Some(secret.as_path())
            );
        });
    });
}

#[test]
fn registration_invalidates_a_complete_walk_before_the_worker_runs() {
    let temp = tempfile::tempdir().unwrap();
    let protected = temp.path().join("new-root");
    std::fs::create_dir(&protected).unwrap();
    let secret = protected.join("credential");
    std::fs::write(&secret, "secret").unwrap();
    let alias = temp.path().join("alias.txt");
    std::fs::hard_link(&secret, &alias).unwrap();
    let metadata = File::open(&alias).unwrap().metadata().unwrap();
    with_worker(|h| {
        h.worker.register([temp.path().join("old-root")], []);
        h.started();
        h.finish(WALK_ENTRY_LIMIT);
        {
            let mut state = h.worker.state.lock();
            let index = &mut state.index.as_mut().unwrap().1;
            // Make ctime eligible for the old snapshot without sleeping. Only
            // the root change should prevent that snapshot from allowing it.
            index.built_at = change_time(&metadata) + CLOCK_SLACK + Duration::from_secs(1);
            assert_eq!(index.verdict((metadata.dev(), metadata.ino())), None);
        }

        h.worker.register([protected.clone()], []);
        thread::scope(|scope| {
            let worker = &h.worker;
            let opened = scope.spawn(|| worker.check(&alias, &metadata, None));
            h.wait_for_open();
            h.resume.send(()).unwrap();
            assert!(h.started().trees.contains(&protected));
            h.finish(WALK_ENTRY_LIMIT);
            let error = opened.join().unwrap().unwrap_err();
            assert_eq!(
                protected_alias(&error).unwrap().protected(),
                Some(secret.as_path())
            );
        });
    });
}

#[test]
fn single_link_open_never_waits_for_a_walk() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("single.txt");
    std::fs::write(&path, "single").unwrap();
    let metadata = File::open(&path).unwrap().metadata().unwrap();
    with_worker(|h| {
        h.worker.register([temp.path().join("protected")], []);
        h.started();
        // An already exhausted deadline would make any wait fail.
        h.worker
            .check(&path, &metadata, Some(Instant::now()))
            .unwrap();
        h.finish(WALK_ENTRY_LIMIT);
    });
}

#[test]
fn single_link_open_of_an_indexed_protected_file_is_refused_without_waiting() {
    // A macOS virtio-fs shared folder can report one link for a name that
    // gained a second one; `check_links` stands in for that stale count.
    let temp = tempfile::tempdir().unwrap();
    let protected = temp.path().join("protected");
    std::fs::create_dir(&protected).unwrap();
    let secret = protected.join("credential");
    std::fs::write(&secret, "secret").unwrap();
    let alias = temp.path().join("alias.txt");
    std::fs::hard_link(&secret, &alias).unwrap();
    let metadata = File::open(&alias).unwrap().metadata().unwrap();
    with_worker(|h| {
        h.worker.register([protected.clone()], []);
        h.started();
        h.finish(WALK_ENTRY_LIMIT);
        // An already exhausted deadline would make any wait fail.
        let error = h
            .worker
            .check_links(&alias, &metadata, 1, Some(Instant::now()))
            .unwrap_err();
        assert_eq!(
            protected_alias(&error).unwrap().protected(),
            Some(secret.as_path())
        );
        // The protected file opened by its own name was judged by that name.
        h.worker
            .check_links(&secret, &metadata, 1, Some(Instant::now()))
            .unwrap();
        // Once the protected name holds a different file, the old identity
        // no longer names a protected file (its inode number may be reused).
        std::fs::remove_file(&secret).unwrap();
        std::fs::write(&secret, "replacement").unwrap();
        h.worker
            .check_links(&alias, &metadata, 1, Some(Instant::now()))
            .unwrap();
    });
}

#[test]
fn multi_link_open_respects_the_bounded_io_deadline() {
    let temp = tempfile::tempdir().unwrap();
    let (path, metadata) = multi_link(temp.path());
    with_worker(|h| {
        h.worker.register([temp.path().join("protected")], []);
        h.started();
        let worker = Arc::clone(&h.worker);
        let (finished, result) = mpsc::channel();
        let open = thread::spawn(move || {
            let _request = crate::bounded_io::enter_if_absent(Duration::ZERO);
            let _ = finished.send(worker.check(&path, &metadata, None));
        });
        let error = result
            .recv_timeout(WATCHDOG)
            .expect("open waited beyond its expired deadline")
            .unwrap_err();
        assert_eq!(protected_alias(&error).unwrap().protected(), None);
        open.join().unwrap();
        h.finish(WALK_ENTRY_LIMIT);
    });
}

#[test]
fn two_walks_fit_within_one_io_budget() {
    assert!(WALK_TIME_LIMIT * 2 < crate::bounded_io::IO_BUDGET);
}

#[test]
fn floor_wait_timeout_does_not_poison_the_bounded_io_request() {
    use crate::bounded_io::{self, regression_tests::stall_opened_floor, Budget, IsolatedPool};

    let temp = tempfile::tempdir().unwrap();
    let (path, metadata) = multi_link(temp.path());
    let plain = temp.path().join("single.txt");
    std::fs::write(&plain, "still working").unwrap();
    with_worker(|h| {
        h.worker.register([temp.path().join("protected")], []);
        h.started();
        let floor = stall_opened_floor(&path);
        let worker = Arc::clone(&h.worker);
        let (error, remaining_read) = thread::scope(|scope| {
            let (done, outcome) = mpsc::channel();
            let path = &path;
            scope.spawn(move || {
                let budget = Budget::after(Duration::from_secs(60))
                    .with_path_access_budget(path, Duration::from_secs(1));
                let _request = bounded_io::enter(Some(budget));
                let result = IsolatedPool::new(1)
                    .run(path, None, move |path| worker.check(&path, &metadata, None));
                let _ = done.send((result, bounded_io::read(&plain, None)));
            });
            let entered = floor.reached.recv_timeout(WATCHDOG);
            let outcome = outcome.recv_timeout(WATCHDOG);
            // The helper cannot return the floor's own error until released.
            // The owner must report the floor phase when its deadline expires.
            drop(floor);
            entered.expect("helper did not enter the floor check");
            let (result, remaining_read) = outcome.expect("owner did not time out");
            (result.unwrap_err(), remaining_read)
        });
        assert_eq!(error.to_string(), refusal(&path, None).to_string());
        assert_eq!(protected_alias(&error).unwrap().protected(), None);
        assert_eq!(remaining_read.unwrap(), b"still working");
        h.finish(WALK_ENTRY_LIMIT);
    });
}

#[test]
fn timeout_after_floor_check_is_reported_as_blocked_os_access() {
    use crate::bounded_io::{self, Budget, IsolatedPool};

    let temp = tempfile::tempdir().unwrap();
    let (path, _) = multi_link(temp.path());
    let (entered, reached) = mpsc::channel();
    let (release, held) = mpsc::channel();
    let (done, outcome) = mpsc::channel();
    let result = thread::scope(|scope| {
        scope.spawn(|| {
            let budget = Budget::after(Duration::from_secs(60))
                .with_path_access_budget(&path, Duration::from_secs(1));
            let _request = bounded_io::enter(Some(budget));
            let result = IsolatedPool::new(1).run(&path, None, move |path| {
                let mut file = File::open(&path)?;
                IndexWorker::default().check(&path, &file.metadata()?, None)?;
                let _ = entered.send(());
                let _ = held.recv();
                io::copy(&mut file, &mut io::sink())
            });
            let _ = done.send(result);
        });
        let reached = reached.recv_timeout(WATCHDOG);
        let result = outcome.recv_timeout(WATCHDOG);
        let _ = release.send(());
        reached.expect("helper did not start reading after the floor check");
        result.expect("owner did not time out")
    });
    let error = result.unwrap_err();
    assert_eq!(bounded_io::timeout_code(&error), "read_blocked");
    assert!(protected_alias(&error).is_none());
    let message = error.to_string();
    assert!(message.contains("OS access did not finish"), "{message}");
    assert_eq!(
        message.contains("Privacy & Security"),
        cfg!(target_os = "macos")
    );
}

#[test]
fn incomplete_walks_back_off_to_at_most_fifteen_seconds() {
    let mut state = State::default();
    let now = Instant::now();
    for seconds in [2, 4, 8, 15, 15] {
        state.schedule_retry(now, Duration::ZERO, WalkStop::TimeLimit);
        assert_eq!(state.next_build, Some(now + Duration::from_secs(seconds)));
    }
}

#[test]
fn panicked_walk_refuses_until_its_background_retry_completes() {
    let temp = tempfile::tempdir().unwrap();
    let (path, metadata) = multi_link(temp.path());
    with_worker(|h| {
        h.worker.register([temp.path().join("protected")], []);
        h.started();
        assert!(h
            .build
            .send(Box::new(|_, _, _| panic!("injected walk panic")))
            .is_ok());
        h.published();
        {
            let state = h.worker.state.lock();
            assert!(state.building.is_none());
            assert_eq!(
                state.index.as_ref().unwrap().1.stopped,
                Some(WalkStop::Panicked)
            );
        }
        let error = h.worker.check(&path, &metadata, None).unwrap_err();
        assert_eq!(protected_alias(&error).unwrap().protected(), None);

        h.resume.send(()).unwrap();
        h.started();
        h.finish(WALK_ENTRY_LIMIT);
        let state = h.worker.state.lock();
        let index = &state.index.as_ref().unwrap().1;
        assert!(index.summary().0);
        assert_eq!(index.verdict((metadata.dev(), metadata.ino())), None);
        assert_eq!(state.next_build, None);
    });
}

#[test]
fn walk_started_before_a_recent_open_cannot_clear_it() {
    let temp = tempfile::tempdir().unwrap();
    let protected = temp.path().join("protected");
    std::fs::create_dir(&protected).unwrap();
    let secret = protected.join("credential");
    std::fs::write(&secret, "secret").unwrap();
    let alias = temp.path().join("alias.txt");
    with_worker(|h| {
        h.worker.register([protected], []);
        h.started();
        let (walked, ready) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let build: Build = Box::new(move |roots, _, _| {
            let mut index = walk(roots);
            // Make the test independent of wall-clock changes and timestamp granularity.
            index.built_at = SystemTime::UNIX_EPOCH;
            assert!(index.summary().0);
            walked.send(()).unwrap();
            released.recv_timeout(WATCHDOG).unwrap();
            index
        });
        assert!(h.build.send(build).is_ok());
        ready.recv_timeout(WATCHDOG).unwrap();
        std::fs::hard_link(&secret, &alias).unwrap();
        let metadata = File::open(&alias).unwrap().metadata().unwrap();
        thread::scope(|scope| {
            let worker = &h.worker;
            let opened = scope.spawn(|| worker.check(&alias, &metadata, None));
            h.wait_for_open();
            release.send(()).unwrap();
            h.published();
            h.resume.send(()).unwrap();
            // Only a new walk can see the alias created after the first walk.
            h.started();
            h.finish(WALK_ENTRY_LIMIT);
            let error = opened.join().unwrap().unwrap_err();
            assert_eq!(
                protected_alias(&error).unwrap().protected(),
                Some(secret.as_path())
            );
        });
    });
}

#[test]
fn unlistable_directory_owned_by_euid_makes_the_walk_incomplete() {
    use std::os::unix::fs::PermissionsExt;

    // SAFETY: geteuid has no arguments and does not access caller memory.
    if unsafe { libc::geteuid() } == 0 {
        return; // Root can list a mode-0300 directory.
    }
    for is_data_root in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let protected = temp.path().join("protected");
        let hidden = protected.join("module");
        std::fs::create_dir_all(&hidden).unwrap();
        let credential = hidden.join("secret.txt");
        std::fs::write(&credential, "secret").unwrap();
        let alias = temp.path().join("alias.txt");
        std::fs::hard_link(&credential, &alias).unwrap();
        let metadata = std::fs::metadata(&alias).unwrap();
        let mut roots = Roots::default();
        if is_data_root {
            roots.data_roots.insert(protected);
        } else {
            roots.trees.insert(protected);
        }

        let permissions = std::fs::metadata(&hidden).unwrap().permissions();
        std::fs::set_permissions(&hidden, std::fs::Permissions::from_mode(0o300)).unwrap();
        let result = std::fs::read_dir(&hidden);
        let index = walk(&roots);
        std::fs::set_permissions(&hidden, permissions).unwrap();

        assert_eq!(result.unwrap_err().raw_os_error(), Some(libc::EACCES));
        assert_eq!(index.stopped, Some(WalkStop::UnreadableDirectory));
        assert_eq!(index.verdict((metadata.dev(), metadata.ino())), Some(None));
    }
}

#[test]
fn symlink_root_walks_the_resolved_target_within_the_entry_cap() {
    let temp = tempfile::tempdir().unwrap();
    let target = temp.path().join("actual-root");
    std::fs::create_dir(&target).unwrap();
    let path = target.join("credential");
    std::fs::write(&path, "secret").unwrap();
    let alias = temp.path().join("alias.txt");
    std::fs::hard_link(&path, &alias).unwrap();
    let metadata = std::fs::metadata(&alias).unwrap();
    let identity = (metadata.dev(), metadata.ino());
    let root = temp.path().join("protected");
    std::os::unix::fs::symlink(&target, &root).unwrap();
    let roots = Roots {
        trees: [root.clone()].into(),
        data_roots: BTreeSet::new(),
    };

    let capped = walk_entries(&roots, 1);
    assert_eq!(capped.stopped, Some(WalkStop::EntryCap));
    assert_eq!(capped.verdict(identity), Some(None));
    let complete = walk_entries(&roots, 2);
    assert_eq!(complete.summary(), (true, 2));
    assert_eq!(
        complete.verdict(identity),
        Some(Some(root.join("credential")))
    );
}

#[test]
fn dangling_symlink_at_a_registered_root_makes_the_walk_incomplete() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("protected");
    std::os::unix::fs::symlink(temp.path().join("missing"), &root).unwrap();
    for is_data_root in [false, true] {
        let mut roots = Roots::default();
        if is_data_root {
            roots.data_roots.insert(root.clone());
        } else {
            roots.trees.insert(root.clone());
        }
        let index = walk(&roots);
        assert_eq!(index.stopped, Some(WalkStop::UnresolvedRoot));
        assert_eq!(index.verdict((0, 0)), Some(None));
    }
}

/// A complete walk that started long enough after `metadata`'s change to
/// judge that file, without sleeping through the clock slack.
fn walk_after(roots: &Roots, metadata: &Metadata) -> Index {
    Index {
        built_at: change_time(metadata) + CLOCK_SLACK + Duration::from_secs(1),
        ..walk(roots)
    }
}

/// Finish the started walk as a folder would that takes `needed` to walk.
fn finish_slow_folder(h: &Harness, metadata: &Metadata, needed: Duration) {
    let metadata = metadata.clone();
    h.finish_with(move |roots, time_limit| Index {
        stopped: (time_limit < needed).then_some(WalkStop::TimeLimit),
        ..walk_after(roots, &metadata)
    });
}

/// `gcloud` keeps its logs beside its logins, tens of thousands of them.
#[test]
fn many_files_in_a_protected_folder_keep_no_other_file_closed() {
    let temp = tempfile::tempdir().unwrap();
    let protected = temp.path().join("protected");
    std::fs::create_dir(&protected).unwrap();
    for log in 0..20_100 {
        File::create(protected.join(log.to_string())).unwrap();
    }
    let (path, metadata) = multi_link(temp.path());
    with_worker(|h| {
        h.worker.register([protected], []);
        h.started();
        let unchanged = metadata.clone();
        h.finish_with(move |roots, _| Index {
            // The files are new, so only a later index can clear them.
            built_at: change_time(&unchanged) + 2 * CLOCK_SLACK,
            ..Index::build(roots, WALK_ENTRY_LIMIT, WATCHDOG, &AtomicBool::new(false))
        });
        h.check_now(&path, &metadata).unwrap();
    });
}

#[test]
fn walks_at_the_entry_limit_repeat_ever_more_rarely() {
    let mut state = State::default();
    let now = Instant::now();
    let mut delays = Vec::new();
    for _ in 0..10 {
        state.schedule_retry(now, Duration::ZERO, WalkStop::EntryCap);
        delays.push(state.next_build.unwrap().duration_since(now).as_secs());
    }
    assert_eq!(delays, [2, 4, 8, 16, 32, 64, 128, 256, 300, 300]);
}

#[test]
fn slow_folder_becomes_readable_once_the_time_limit_has_grown() {
    const NEEDED: Duration = Duration::from_secs(5);
    let temp = tempfile::tempdir().unwrap();
    let (path, metadata) = multi_link(temp.path());
    with_worker(|h| {
        h.worker.register([temp.path().join("protected")], []);
        assert_eq!(h.started_with_limit().1, Duration::from_secs(2));
        finish_slow_folder(h, &metadata, NEEDED);
        h.check_now(&path, &metadata).unwrap_err();

        assert_eq!(h.walk_again(), Duration::from_secs(4));
        finish_slow_folder(h, &metadata, NEEDED);
        h.check_now(&path, &metadata).unwrap_err();

        assert_eq!(h.walk_again(), Duration::from_secs(8));
        finish_slow_folder(h, &metadata, NEEDED);
        h.check_now(&path, &metadata).unwrap();
    });
}

#[test]
fn learned_time_limit_outlives_complete_walks_and_added_roots() {
    let temp = tempfile::tempdir().unwrap();
    with_worker(|h| {
        h.worker.register([temp.path().join("first")], []);
        h.started();
        h.fail(WalkStop::TimeLimit);
        assert_eq!(h.walk_again(), Duration::from_secs(4));
        h.finish(WALK_ENTRY_LIMIT);
        assert_eq!(h.walk_again(), Duration::from_secs(4));
        h.finish(WALK_ENTRY_LIMIT);

        h.worker.register([temp.path().join("second")], []);
        assert_eq!(h.walk_again(), Duration::from_secs(4));
        h.finish(WALK_ENTRY_LIMIT);
    });
}

#[test]
fn time_limit_grows_to_at_most_sixty_seconds() {
    let temp = tempfile::tempdir().unwrap();
    with_worker(|h| {
        h.worker.register([temp.path().join("protected")], []);
        h.started();
        for seconds in [4, 8, 16, 32, 60, 60] {
            h.fail(WalkStop::TimeLimit);
            assert_eq!(h.walk_again(), Duration::from_secs(seconds));
        }
        h.finish(WALK_ENTRY_LIMIT);
    });
}

#[test]
fn walks_stopped_for_another_reason_keep_the_time_limit() {
    let temp = tempfile::tempdir().unwrap();
    let protected = temp.path().join("protected");
    std::fs::create_dir(&protected).unwrap();
    std::fs::write(protected.join("credential"), "secret").unwrap();
    with_worker(|h| {
        h.worker.register([protected], []);
        h.started();
        h.finish(1);
        assert_eq!(
            h.worker.state.lock().index.as_ref().unwrap().1.stopped,
            Some(WalkStop::EntryCap)
        );
        assert_eq!(h.walk_again(), WALK_TIME_LIMIT);
        for reason in [
            WalkStop::Panicked,
            WalkStop::UnreadableDirectory,
            WalkStop::UnresolvedRoot,
        ] {
            h.fail(reason);
            assert_eq!(h.walk_again(), WALK_TIME_LIMIT);
        }
        h.finish(WALK_ENTRY_LIMIT);
    });
}

#[test]
fn complete_index_outlives_an_incomplete_walk_for_unchanged_files_only() {
    let temp = tempfile::tempdir().unwrap();
    let (path, metadata) = multi_link(temp.path());
    with_worker(|h| {
        h.worker.register([temp.path().join("protected")], []);
        h.started();
        let unchanged = metadata.clone();
        h.finish_with(move |roots, _| walk_after(roots, &unchanged));
        h.check_now(&path, &metadata).unwrap();

        h.walk_again();
        h.fail(WalkStop::TimeLimit);
        h.check_now(&path, &metadata).unwrap();

        // An index built before the file's last change cannot clear it.
        h.worker.state.lock().index.as_mut().unwrap().1.built_at = SystemTime::UNIX_EPOCH;
        let error = h.check_now(&path, &metadata).unwrap_err();
        assert_eq!(protected_alias(&error).unwrap().protected(), None);

        h.walk_again();
        let changed = metadata.clone();
        h.finish_with(move |roots, _| walk_after(roots, &changed));
        h.check_now(&path, &metadata).unwrap();
    });
}

#[test]
fn file_found_by_an_incomplete_walk_is_refused_until_a_complete_one() {
    let temp = tempfile::tempdir().unwrap();
    let protected = temp.path().join("protected");
    std::fs::create_dir(&protected).unwrap();
    let folder = temp.path().join("folder");
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(folder.join("credential"), "secret").unwrap();
    let alias = temp.path().join("alias.txt");
    std::fs::hard_link(folder.join("credential"), &alias).unwrap();
    let metadata = std::fs::metadata(&alias).unwrap();
    with_worker(|h| {
        h.worker.register([protected.clone()], []);
        h.started();
        let unchanged = metadata.clone();
        h.finish_with(move |roots, _| walk_after(roots, &unchanged));
        h.check_now(&alias, &metadata).unwrap();

        // Moving the folder leaves its files' change times alone, so the
        // complete index still seems able to judge them.
        std::fs::rename(&folder, protected.join("moved")).unwrap();
        h.walk_again();
        h.fail(WalkStop::TimeLimit);
        let error = h.check_now(&alias, &metadata).unwrap_err();
        assert_eq!(
            protected_alias(&error).unwrap().protected(),
            Some(protected.join("moved/credential").as_path())
        );

        // The next incomplete walk stops before it reaches the folder.
        h.walk_again();
        h.finish_with(|roots, _| Index {
            stopped: Some(WalkStop::TimeLimit),
            entries: HashMap::new(),
            ..walk(roots)
        });
        h.check_now(&alias, &metadata).unwrap_err();
    });
}

#[test]
fn complete_index_of_fewer_roots_clears_nothing_after_an_incomplete_walk() {
    let temp = tempfile::tempdir().unwrap();
    let (path, metadata) = multi_link(temp.path());
    with_worker(|h| {
        h.worker.register([temp.path().join("old")], []);
        h.started();
        let unchanged = metadata.clone();
        h.finish_with(move |roots, _| walk_after(roots, &unchanged));
        h.check_now(&path, &metadata).unwrap();

        h.worker.register([temp.path().join("new")], []);
        h.check_now(&path, &metadata).unwrap_err();
        h.walk_again();
        h.fail(WalkStop::TimeLimit);
        h.check_now(&path, &metadata).unwrap_err();
    });
}

#[test]
fn complete_index_stops_clearing_files_when_incomplete_walks_add_too_many() {
    let index = |first: u64, count: usize, stopped| Index {
        built_at: SystemTime::now(),
        walk_started: Instant::now(),
        stopped,
        examined: count,
        entries: (first..)
            .take(count)
            .map(|inode| ((0, inode), PathBuf::new()))
            .collect(),
    };
    let unknown = (1, 0);
    let mut state = State::default();
    state.record(1, index(0, WALK_ENTRY_LIMIT, None));
    let added = WALK_ENTRY_LIMIT as u64;
    state.record(1, index(added, WALK_ENTRY_LIMIT, Some(WalkStop::TimeLimit)));
    assert_eq!(state.index.as_ref().unwrap().1.verdict(unknown), None);
    state.record(1, index(2 * added, 1, Some(WalkStop::TimeLimit)));
    assert_eq!(state.index.as_ref().unwrap().1.verdict(unknown), Some(None));
}

/// A walk that lasts until it is interrupted, then goes on to the real walk,
/// which has to stop at once. Reports how that walk stopped.
fn walk_until_interrupted(running: Sender<()>, stopped: Sender<Option<WalkStop>>) -> Build {
    Box::new(move |roots, _, interrupted| {
        running.send(()).unwrap();
        let end = Instant::now() + WATCHDOG;
        while !interrupted.load(Ordering::Relaxed) && Instant::now() < end {
            thread::sleep(Duration::from_millis(1));
        }
        let index = Index::build(roots, WALK_ENTRY_LIMIT, WATCHDOG, interrupted);
        stopped.send(index.stopped).unwrap();
        index
    })
}

#[test]
fn added_root_ends_a_long_walk_early_without_publishing() {
    let temp = tempfile::tempdir().unwrap();
    let old = temp.path().join("old");
    let new = temp.path().join("new");
    let (running, walking) = mpsc::channel();
    let (stopping, stopped) = mpsc::channel();
    with_worker(|h| {
        h.worker.register([old.clone()], []);
        h.started();
        h.send(walk_until_interrupted(running, stopping));
        walking.recv_timeout(WATCHDOG).unwrap();
        h.worker.register([new.clone()], []);
        assert_eq!(
            stopped.recv_timeout(WATCHDOG).unwrap(),
            Some(WalkStop::Interrupted)
        );
        h.published();
        {
            let state = h.worker.state.lock();
            assert!(state.index.is_none());
            // Neither a pause nor a longer limit holds back the new walk.
            assert!(state.next_build.unwrap() <= Instant::now());
            assert_eq!(state.time_limit, None);
        }
        h.resume.send(()).unwrap();
        assert_eq!(h.started().trees, [old, new].into());
        // The old request must not stop the walk of the new roots.
        h.send(Box::new(|roots, time_limit, interrupted| {
            Index::build(roots, WALK_ENTRY_LIMIT, time_limit, interrupted)
        }));
        h.published();
        assert_ne!(
            h.worker.state.lock().index.as_ref().unwrap().1.stopped,
            Some(WalkStop::Interrupted)
        );
        assert!(!h.worker.interrupted.load(Ordering::Relaxed));
    });
}

#[test]
fn stop_ends_a_long_walk_early_without_publishing() {
    let temp = tempfile::tempdir().unwrap();
    let (running, walking) = mpsc::channel();
    let (stopping, stopped) = mpsc::channel();
    with_worker(|h| {
        h.worker.register([temp.path().join("protected")], []);
        h.started();
        h.send(walk_until_interrupted(running, stopping));
        walking.recv_timeout(WATCHDOG).unwrap();
        h.worker.stop();
        assert_eq!(
            stopped.recv_timeout(WATCHDOG).unwrap(),
            Some(WalkStop::Interrupted)
        );
        h.published();
        let state = h.worker.state.lock();
        assert!(state.index.is_none());
        assert_eq!(state.next_build, None);
    });
}

#[test]
fn pause_after_an_incomplete_walk_is_at_least_as_long_as_the_walk() {
    const WALKED: Duration = Duration::from_secs(40);
    let temp = tempfile::tempdir().unwrap();
    with_worker(|h| {
        h.worker.register([temp.path().join("protected")], []);
        h.started();
        let finished = Instant::now();
        h.finish_with(move |roots, _| Index {
            walk_started: finished.checked_sub(WALKED).unwrap(),
            stopped: Some(WalkStop::TimeLimit),
            ..walk(roots)
        });
        assert!(h.worker.state.lock().next_build.unwrap() >= finished + WALKED);
    });
}

#[test]
fn open_waits_for_a_young_walk_but_not_for_a_long_one_after_an_incomplete_walk() {
    let temp = tempfile::tempdir().unwrap();
    let (path, metadata) = multi_link(temp.path());
    with_worker(|h| {
        h.worker.register([temp.path().join("protected")], []);
        h.started();
        h.fail(WalkStop::TimeLimit);
        h.walk_again();
        thread::scope(|scope| {
            let worker = &h.worker;
            let mut state = worker.state.lock();
            state.building = Instant::now().checked_sub(WALK_TIME_LIMIT);
            drop(state);
            let opened = Instant::now();
            worker.check(&path, &metadata, None).unwrap_err();
            // Waiting for the walk would take the whole budget.
            assert!(opened.elapsed() < crate::bounded_io::IO_BUDGET / 2);

            // Keep the walk young for as long as the test takes.
            worker.state.lock().building = Some(Instant::now() + WATCHDOG);
            let opened = scope.spawn(|| worker.check(&path, &metadata, None));
            h.wait_for_open();
            let unchanged = metadata.clone();
            h.finish_with(move |roots, _| walk_after(roots, &unchanged));
            opened.join().unwrap().unwrap();
        });
    });
}
