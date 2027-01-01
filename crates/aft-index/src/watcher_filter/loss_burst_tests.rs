//! What the filter does between the loss of events and the recovery it asks
//! for. Waits a test must not run into are an hour long.

use super::runtime::wake_for_shutdown;
use super::*;
use crate::watcher_backend::change_sink::WatcherChangeSink;
use crate::watcher_backend::counters::WatcherCounters;
use notify::event::{CreateKind, DataChange, ModifyKind};
use notify::{Event, EventKind};
use std::thread::JoinHandle;

const NEVER: Duration = Duration::from_secs(3600);
const LONG: Duration = Duration::from_secs(60);

/// Stands in for the shell's record of changed files.
#[derive(Debug, Default)]
struct Journal {
    events: Mutex<Vec<PathBuf>>,
    gaps: AtomicU64,
}

#[derive(Debug)]
struct Sink(Arc<Journal>);

impl WatcherChangeSink for Sink {
    fn event_for_root(&self, event: &Event, _: &Path, _: &SharedGitignore) {
        self.0.events.lock().unwrap().extend(event.paths.clone());
    }
    fn gap(&self) {
        self.0.gaps.fetch_add(1, Ordering::SeqCst);
    }
}

struct Fixture {
    root: PathBuf,
    counters: Arc<WatcherCounters>,
    journal: Arc<Journal>,
    raw: Option<RawEventSender>,
    dispatched: Receiver<WatcherDispatchEvent>,
    shutdown: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    _temp: tempfile::TempDir,
}

impl Fixture {
    fn new(quiet: Duration, at_most: Duration) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let config = WatcherFilterConfig::new(root.clone(), None);
        let counters = Arc::clone(&config.counters);
        let journal = Arc::<Journal>::default();
        counters
            .bash_changes()
            .get_or_init(|| Arc::new(Sink(Arc::clone(&journal))));
        let (tx, dispatched) = watcher_dispatch_channel();
        let (raw, raw_rx) = raw_event_channel();
        let shutdown = Arc::new(AtomicBool::new(false));
        let mut filter = WatcherFilterThread::new(
            config,
            Arc::new(RwLock::new(None)),
            Arc::new(AtomicU64::new(0)),
            tx,
            Arc::clone(&shutdown),
        );
        filter.loss_burst.quiet = quiet;
        filter.loss_burst.at_most = at_most;
        let thread = thread::spawn(move || filter.run(raw_rx));
        Self {
            root,
            counters,
            journal,
            raw: Some(raw),
            dispatched,
            shutdown,
            thread: Some(thread),
            _temp: temp,
        }
    }

    fn send(&self, event: Event) {
        self.raw.as_ref().unwrap().send(Ok(event)).unwrap();
    }

    fn lose_events(&self) {
        self.send(Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan));
    }

    fn write(&self, name: &str) -> PathBuf {
        let path = self.root.join(name);
        fs::write(&path, "text\n").unwrap();
        self.send(
            Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Content)))
                .add_path(path.clone()),
        );
        path
    }

    fn wait_until(&self, what: &str, done: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + LONG;
        while !done(self) {
            assert!(Instant::now() < deadline, "{what}");
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// Waits until the filter has read `count` losses.
    fn lost(&self, count: u64) {
        self.wait_until("the filter reads the loss", |fixture| {
            fixture.counters.snapshot().overflows_total == count
        });
    }

    /// Sends a cookie file and returns the count of reporting breaks that its
    /// waiter was told.
    fn cookie_answer(&self) -> Option<u64> {
        let cookie = crate::watcher_backend::cookie::new_path(&self.counters, &self.root);
        let (tx, answered) = mpsc::channel();
        self.counters.expect_cookie(
            cookie.clone(),
            Box::new(move |breaks| tx.send(breaks).unwrap()),
        );
        fs::write(&cookie, "").unwrap();
        self.send(Event::new(EventKind::Create(CreateKind::File)).add_path(cookie.clone()));
        let breaks = answered.recv_timeout(LONG).unwrap();
        assert!(!cookie.exists(), "the filter removes the cookie");
        breaks
    }

    /// Ends the burst by ending the native channel, and returns everything
    /// the filter dispatched.
    fn dispatched_until_the_end(mut self) -> Vec<WatcherDispatchEvent> {
        self.raw = None;
        self.thread.take().unwrap().join().unwrap();
        self.dispatched.try_iter().collect()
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

fn recoveries(events: &[WatcherDispatchEvent]) -> usize {
    events
        .iter()
        .filter(|event| matches!(event, WatcherDispatchEvent::RescanRequired(_)))
        .count()
}

#[test]
fn a_burst_that_loses_events_twice_asks_for_one_recovery_and_is_pending_until_then() {
    let fixture = Fixture::new(NEVER, NEVER);
    let counters = Arc::clone(&fixture.counters);
    assert!(!counters.query_delivery_pending());
    fixture.lose_events();
    fixture.lost(1);
    assert!(
        counters.query_delivery_pending(),
        "pending from the first loss"
    );
    for file in 0..50 {
        fixture.write(&format!("file{file}.rs"));
    }
    fixture.lose_events();
    fixture.lost(2);
    fixture.write("after.rs");
    // The events before the answered cookie are read.
    fixture.cookie_answer();
    assert!(counters.query_delivery_pending());
    assert!(
        fixture.dispatched.is_empty(),
        "neither single events nor a recovery while the burst goes on"
    );

    let events = fixture.dispatched_until_the_end();
    assert_eq!(recoveries(&events), 1, "{events:?}");
    assert!(
        events.iter().all(|event| !is_path_batch(event)),
        "{events:?}"
    );
    assert!(!counters.query_delivery_pending());
    assert!(counters.snapshot().loss_unrecovered);
}

#[test]
fn the_recovery_is_asked_for_once_the_burst_is_quiet() {
    let fixture = Fixture::new(Duration::from_millis(200), NEVER);
    fixture.lose_events();
    fixture.lost(1);
    let written = Instant::now();
    fixture.write("last.rs");
    assert!(matches!(
        fixture.dispatched.recv_timeout(LONG).unwrap(),
        WatcherDispatchEvent::RescanRequired(RescanReason::Unknown)
    ));
    assert!(written.elapsed() >= Duration::from_millis(200));
    // The filter works on single events again.
    fixture.wait_until("the burst ends", |fixture| {
        !fixture.counters.loss_burst_open()
    });
    let path = fixture.write("later.rs");
    assert_eq!(
        fixture.dispatched.recv_timeout(LONG).unwrap(),
        WatcherDispatchEvent::ContentOnlyPaths(vec![path])
    );
}

#[test]
fn a_burst_that_never_pauses_still_gets_its_recovery() {
    let fixture = Fixture::new(NEVER, Duration::from_millis(200));
    fixture.lose_events();
    fixture.lost(1);
    let deadline = Instant::now() + LONG;
    while fixture.dispatched.is_empty() {
        assert!(Instant::now() < deadline, "no recovery was asked for");
        fixture.write("busy.rs");
        thread::sleep(Duration::from_millis(5));
    }
    assert!(matches!(
        fixture.dispatched.recv().unwrap(),
        WatcherDispatchEvent::RescanRequired(_)
    ));
}

/// Shell commands and `aft_inspect` wait for a flush marker. A session that
/// connects to the project waits for a cookie file. Neither may have to wait
/// for the end of a burst.
#[test]
fn markers_are_answered_while_the_recovery_waits_for_the_burst_to_end() {
    let fixture = Fixture::new(NEVER, NEVER);
    fixture.cookie_answer();
    fixture.lose_events();
    fixture.lost(1);
    let written = fixture.write("written.rs");

    let marker = |event: Event| fixture.send(event);
    thread::scope(|scope| {
        let flush = Arc::clone(&fixture.counters.bash_flush);
        let root = fixture.root.clone();
        let waiting = scope.spawn(move || flush.wait(&root, Instant::now() + LONG));
        // The native watcher is missing here, so report the marker file.
        let deadline = Instant::now() + LONG;
        while !waiting.is_finished() {
            assert!(Instant::now() < deadline, "the marker was not answered");
            for entry in fs::read_dir(&fixture.root).unwrap() {
                let path = entry.unwrap().path();
                if crate::watcher_backend::flush::is_marker_path(&path) {
                    marker(Event::new(EventKind::Create(CreateKind::File)).add_path(path));
                }
            }
            thread::sleep(Duration::from_millis(1));
        }
        assert!(waiting.join().unwrap());
    });
    // The command's report names what changed before the marker.
    assert_eq!(*fixture.journal.events.lock().unwrap(), [written]);
    assert_eq!(fixture.journal.gaps.load(Ordering::SeqCst), 1);

    // The filter reports the events of a burst to nobody. A reader that has
    // compared the files itself must learn that, or it would believe that
    // nothing changed since.
    let before = fixture.cookie_answer();
    assert!(before.is_some());
    fixture.write("again.rs");
    assert_ne!(fixture.cookie_answer(), before);
    assert!(fixture.counters.take_heard().is_empty());
    assert!(fixture.dispatched.is_empty());
}

/// Files of a new folder are not looked up during a burst, so the shell's
/// record says that it may miss some.
#[test]
fn a_folder_that_arrives_during_the_burst_leaves_a_gap_in_the_shell_record() {
    let fixture = Fixture::new(NEVER, NEVER);
    fixture.lose_events();
    fixture.lost(1);
    let folder = fixture.root.join("folder");
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("inside.rs"), "").unwrap();
    fixture.send(
        Event::new(EventKind::Create(CreateKind::Folder))
            .set_info(DIRECTORY_ARRIVAL_INFO)
            .add_path(folder),
    );
    fixture.cookie_answer();
    assert_eq!(fixture.journal.gaps.load(Ordering::SeqCst), 2);
    assert_eq!(fixture.counters.snapshot().directory_arrivals_total, 0);
}

#[test]
fn a_loss_during_a_recovery_is_covered_by_the_one_that_follows_its_burst() {
    let fixture = Fixture::new(NEVER, NEVER);
    let counters = Arc::clone(&fixture.counters);
    counters.start_rescan();
    counters.begin_rescan(RescanReason::Unknown);
    fixture.lose_events();
    fixture.lost(1);
    // The running recovery ends without repeating itself, and does not count
    // the loss as recovered.
    assert_eq!(counters.finish_rescan_walk(), None);
    assert!(!counters.take_checkout_watcher_gap());
    assert!(counters.snapshot().loss_unrecovered);
    assert!(counters.query_delivery_pending());
    assert_eq!(recoveries(&fixture.dispatched_until_the_end()), 1);
}

/// A replaced watcher cannot ask for its recovery any more, so the one that
/// takes over is told.
#[test]
fn a_thread_that_stops_during_the_burst_leaves_the_recovery_to_its_successor() {
    let fixture = Fixture::new(NEVER, NEVER);
    let counters = Arc::clone(&fixture.counters);
    fixture.lose_events();
    fixture.lost(1);
    drop(fixture);
    assert!(!counters.loss_burst_open());
    assert_eq!(counters.abandon_rescan_walk(), Some(RescanReason::Unknown));
    assert_eq!(counters.abandon_rescan_walk(), None);
}
