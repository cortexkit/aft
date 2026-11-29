use super::*;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

const WATCHDOG: Duration = Duration::from_secs(15);

// Gate the real worker just before walking and just after publishing. The
// opener tests can then observe a wait while no build is able to complete.
struct Harness {
    worker: IndexWorker,
    started: Receiver<Roots>,
    build: Sender<usize>,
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
        self.build.send(entry_limit).unwrap();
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
        worker: IndexWorker::default(),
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
                let _ = self.0.build.send(WALK_ENTRY_LIMIT);
                let _ = self.0.resume.send(());
            }
        }
        let worker = &harness.worker;
        let _stop = Stop(&harness);
        scope.spawn(move || {
            while worker.run_one(|roots| {
                starting.send(roots.clone()).unwrap();
                let entry_limit = entry_limits.recv_timeout(WATCHDOG).unwrap();
                Index::build(roots, entry_limit, WALK_TIME_LIMIT)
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
            assert_eq!(index.stopped, Some(WalkBound::EntryCap));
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
fn multi_link_open_respects_the_bounded_io_deadline() {
    let temp = tempfile::tempdir().unwrap();
    let (path, metadata) = multi_link(temp.path());
    with_worker(|h| {
        h.worker.register([temp.path().join("protected")], []);
        h.started();
        let _request = crate::bounded_io::enter_if_absent(Duration::ZERO);
        let error = h.worker.check(&path, &metadata, None).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(error.to_string().starts_with("read_deadline_exceeded:"));
        h.finish(WALK_ENTRY_LIMIT);
    });
}
