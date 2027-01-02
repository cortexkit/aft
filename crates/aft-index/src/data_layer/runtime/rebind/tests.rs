use super::super::publication_fixture::{wait_until, PublicationFixture};
use super::*;
use crate::data_layer::checkout::source_work_for_test;
use crate::watcher_backend::counters::WatcherCounters;

#[test]
fn unwatched_comparison_deduplicates_and_backs_off_from_completion() {
    let bound = Bound::new();
    let checkout = &bound.fixture.handle;
    let start = Instant::now();
    let clock = Arc::new(parking_lot::Mutex::new(start));
    let compare = || {
        let clock = Arc::clone(&clock);
        checkout.compare_without_watcher(move || *clock.lock(), || true, || false);
    };
    checkout.set_unwatched_comparison_end_for_test(start);
    let count = bound.comparisons();
    *clock.lock() = start + UNWATCHED_PAUSE;
    compare();
    assert!(!checkout.unwatched_comparison_in_flight_for_test());

    let (walk, release) = checkout.hold_unwatched_walk_for_test();
    *clock.lock() += Duration::from_secs(1);
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            barrier.wait();
            compare();
        });
        barrier.wait();
        compare();
    });
    walk.recv_timeout(Duration::from_secs(30)).unwrap();
    assert_eq!(bound.comparisons(), count + 1);
    let duration = Duration::from_secs(30);
    *clock.lock() += duration;
    release.send(()).unwrap();
    wait_until(|| !checkout.unwatched_comparison_in_flight_for_test());

    *clock.lock() += UNWATCHED_PAUSE;
    compare();
    assert!(!checkout.unwatched_comparison_in_flight_for_test());
    *clock.lock() += duration * 10 - UNWATCHED_PAUSE + Duration::from_secs(1);
    compare();
    wait_until(|| !checkout.unwatched_comparison_in_flight_for_test());
    assert_eq!(bound.comparisons(), count + 2);
    assert!(bound.work().rebind.lock().proven.is_none());
    assert!(!bound.work().lost_changes.load(Ordering::Acquire));
}

#[test]
fn unwatched_comparison_is_skipped_when_the_watcher_has_recovered() {
    let bound = Bound::new();
    let checkout = &bound.fixture.handle;
    let then = Instant::now();
    checkout.set_unwatched_comparison_end_for_test(then);
    let count = bound.comparisons();
    checkout.compare_without_watcher(
        move || then + UNWATCHED_PAUSE + Duration::from_secs(1),
        || false,
        || false,
    );
    wait_until(|| !checkout.unwatched_comparison_in_flight_for_test());
    assert_eq!(bound.comparisons(), count);
}

#[test]
fn a_document_found_by_a_comparison_is_prepared() {
    use crate::document_list::DocumentList;
    use aft_documents::{DocumentReader, Format, Limits};
    let bound = Bound::new();
    let work = bound.work();
    let cache = tempfile::tempdir().unwrap();
    let mail = "From: test@example.invalid\nSubject: Found later\n\ncommon marker";
    DocumentReader::global().keep(
        cache.path(),
        aft_store::ContentKey::of(mail.as_bytes()),
        aft_documents::read(Format::Email, mail.as_bytes(), &Limits::default()).unwrap(),
    );
    let checkout = &bound.fixture.handle;
    checkout.configure_document_text(super::super::documents::Settings {
        cache: cache.path().into(),
        model_storage: cache.path().into(),
        read_deny: Vec::new(),
        scans: false,
    });
    wait_until(|| work.documents.idle_for_test());

    bound.write("later.eml", mail);
    let then = Instant::now();
    checkout.set_unwatched_comparison_end_for_test(then);
    checkout.compare_without_watcher(
        move || then + UNWATCHED_PAUSE + Duration::from_secs(1),
        || true,
        || false,
    );
    wait_until(|| {
        DocumentList::load(cache.path(), work.checkout.root())
            .has_path_for_test(Path::new("later.eml"))
    });
}

/// A bound root, its watcher played by the test: nothing is reported unless
/// the test reports it.
struct Bound {
    fixture: PublicationFixture,
    counters: Arc<WatcherCounters>,
    watcher: Arc<AtomicBool>,
    /// The generations of the root's ignore rules and configuration.
    rules: u64,
    configured: u64,
}

impl Bound {
    fn new() -> Self {
        let fixture = PublicationFixture::new(Duration::from_secs(60), Duration::from_secs(60));
        let counters = watcher_counters_for_root(fixture.root());
        Self {
            fixture,
            counters,
            watcher: Arc::new(AtomicBool::new(true)),
            rules: 0,
            configured: 0,
        }
    }

    /// A bound root whose files were all compared since its watcher started,
    /// long enough ago that their stats prove their contents.
    fn proven() -> Self {
        let bound = Self::new();
        bound.bind();
        bound.settle();
        assert!(bound.work().rebind.lock().proven.is_some());
        bound
    }

    fn work(&self) -> &Arc<Work> {
        &self.fixture.handle.work
    }

    fn coverage(&self) -> Option<WatcherCoverage> {
        Some(WatcherCoverage {
            watcher: Arc::clone(&self.watcher),
            breaks: self.counters.reporting_breaks()?,
            rules: self.rules,
            configured: self.configured,
        })
    }

    /// As [`rebind_configured`] does for a root bound before.
    fn bind(&self) {
        self.bind_covered(self.coverage());
    }

    fn bind_covered(&self, coverage: Option<WatcherCoverage>) {
        static CONFIGURES: AtomicU64 = AtomicU64::new(1);
        let configure = CONFIGURES.fetch_add(1, Ordering::Relaxed);
        self.work().compare_for_configure(configure, coverage);
    }

    fn cookie(&self) -> PathBuf {
        let waiting = || {
            let rebind = self.work().rebind.lock();
            rebind
                .waiting
                .as_ref()
                .map(|waiting| waiting.cookie.clone())
        };
        wait_until(|| waiting().is_some_and(|cookie| cookie.exists()));
        waiting().unwrap()
    }

    /// The filter meets the waiting cookie, having noted `heard`.
    fn meet_cookie_after(&self, heard: &[PathBuf]) {
        let cookie = self.cookie();
        self.counters.note_heard(heard);
        crate::watcher_markers::remove_marker(&cookie).unwrap();
        assert!(self.counters.cookie_arrived(&cookie));
    }

    fn meet_cookie(&self) {
        self.meet_cookie_after(&[]);
    }

    fn settle(&self) {
        wait_until(|| !self.work().running());
    }

    /// Settles as beside a prompt watcher, which meets a cookie at once.
    /// Returns whether the bind made one. A late cookie makes the bind
    /// compare every file, which would hide that it relied on the watcher.
    fn settle_meeting_cookies(&self) -> bool {
        let made = std::cell::Cell::new(false);
        wait_until(|| {
            let waiting = self.work().rebind.lock().waiting.is_some();
            if waiting {
                made.set(true);
                self.meet_cookie();
            }
            !waiting && !self.work().running()
        });
        made.get()
    }

    fn write(&self, relative: &str, text: &str) -> PathBuf {
        let path = self.fixture.root().join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path
    }

    fn comparisons(&self) -> usize {
        source_work_for_test(self.fixture.root()).comparisons
    }

    fn holds(&self, relative: &str) -> bool {
        self.work()
            .checkout
            .state_now()
            .unwrap()
            .get(relative.as_bytes())
            .is_some()
    }
}

#[test]
fn a_bind_of_a_watched_root_compares_no_files() {
    let bound = Bound::proven();
    let before = bound.comparisons();
    for _ in 0..5 {
        bound.bind();
        bound.meet_cookie();
        bound.settle();
    }
    assert_eq!(bound.comparisons(), before);
}

#[test]
fn a_change_reported_before_the_cookie_is_in_the_first_ready_view() {
    let bound = Bound::proven();
    let written = bound.write("src/added.rs", "pub fn added_before_the_bind() {}\n");
    bound.bind();
    bound.cookie();
    assert!(
        matches!(
            bound.fixture.handle.fresh_view(Duration::ZERO),
            Fresh::Building
        ),
        "a query that needs exact answers waits for the cookie"
    );
    assert!(
        bound.fixture.handle.view().is_some(),
        "other queries do not"
    );
    // The watcher drain, which would record it too, has not run.
    bound.meet_cookie_after(&[written]);
    let Fresh::Ready(view) = bound.fixture.handle.fresh_view(Duration::from_secs(60)) else {
        panic!("the call graph did not get ready");
    };
    assert!(view.callgraph_has_file("src/added.rs"));
}

#[test]
fn a_late_cookie_makes_the_bind_compare_every_file() {
    let bound = Bound::proven();
    bound.write("src/unreported.rs", "pub fn unreported() {}\n");
    bound.bind();
    let cookie = bound.cookie();
    bound.settle();
    assert!(bound.holds("src/unreported.rs"));
    assert!(
        !cookie.exists(),
        "nobody else deletes a cookie that is late"
    );
}

#[test]
fn a_cookie_after_lost_events_proves_nothing() {
    let bound = Bound::proven();
    bound.write("src/dropped.rs", "pub fn dropped() {}\n");
    bound.bind();
    bound.cookie();
    bound.counters.note_reporting_break();
    bound.meet_cookie();
    bound.settle();
    assert!(bound.holds("src/dropped.rs"));
}

#[test]
fn whatever_ends_the_watchers_proof_makes_the_next_bind_compare_every_file() {
    type End = fn(&mut Bound);
    let ends: [(&str, End); 7] = [
        ("lost events or changed ignore rules", |bound| {
            bound.counters.note_reporting_break()
        }),
        ("a restarted watcher", |bound| {
            bound.watcher = Arc::new(AtomicBool::new(true))
        }),
        ("a new generation of ignore rules", |bound| bound.rules += 1),
        ("a new generation of the configuration", |bound| {
            bound.configured += 1
        }),
        ("a folder that is not watched", |bound| {
            bound.counters.set_reporting_incomplete(true)
        }),
        ("more changes than are kept one by one", |bound| {
            let root = bound.fixture.root();
            let many = (0..2_000).map(|i| root.join(format!("target/{i}")));
            bound.counters.note_heard(&many.collect::<Vec<_>>());
        }),
        ("a rule file outside the root", |bound| {
            // Stands for any of the files `OutsideRules` stats.
            let mut rebind = bound.work().rebind.lock();
            let other = tempfile::tempdir().unwrap();
            std::fs::write(other.path().join(".gitignore"), "x\n").unwrap();
            std::fs::create_dir(other.path().join("root")).unwrap();
            rebind.proven.as_mut().unwrap().rules = OutsideRules::read(&other.path().join("root"));
        }),
    ];
    let mut relied_on_the_watcher = Vec::new();
    for (what, end) in ends {
        let mut bound = Bound::proven();
        bound.write("src/unreported.rs", "pub fn unreported() {}\n");
        end(&mut bound);
        bound.bind();
        let made_a_cookie = bound.settle_meeting_cookies();
        if made_a_cookie || !bound.holds("src/unreported.rs") {
            relied_on_the_watcher.push(what);
        }
    }
    assert!(
        relied_on_the_watcher.is_empty(),
        "{relied_on_the_watcher:?}"
    );
}

#[test]
fn a_cookie_is_never_held_as_a_file_of_the_project() {
    let bound = Bound::new();
    let cookie = cookie::new_path(&bound.counters, bound.fixture.root());
    std::fs::write(&cookie, "").unwrap();
    let name = cookie.file_name().unwrap().to_str().unwrap();
    bound.write("src/other.rs", "pub fn other() {}\n");
    bound.bind();
    bound.settle();
    assert!(bound.holds("src/other.rs"));
    assert!(!bound.holds(name));
}

#[test]
fn a_cookie_folder_is_never_held_as_a_file_of_the_project() {
    let bound = Bound::new();
    let cookie = cookie::new_path(&bound.counters, bound.fixture.root());
    std::fs::create_dir(&cookie).unwrap();
    std::fs::write(cookie.join("trap.rs"), "pub fn trap() {}\n").unwrap();
    let name = cookie.file_name().unwrap().to_str().unwrap();
    bound.write("src/other.rs", "pub fn other() {}\n");
    bound.bind();
    bound.settle();
    assert!(bound.holds("src/other.rs"));
    assert!(!bound.holds(name));
    assert!(
        !bound.holds(&format!("{name}/trap.rs")),
        "a scan never enters a marker folder"
    );
    std::fs::remove_file(cookie.join("trap.rs")).unwrap();
    crate::watcher_markers::remove_marker(&cookie).unwrap();
}

#[test]
fn a_root_without_a_watcher_is_compared_at_every_bind() {
    let bound = Bound::proven();
    for i in 0..2 {
        let name = format!("src/unwatched{i}.rs");
        bound.write(&name, "pub fn unwatched() {}\n");
        bound.bind_covered(None);
        bound.settle();
        assert!(bound.holds(&name));
    }
}

#[test]
fn a_whole_comparison_asked_for_replaces_the_wait_for_a_cookie() {
    let bound = Bound::proven();
    bound.write("src/lost.rs", "pub fn lost() {}\n");
    bound.bind();
    let cookie = bound.cookie();
    let started = Instant::now();
    bound.fixture.handle.rescan();
    // The build that follows can take longer on a busy machine; only the wait
    // for the cookie has to end early.
    while cookie.exists() {
        assert!(started.elapsed() < COOKIE_WAIT, "it does not wait first");
        std::thread::sleep(Duration::from_millis(1));
    }
    bound.settle();
    assert!(bound.holds("src/lost.rs"));
}

#[test]
fn a_bind_during_a_wait_gets_a_cookie_of_its_own() {
    let bound = Bound::proven();
    bound.bind();
    let first = bound.cookie();
    bound.bind();
    bound.meet_cookie();
    wait_until(|| {
        let rebind = bound.work().rebind.lock();
        rebind
            .waiting
            .as_ref()
            .is_some_and(|waiting| waiting.cookie != first)
    });
    assert!(bound.fixture.handle.view().unwrap().rescanning());
    let before = bound.comparisons();
    bound.meet_cookie();
    bound.settle();
    assert_eq!(bound.comparisons(), before);
}

// APFS refuses such a name.
#[cfg(target_os = "linux")]
#[test]
fn a_heard_name_that_is_not_text_is_compared_like_any_other() {
    use std::os::unix::ffi::OsStrExt;
    let bound = Bound::proven();
    bound.bind();
    let name = b"src/\xff.rs";
    let path = bound.fixture.root().join(std::ffi::OsStr::from_bytes(name));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "pub fn heard() {}\n").unwrap();
    let before = bound.comparisons();
    bound.meet_cookie_after(&[path]);
    bound.settle();
    assert_eq!(bound.comparisons(), before);
    let state = bound.work().checkout.state_now().unwrap();
    assert!(state.get(name).is_some());
}

#[test]
fn what_a_whole_comparison_covered_is_not_compared_again() {
    let bound = Bound::proven();
    let written = bound.write("src/heard.rs", "pub fn heard() {}\n");
    bound.counters.note_heard(&[written]);
    bound.bind_covered(None);
    bound.settle();
    assert!(bound.holds("src/heard.rs"));
    assert!(bound.counters.take_heard().is_empty());
}

#[cfg(unix)]
#[test]
fn a_folder_that_becomes_readable_is_found_at_the_next_bind() {
    use std::os::unix::fs::PermissionsExt;
    let bound = Bound::new();
    bound.write("closed/inside.rs", "pub fn inside() {}\n");
    let closed = bound.fixture.root().join("closed");
    let allow = |mode| {
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    allow(0o000);
    if std::fs::read_dir(&closed).is_ok() {
        // The superuser reads it anyway.
        return;
    }
    bound.bind();
    bound.settle();
    allow(0o755);
    assert!(!bound.holds("closed/inside.rs"));
    bound.bind();
    bound.meet_cookie();
    bound.settle();
    assert!(bound.holds("closed/inside.rs"));
}

#[test]
fn an_old_proof_is_renewed_in_the_background() {
    let bound = Bound::proven();
    let Some(old) = Instant::now().checked_sub(WHOLE_COMPARISON_EVERY) else {
        return;
    };
    bound.work().rebind.lock().proven.as_mut().unwrap().at = old;
    bound.write("src/unreported.rs", "pub fn unreported() {}\n");
    let before = bound.comparisons();
    bound.bind();
    bound.meet_cookie();
    bound.settle();
    wait_until(|| bound.holds("src/unreported.rs"));
    wait_until(|| !bound.work().comparing_in_background.load(Ordering::Acquire));
    assert!(bound.comparisons() > before);
    let renewed = bound.work().rebind.lock().proven.as_ref().unwrap().at;
    assert!(renewed > old + WHOLE_COMPARISON_EVERY / 2);
    assert!(bound.work().rebind.lock().late_reports.is_some());
}

#[test]
fn unreported_changes_are_named_by_kind() {
    let bound = Bound::proven();
    let state = || bound.work().checkout.state_now().unwrap();
    let before = state();
    bound.write(".config/tool.toml", "a = 1\n");
    bound.write("src/new.rs", "pub fn new() {}\n");
    bound.write("src/told/a.rs", "pub fn a() {}\n");
    std::fs::remove_file(bound.fixture.root().join("Cargo.toml")).unwrap();
    let changed = bound.work().checkout.rescan_on_one_thread().unwrap();
    let after = state();
    assert_eq!(
        unreported_kinds(
            &changed,
            &BTreeSet::from([b"src/told".to_vec()]),
            Some(&before),
            Some(&after)
        )
        .unwrap(),
        "new .rs file (1), new .toml file in .config (1), removed .toml file (1)"
    );
    let reported = changed.iter().cloned().collect();
    assert_eq!(
        unreported_kinds(&changed, &reported, Some(&before), Some(&after)),
        None
    );
}

#[test]
fn a_failed_comparison_ends_the_watchers_proof() {
    let bound = Bound::proven();
    let root = bound.fixture.root().to_path_buf();
    let away = root.with_extension("away");
    std::fs::rename(&root, &away).unwrap();
    bound.bind_covered(None);
    wait_until(|| bound.work().checkout.status().uncompared);
    std::fs::rename(&away, &root).unwrap();
    bound.write("src/missed.rs", "pub fn missed() {}\n");
    assert!(bound.work().rebind.lock().proven.is_none());

    bound.bind();
    bound.settle();
    assert!(bound.holds("src/missed.rs"));
}

#[test]
fn a_configure_asks_once() {
    let bound = Bound::new();
    let work = bound.work();
    assert!(!work.configures_have_asked(0));
    work.compare_for_configure(1, None);
    assert!(work.configures_have_asked(1));
    // One that found the checkout held by another thread asked for nothing.
    assert!(!work.configures_have_asked(2));
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[test]
fn cookie_folder_is_invisible_to_git_while_held_and_met_on_backend() {
    use crate::watcher_backend::change_sink::WatcherChangeSink;
    use crate::watcher_backend::create_project_watcher;
    use crate::watcher_filter::{
        run_watcher_thread, watcher_dispatch_channel, RawEventSender, WatcherDispatchEvent,
        WatcherFilterConfig,
    };
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{mpsc, Mutex, RwLock};

    fn run_git(root: &std::path::Path, args: &[&str]) -> std::process::Output {
        let output = Command::new("git")
            .current_dir(root)
            .args(["-c", "core.fsmonitor=false", "--no-optional-locks"])
            .args(args)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    #[derive(Debug, Default)]
    struct RecordedJournal {
        paths: Mutex<Vec<PathBuf>>,
    }
    #[derive(Debug)]
    struct JournalSink(Arc<RecordedJournal>);
    impl WatcherChangeSink for JournalSink {
        fn event_for_root(
            &self,
            event: &notify::Event,
            _: &std::path::Path,
            _: &crate::watcher_filter::SharedGitignore,
        ) {
            self.0
                .paths
                .lock()
                .unwrap()
                .extend(event.paths.iter().cloned());
        }
        fn gap(&self) {}
    }

    struct BackendHolder {
        backend: Option<crate::watcher_backend::ProjectWatcher>,
        stop_forward: Arc<AtomicBool>,
        forwarder: Option<std::thread::JoinHandle<()>>,
    }
    impl Drop for BackendHolder {
        fn drop(&mut self) {
            self.stop_forward.store(true, Ordering::Release);
            self.backend.take();
            if let Some(forwarder) = self.forwarder.take() {
                let _ = forwarder.join();
            }
        }
    }

    struct PipelineGuard {
        shutdown: Arc<AtomicBool>,
        wake: RawEventSender,
        filter: Option<std::thread::JoinHandle<()>>,
        collector_stop: Arc<AtomicBool>,
        collector: Option<std::thread::JoinHandle<()>>,
    }
    impl Drop for PipelineGuard {
        fn drop(&mut self) {
            self.shutdown.store(true, Ordering::SeqCst);
            let _ = self
                .wake
                .send(Ok(notify::Event::new(notify::EventKind::Other)));
            if let Some(filter) = self.filter.take() {
                let _ = filter.join();
            }
            self.collector_stop.store(true, Ordering::Release);
            if let Some(collector) = self.collector.take() {
                let _ = collector.join();
            }
        }
    }

    let bound = Bound::new();
    let root = bound.fixture.root().to_path_buf();
    run_git(&root, &["init", "-q"]);
    run_git(&root, &["config", "user.email", "test@example.invalid"]);
    run_git(&root, &["config", "user.name", "Test"]);
    run_git(&root, &["add", "-A"]);
    run_git(&root, &["commit", "-qm", "initial", "--no-verify"]);
    assert!(
        run_git(&root, &["status", "--porcelain", "--untracked-files=all"])
            .stdout
            .is_empty()
    );

    let counters = bound.counters.clone();
    let journal = Arc::new(RecordedJournal::default());
    counters
        .bash_changes()
        .get_or_init(|| Arc::new(JournalSink(journal.clone())));

    let reported = Arc::new(Mutex::new(Vec::<PathBuf>::new()));
    let collector_stop = Arc::new(AtomicBool::new(false));
    let (dispatch_tx, dispatch_rx) = watcher_dispatch_channel();
    let collector = {
        let reported = reported.clone();
        let collector_stop = collector_stop.clone();
        std::thread::spawn(move || {
            while !collector_stop.load(Ordering::Acquire) {
                let paths = match dispatch_rx.recv_timeout(Duration::from_millis(50)) {
                    Ok(WatcherDispatchEvent::Paths(paths))
                    | Ok(WatcherDispatchEvent::ContentOnlyPaths(paths)) => Some(paths),
                    Ok(WatcherDispatchEvent::PathsWithRemovals { paths, .. }) => Some(paths),
                    Ok(_) => None,
                    Err(crossbeam_channel::RecvTimeoutError::Timeout) => continue,
                    Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
                };
                if let Some(paths) = paths {
                    reported.lock().unwrap().extend(paths);
                }
            }
        })
    };

    let hold_requested = Arc::new(AtomicBool::new(false));
    let in_hold = Arc::new(AtomicBool::new(false));
    let stop_forward = Arc::new(AtomicBool::new(false));
    let shutdown = Arc::new(AtomicBool::new(false));
    let (attached_tx, attached_rx) = mpsc::channel();

    let filter = {
        let root = root.clone();
        let counters = counters.clone();
        let matcher: crate::watcher_filter::SharedGitignore = Arc::new(RwLock::new(None));
        let generation = Arc::new(AtomicU64::new(1));
        let matcher_inner = matcher.clone();
        let generation_inner = generation.clone();
        let shutdown = shutdown.clone();
        let hold_requested = hold_requested.clone();
        let in_hold = in_hold.clone();
        let stop_forward = stop_forward.clone();
        std::thread::spawn(move || {
            run_watcher_thread(
                WatcherFilterConfig::new(root, None),
                Vec::new(),
                matcher,
                generation,
                dispatch_tx,
                shutdown,
                move |root_path, _extra, raw_tx| {
                    let (native_tx, native_rx) = mpsc::channel::<notify::Result<notify::Event>>();
                    let backend = create_project_watcher(
                        root_path.clone(),
                        Vec::new(),
                        native_tx,
                        matcher_inner,
                        generation_inner,
                    )?;
                    // Stand the marker in the checkout root even where `.git`
                    // is watched, so `git status` would list a file marker.
                    counters.bash_flush.set_marker_directory(root_path.clone());
                    raw_tx.set_attachment_root(&root_path);
                    let fwd_tx = raw_tx.clone();
                    let fwd_stop = stop_forward.clone();
                    let fwd_hold = hold_requested.clone();
                    let fwd_in_hold = in_hold.clone();
                    let forwarder = std::thread::spawn(move || {
                        while !fwd_stop.load(Ordering::Acquire) {
                            if fwd_hold.load(Ordering::Acquire) {
                                fwd_in_hold.store(true, Ordering::Release);
                                std::thread::sleep(Duration::from_millis(2));
                                continue;
                            }
                            fwd_in_hold.store(false, Ordering::Release);
                            match native_rx.recv_timeout(Duration::from_millis(10)) {
                                Ok(event) => {
                                    if fwd_tx.send(event).is_err() {
                                        break;
                                    }
                                }
                                Err(mpsc::RecvTimeoutError::Timeout) => {}
                                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                            }
                        }
                    });
                    let wake_sender = raw_tx.clone();
                    let _ = attached_tx.send(wake_sender);
                    Ok::<_, notify::Error>(BackendHolder {
                        backend: Some(backend),
                        stop_forward,
                        forwarder: Some(forwarder),
                    })
                },
            );
        })
    };
    let wake_sender = attached_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("watcher attached");
    let _guard = PipelineGuard {
        shutdown,
        wake: wake_sender,
        filter: Some(filter),
        collector_stop,
        collector: Some(collector),
    };

    // Warm up the real backend and filter on marker folders before binding.
    let warm_deadline = Instant::now() + Duration::from_secs(30);
    while !counters
        .bash_flush
        .wait(&root, Instant::now() + Duration::from_secs(2))
    {
        assert!(
            Instant::now() < warm_deadline,
            "watcher never acknowledged a warm-up flush marker"
        );
    }

    // Hold native events before the filter so the bind cookie stays on disk.
    let hold_deadline = Instant::now() + Duration::from_secs(10);
    in_hold.store(false, Ordering::Release);
    hold_requested.store(true, Ordering::Release);
    while !in_hold.load(Ordering::Acquire) {
        assert!(
            Instant::now() < hold_deadline,
            "forwarder never entered hold"
        );
        std::thread::sleep(Duration::from_millis(2));
    }

    // First bind proves a whole comparison; the second waits on a cookie.
    bound.bind();
    bound.settle();
    assert!(bound.work().rebind.lock().proven.is_some());
    assert!(
        run_git(&root, &["status", "--porcelain", "--untracked-files=all"])
            .stdout
            .is_empty()
    );

    let comparisons_before = bound.comparisons();
    bound.bind();
    let cookie = bound.cookie();
    assert!(cookie.is_dir(), "bind cookie must be an empty folder");
    assert_eq!(cookie.parent(), Some(root.as_path()));
    let status = run_git(&root, &["status", "--porcelain", "--untracked-files=all"]);
    assert!(
        status.stdout.is_empty(),
        "`git status` listed a held bind cookie: {:?}",
        String::from_utf8_lossy(&status.stdout)
    );

    let beside = root.join("beside-cookie.txt");
    std::fs::write(&beside, "beside\n").unwrap();
    let beside_canon = std::fs::canonicalize(&beside).unwrap();
    hold_requested.store(false, Ordering::Release);

    let met_deadline = Instant::now() + Duration::from_secs(15);
    while cookie.exists() || bound.work().rebind.lock().waiting.is_some() {
        assert!(
            Instant::now() < met_deadline,
            "cookie was not met on this backend"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    bound.settle();
    assert_eq!(
        bound.comparisons(),
        comparisons_before,
        "the watcher met the cookie; no whole comparison was needed"
    );

    let seen_deadline = Instant::now() + Duration::from_secs(15);
    loop {
        {
            let paths = reported.lock().unwrap();
            assert!(
                paths
                    .iter()
                    .all(|path| !crate::watcher_markers::is_marker_path(path)),
                "a marker path was reported as a changed file: {paths:?}"
            );
            if paths.contains(&beside) || paths.contains(&beside_canon) {
                break;
            }
        }
        assert!(
            Instant::now() < seen_deadline,
            "beside file was never reported"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let recorded = journal.paths.lock().unwrap().clone();
    assert!(
        recorded
            .iter()
            .all(|path| !crate::watcher_markers::is_marker_path(path)),
        "journal saw a marker path: {recorded:?}"
    );
    assert!(
        recorded.contains(&beside) || recorded.contains(&beside_canon),
        "journal recorded beside file: {recorded:?}"
    );
    let after = run_git(&root, &["status", "--porcelain", "--untracked-files=all"]);
    assert_eq!(
        String::from_utf8_lossy(&after.stdout).trim(),
        "?? beside-cookie.txt"
    );
}
