use super::*;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

const WATCHDOG: Duration = Duration::from_secs(15);
type Build = Box<dyn FnOnce(&Roots) -> Index + Send>;

// Gate the real worker just before walking and just after publishing. The
// opener tests can then observe a wait while no build is able to complete.
struct Harness {
    worker: Arc<IndexWorker>,
    started: Receiver<Roots>,
    build: Sender<Build>,
    published: Receiver<()>,
    resume: Sender<()>,
}

impl Harness {
    fn started(&self) -> Roots {
        self.started
            .recv_timeout(WATCHDOG)
            .expect("walk did not start")
    }

    fn finish(&self, entry_limit: usize) {
        self.build
            .send(Box::new(move |roots| {
                Index::build(roots, entry_limit, WALK_TIME_LIMIT)
            }))
            .ok()
            .expect("worker stopped before the walk");
        self.published();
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
                let _ = self.0.build.send(Box::new(|roots| {
                    Index::build(roots, WALK_ENTRY_LIMIT, WALK_TIME_LIMIT)
                }));
                let _ = self.0.resume.send(());
            }
        }
        let worker = &harness.worker;
        let _stop = Stop(&harness);
        scope.spawn(move || {
            while worker.run_one(|roots| {
                starting.send(roots.clone()).unwrap();
                let build = entry_limits.recv_timeout(WATCHDOG).unwrap();
                build(roots)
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
        state.schedule_retry(now);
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
            .send(Box::new(|_| panic!("injected walk panic")))
            .is_ok());
        h.published();
        {
            let state = h.worker.state.lock();
            assert!(!state.building);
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
        let build: Build = Box::new(move |roots| {
            let mut index = Index::build(roots, WALK_ENTRY_LIMIT, WALK_TIME_LIMIT);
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
        let index = Index::build(&roots, WALK_ENTRY_LIMIT, WALK_TIME_LIMIT);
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

    let capped = Index::build(&roots, 1, WALK_TIME_LIMIT);
    assert_eq!(capped.stopped, Some(WalkStop::EntryCap));
    assert_eq!(capped.verdict(identity), Some(None));
    let complete = Index::build(&roots, 2, WALK_TIME_LIMIT);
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
        let index = Index::build(&roots, WALK_ENTRY_LIMIT, WALK_TIME_LIMIT);
        assert_eq!(index.stopped, Some(WalkStop::UnresolvedRoot));
        assert_eq!(index.verdict((0, 0)), Some(None));
    }
}
