//! What the filter has noted by the time a cookie arrives.

use super::runtime::wake_for_shutdown;
use super::*;
use crate::watcher_backend::counters::WatcherCounters;
use notify::event::{CreateKind, DataChange, MetadataKind, ModifyKind};
use notify::{Event, EventKind};
use std::thread::JoinHandle;

struct Fixture {
    root: PathBuf,
    counters: Arc<WatcherCounters>,
    raw: RawEventSender,
    dispatched: Receiver<WatcherDispatchEvent>,
    shutdown: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    _temp: tempfile::TempDir,
}

impl Fixture {
    fn new(rules: &[&str]) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let mut builder = ignore::gitignore::GitignoreBuilder::new(&root);
        for rule in rules {
            builder.add_line(None, rule).unwrap();
        }
        let matcher = Arc::new(RwLock::new(Some(Arc::new(builder.build().unwrap().into()))));
        let config = WatcherFilterConfig::new(root.clone(), None);
        let counters = Arc::clone(&config.counters);
        let (tx, dispatched) = watcher_dispatch_channel();
        let (raw, raw_rx) = raw_event_channel();
        let shutdown = Arc::new(AtomicBool::new(false));
        let mut filter = WatcherFilterThread::new(
            config,
            matcher,
            Arc::new(AtomicU64::new(0)),
            tx,
            Arc::clone(&shutdown),
        );
        let thread = thread::spawn(move || filter.run(raw_rx));
        Self {
            root,
            counters,
            raw,
            dispatched,
            shutdown,
            thread: Some(thread),
            _temp: temp,
        }
    }

    fn write(&self, relative: &str) -> PathBuf {
        let path = self.root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "text\n").unwrap();
        path
    }

    fn event(&self, kind: EventKind, path: PathBuf) {
        self.raw.send(Ok(Event::new(kind).add_path(path))).unwrap();
    }

    /// Sends a cookie and returns every dispatched event up to and including
    /// its report.
    fn up_to_a_cookie(&self) -> Vec<WatcherDispatchEvent> {
        let cookie = crate::watcher_backend::cookie::new_path(&self.counters, &self.root);
        fs::write(&cookie, "").unwrap();
        self.event(EventKind::Create(CreateKind::File), cookie.clone());
        let mut events = Vec::new();
        loop {
            let event = self
                .dispatched
                .recv_timeout(Duration::from_secs(30))
                .unwrap();
            let done = event == WatcherDispatchEvent::CookieObserved(cookie.clone());
            events.push(event);
            if done {
                assert!(!cookie.exists(), "the filter removes the cookie");
                return events;
            }
        }
    }

    /// The paths heard, below the root.
    fn heard(&self) -> Vec<PathBuf> {
        let heard = self.counters.take_heard();
        let relative = heard
            .iter()
            .map(|path| path.strip_prefix(&self.root).unwrap());
        relative.map(Path::to_path_buf).collect()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        wake_for_shutdown(&self.shutdown, false);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

const WRITTEN: EventKind = EventKind::Modify(ModifyKind::Data(DataChange::Content));

#[test]
fn every_reported_path_is_noted_before_a_later_cookie_arrives() {
    let fixture = Fixture::new(&["ignored/"]);
    // The filter's start counts as a break, so it has to be over before the
    // count is read below.
    fixture.up_to_a_cookie();
    for path in [
        "src/a.rs",
        ".alfonso/plan.md",
        "ignored/b.rs",
        "node_modules/c.js",
    ] {
        let path = fixture.write(path);
        fixture.event(WRITTEN, path);
    }
    let cookie = crate::watcher_backend::cookie::new_path(&fixture.counters, &fixture.root);
    let (tx, arrived) = mpsc::channel();
    let counters = Arc::downgrade(&fixture.counters);
    fixture.counters.expect_cookie(
        cookie.clone(),
        Box::new(move |breaks| {
            let heard = counters.upgrade().unwrap().take_heard();
            tx.send((breaks, heard)).unwrap();
        }),
    );
    fs::write(&cookie, "").unwrap();
    let before = fixture.counters.reporting_breaks();
    fixture.event(EventKind::Create(CreateKind::File), cookie.clone());
    let (breaks, heard) = arrived.recv_timeout(Duration::from_secs(30)).unwrap();
    assert_eq!(breaks, before);
    assert_eq!(
        heard.into_iter().collect::<Vec<_>>(),
        [
            fixture.root.join(".alfonso/plan.md"),
            fixture.root.join("src/a.rs")
        ]
    );
    assert!(!cookie.exists(), "the filter removes the cookie");
    // The drain hears of the paths, but not of a cookie that was expected.
    assert_eq!(fixture.up_to_a_cookie().len(), 2);
}

#[test]
fn a_permission_change_is_noted_but_not_reported() {
    let fixture = Fixture::new(&["ignored/"]);
    let kind = EventKind::Modify(ModifyKind::Metadata(MetadataKind::Ownership));
    for path in ["src/lib.rs", "ignored/a.rs", "target/b.rs"] {
        let path = fixture.write(path);
        fixture.event(kind, path);
    }
    assert_eq!(fixture.up_to_a_cookie().len(), 1);
    assert_eq!(fixture.heard(), [Path::new("src/lib.rs")]);
}

#[test]
fn a_new_watcher_and_changed_rules_break_the_reports() {
    let counters = WatcherCounters::default();
    counters.set_backend_exclusions(1, Vec::new(), Vec::new());
    let before = counters.reporting_breaks().unwrap();
    counters.set_backend_exclusions(1, Vec::new(), Vec::new());
    assert_eq!(counters.reporting_breaks(), Some(before));
    counters.set_backend_exclusions(2, Vec::new(), Vec::new());
    assert!(counters.reporting_breaks().unwrap() > before);

    let fixture = Fixture::new(&[]);
    fixture.up_to_a_cookie();
    assert!(fixture.counters.reporting_breaks().unwrap() > 0);
}

#[test]
fn a_drop_before_a_cookie_is_a_break_by_the_time_the_cookie_is_reported() {
    for info in ["rescan: user dropped", "rescan: kernel dropped"] {
        let fixture = Fixture::new(&[]);
        fixture.up_to_a_cookie();
        let before = fixture.counters.reporting_breaks().unwrap();
        fixture
            .raw
            .send(Ok(Event::new(EventKind::Other)
                .set_flag(notify::event::Flag::Rescan)
                .set_info(info)))
            .unwrap();
        // The recovery is still to be asked for, but whoever waits for the
        // cookie learns now that events were lost.
        let cookie = crate::watcher_backend::cookie::new_path(&fixture.counters, &fixture.root);
        let (tx, arrived) = mpsc::channel();
        fixture.counters.expect_cookie(
            cookie.clone(),
            Box::new(move |breaks| tx.send(breaks).unwrap()),
        );
        fs::write(&cookie, "").unwrap();
        fixture.event(EventKind::Create(CreateKind::File), cookie);
        let breaks = arrived.recv_timeout(Duration::from_secs(30)).unwrap();
        assert!(breaks.unwrap() > before);
        assert!(fixture.dispatched.is_empty());
    }
}

#[test]
fn an_error_for_one_folder_reports_that_folder_and_breaks_the_reports() {
    for kind in [
        std::io::ErrorKind::PermissionDenied,
        std::io::ErrorKind::NotFound,
    ] {
        let fixture = Fixture::new(&[]);
        fixture.up_to_a_cookie();
        let before = fixture.counters.reporting_breaks().unwrap();
        let blocked = fixture.root.join("blocked");
        fs::create_dir(&blocked).unwrap();
        let error = notify::Error::io(std::io::Error::from(kind)).add_path(blocked.clone());
        fixture.raw.send(Err(error)).unwrap();
        let events = fixture.up_to_a_cookie();
        assert!(
            matches!(
                events[..],
                [
                    WatcherDispatchEvent::Paths(_),
                    WatcherDispatchEvent::CookieObserved(_)
                ]
            ),
            "{events:?}"
        );
        assert_eq!(fixture.heard(), [Path::new("blocked")]);
        assert!(fixture.counters.reporting_breaks().unwrap() > before);
    }
}

#[test]
fn an_error_that_is_not_for_folders_below_the_root_stops_the_filter() {
    let denied = || notify::Error::io(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
    let limit = || notify::Error::new(notify::ErrorKind::MaxFilesWatch);
    type Build = fn(notify::Error, &Path) -> notify::Error;
    let cases: [(notify::Error, Build); 5] = [
        (denied(), |error, _| error),
        (denied(), |error, root| error.add_path(root.to_path_buf())),
        (denied(), |error, root| {
            error
                .add_path(root.join("blocked"))
                .add_path(root.to_path_buf())
        }),
        (denied(), |error, root| {
            error.add_path(root.join("..").join("other"))
        }),
        (limit(), |error, root| error.add_path(root.join("blocked"))),
    ];
    for (error, build) in cases {
        let fixture = Fixture::new(&[]);
        fixture.up_to_a_cookie();
        let error = build(error, &fixture.root);
        let text = error.to_string();
        fixture.raw.send(Err(error)).unwrap();
        assert_eq!(
            fixture
                .dispatched
                .recv_timeout(Duration::from_secs(30))
                .unwrap(),
            WatcherDispatchEvent::Error(text)
        );
    }
}

#[test]
fn a_cookie_in_the_confirmed_marker_folder_is_reported() {
    let fixture = Fixture::new(&[]);
    let git = fixture.root.join(".git");
    fs::create_dir(&git).unwrap();
    fixture
        .counters
        .bash_flush
        .set_marker_directory(git.clone());
    assert_eq!(
        crate::watcher_backend::cookie::folder(&fixture.counters, &fixture.root),
        git
    );
    assert_eq!(fixture.up_to_a_cookie().len(), 1);
}
