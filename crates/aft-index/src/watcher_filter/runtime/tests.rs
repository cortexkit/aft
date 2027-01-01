use super::*;
use notify::event::{CreateKind, Flag};
use notify::{Event, EventKind};

const TIMEOUT: Duration = Duration::from_secs(8);

#[test]
fn attachment_grace_ends_only_if_the_watcher_has_not_attached() {
    let mut runtime = WatcherThreadHandle::new(Arc::default(), thread::spawn(|| {}));
    let attached = Arc::new(AtomicBool::new(false));
    runtime.set_attached_flag(attached.clone());
    let deadline = runtime.started_at + WATCHER_STARTUP_GRACE;
    assert!(!runtime.attachment_timed_out(deadline - Duration::from_millis(1)));
    assert!(runtime.attachment_timed_out(deadline));
    attached.store(true, Ordering::Release);
    assert!(!runtime.attachment_timed_out(deadline));
    runtime.shutdown_and_join();
}

#[derive(Clone, Debug)]
pub(in crate::watcher_filter) enum IntakeHook {
    Hold(
        crossbeam_channel::Sender<()>,
        crossbeam_channel::Receiver<()>,
    ),
    HoldOn(
        &'static str,
        crossbeam_channel::Sender<()>,
        crossbeam_channel::Receiver<()>,
    ),
    Panic,
}

impl IntakeHook {
    pub(in crate::watcher_filter) fn run(self, event: &Event) -> Option<Self> {
        match self {
            Self::HoldOn(info, ..) if event.info() != Some(info) => return Some(self),
            Self::Hold(entered, release) | Self::HoldOn(_, entered, release) => {
                let _ = entered.send(());
                let _ = release.recv();
            }
            Self::Panic => panic!("injected filter panic"),
        }
        None
    }
}

struct Root {
    path: PathBuf,
    _directory: tempfile::TempDir,
}

impl Root {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().canonicalize().unwrap();
        Self {
            path,
            _directory: directory,
        }
    }

    fn write(&self, name: &str) -> PathBuf {
        let path = self.path.join(name);
        fs::write(&path, "fn edit() {}\n").unwrap();
        path
    }

    fn cookie(&self, n: u32) -> PathBuf {
        let path = self.path.join(format!(".aft-cookie-123-{n}"));
        fs::write(&path, []).unwrap();
        path
    }
}

fn start<W: Send + 'static>(
    root: &Root,
    intake_hook: Option<IntakeHook>,
    dispatch: Sender<WatcherDispatchEvent>,
    attach: impl FnOnce(PathBuf, Vec<PathBuf>, RawEventSender) -> notify::Result<W> + Send + 'static,
) -> WatcherThreadHandle {
    let mut config = WatcherFilterConfig::new(root.path.clone(), None);
    config.intake_hook = intake_hook;
    let shutdown = Arc::new(AtomicBool::new(false));
    let thread_shutdown = Arc::clone(&shutdown);
    let worker = Arc::new(SharedFilterWorker::default());
    let thread_worker = Arc::clone(&worker);
    let (ready, attached) = mpsc::channel();
    let join = thread::spawn(move || {
        run_shared_watcher(
            config,
            vec![],
            Arc::default(),
            Arc::default(),
            dispatch,
            thread_shutdown,
            move |r, e, tx| {
                let watch = attach(r, e, tx);
                let _ = ready.send(watch.as_ref().map(|_| ()).map_err(ToString::to_string));
                watch
            },
            &thread_worker,
        );
    });
    let mut runtime = WatcherThreadHandle::new(shutdown, join);
    runtime.set_shared_worker(worker);
    attached.recv_timeout(TIMEOUT).expect("attached").unwrap();
    runtime
}

fn start_native(
    root: &Root,
    hook: Option<IntakeHook>,
) -> (WatcherThreadHandle, Receiver<WatcherDispatchEvent>) {
    let (dispatch, events) = watcher_dispatch_channel();
    let runtime = start(root, hook, dispatch, |root, extra, tx| {
        crate::watcher_backend::create_project_watcher(
            root,
            extra,
            tx,
            Arc::default(),
            Arc::default(),
        )
    });
    (runtime, events)
}

fn assert_edit_before_marker(root: &Root, events: &Receiver<WatcherDispatchEvent>, n: u32) {
    let path = root.write(&format!("quiet-{n}.rs"));
    let cookie = root.cookie(n);
    let deadline = Instant::now() + TIMEOUT;
    let mut seen_edit = false;
    loop {
        match events
            .recv_deadline(deadline)
            .expect("quiet root delivered its edit and cookie")
        {
            WatcherDispatchEvent::Paths(paths)
            | WatcherDispatchEvent::ContentOnlyPaths(paths)
            | WatcherDispatchEvent::PathsWithRemovals { paths, .. } => {
                seen_edit |= paths.contains(&path)
            }
            WatcherDispatchEvent::CookieObserved(seen) if seen == cookie => {
                assert!(seen_edit, "the marker overtook the edit");
                return;
            }
            WatcherDispatchEvent::Error(_)
            | WatcherDispatchEvent::RootDeleted
            | WatcherDispatchEvent::RescanRequired(_) => {
                panic!("the quiet root lost its watch or events")
            }
            _ => {}
        }
    }
}

struct HeldRoot {
    runtime: WatcherThreadHandle,
    release: Option<crossbeam_channel::Sender<()>>,
    _root: Root,
    _events: Receiver<WatcherDispatchEvent>,
}

impl HeldRoot {
    fn new() -> Self {
        let root = Root::new();
        let (entered, started) = crossbeam_channel::bounded(1);
        let (release, proceed) = crossbeam_channel::bounded(0);
        let (runtime, events) = start_native(&root, Some(IntakeHook::Hold(entered, proceed)));
        root.write("hold.rs");
        started
            .recv_timeout(TIMEOUT)
            .expect("the filter turn started");
        Self {
            runtime,
            release: Some(release),
            _root: root,
            _events: events,
        }
    }

    fn release(&mut self) {
        self.release.take();
    }
}

#[test]
fn quiet_root_delivers_while_two_filter_turns_are_stalled() {
    let quiet = Root::new();
    let (quiet_runtime, quiet_events) = start_native(&quiet, None);
    let mut first = HeldRoot::new();
    let mut second = HeldRoot::new();
    assert_edit_before_marker(&quiet, &quiet_events, 1);
    first.release();
    second.release();
    first.runtime.shutdown_and_join();
    second.runtime.shutdown_and_join();
    quiet_runtime.shutdown_and_join();
}

#[test]
fn stopping_a_running_turn_joins_only_after_that_turn_finishes() {
    let quiet = Root::new();
    let (quiet_runtime, quiet_events) = start_native(&quiet, None);
    let mut held = HeldRoot::new();
    held.runtime.request_shutdown();
    assert_edit_before_marker(&quiet, &quiet_events, 2);
    held.release();
    assert!(matches!(
        held.runtime.shutdown_and_join_timeout(TIMEOUT),
        WatcherJoinOutcome::Joined
    ));
    quiet_runtime.shutdown_and_join();
}

fn make_event(path: PathBuf) -> Event {
    Event::new(EventKind::Create(CreateKind::File)).add_path(path)
}

fn assert_no_cookie(events: &Receiver<WatcherDispatchEvent>) {
    assert!(!events
        .try_iter()
        .any(|e| matches!(e, WatcherDispatchEvent::CookieObserved(_))));
}

#[test]
fn full_raw_inbox_fences_a_retained_marker_before_the_quiet_root_delivers() {
    let hot = Root::new();
    let quiet = Root::new();
    let (quiet_runtime, quiet_events) = start_native(&quiet, None);
    let (dispatch, events) = watcher_dispatch_channel();
    let (raw_sender, attached) = mpsc::channel();
    let (entered, started) = crossbeam_channel::bounded(1);
    let (release, proceed) = crossbeam_channel::bounded(0);
    let hot_runtime = start(
        &hot,
        Some(IntakeHook::Hold(entered, proceed)),
        dispatch,
        move |_, _, raw| {
            raw_sender.send(raw).unwrap();
            Ok(())
        },
    );
    let raw = attached.recv_timeout(TIMEOUT).unwrap();
    raw.send(Ok(make_event(hot.write("start.rs")))).unwrap();
    started.recv_timeout(TIMEOUT).unwrap();
    raw.send(Ok(make_event(hot.cookie(3)))).unwrap();
    for _ in 0..RAW_INBOX_CAPACITY {
        raw.send(Ok(Event::new(EventKind::Other))).unwrap();
    }
    assert_edit_before_marker(&quiet, &quiet_events, 3);
    drop(release);
    let deadline = Instant::now() + TIMEOUT;
    loop {
        match events
            .recv_deadline(deadline)
            .expect("hot raw overflow recovered")
        {
            WatcherDispatchEvent::RescanRequired(reason) => {
                assert_eq!(reason, RescanReason::RawInboxFull);
                break;
            }
            WatcherDispatchEvent::CookieObserved(_) => panic!("a marker covered a full inbox"),
            _ => {}
        }
    }
    assert_no_cookie(&events);
    hot_runtime.shutdown_and_join();
    quiet_runtime.shutdown_and_join();
}

#[test]
fn a_marker_is_delivered_before_later_events_in_a_busy_inbox() {
    let root = Root::new();
    let edit = root.write("earlier.rs");
    let cookie = root.cookie(7);
    let (dispatch, events) = watcher_dispatch_channel();
    let (entered, reading_later_event) = crossbeam_channel::bounded(1);
    let (release, proceed) = crossbeam_channel::bounded(0);
    let (stop, keep_sending) = mpsc::channel::<()>();
    let (producer, created) = mpsc::channel();
    let earlier = edit.clone();
    let marker = cookie.clone();
    let runtime = start(
        &root,
        Some(IntakeHook::HoldOn("later", entered, proceed)),
        dispatch,
        move |_, _, raw| {
            // Seed a suffix before the first turn can run. When the first
            // later event is being read, another is still in the inbox.
            raw.send(Ok(make_event(earlier))).unwrap();
            raw.send(Ok(make_event(marker))).unwrap();
            raw.send(Ok(Event::new(EventKind::Other).set_info("later")))
                .unwrap();
            raw.send(Ok(Event::new(EventKind::Other))).unwrap();
            producer
                .send(thread::spawn(move || {
                    while keep_sending.recv_timeout(Duration::from_millis(5))
                        == Err(mpsc::RecvTimeoutError::Timeout)
                    {
                        if raw.send(Ok(Event::new(EventKind::Other))).is_err() {
                            break;
                        }
                    }
                }))
                .unwrap();
            Ok(())
        },
    );
    let producer = created.recv_timeout(TIMEOUT).unwrap();
    reading_later_event.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(
        events.recv_timeout(TIMEOUT).unwrap(),
        WatcherDispatchEvent::Paths(vec![edit]),
    );
    assert_eq!(
        events
            .recv_timeout(TIMEOUT)
            .expect("marker covered the earlier edit"),
        WatcherDispatchEvent::CookieObserved(cookie),
    );
    drop(stop);
    producer.join().unwrap();
    drop(release);
    runtime.shutdown_and_join();
}

#[test]
fn a_marker_waits_for_dispatch_backlog_to_be_delivered() {
    let root = Root::new();
    let (dispatch, events) = crossbeam_channel::bounded(1);
    let first = WatcherDispatchEvent::Paths(vec![root.path.join("earlier.rs")]);
    dispatch.send(first.clone()).unwrap();
    let (raw_sender, attached) = mpsc::channel();
    let runtime = start(&root, None, dispatch, move |_, _, raw| {
        raw_sender.send(raw).unwrap();
        Ok(())
    });
    let raw = attached.recv_timeout(TIMEOUT).unwrap();
    let counters = crate::watcher_backend::counters::watcher_counters_for_root(&root.path);
    let edit = root.write("later.rs");
    let cookie = root.cookie(4);
    let (notify, received) = crossbeam_channel::bounded(1);
    counters.expect_cookie(
        cookie.clone(),
        Box::new(move |breaks| notify.send(breaks).unwrap()),
    );
    raw.send(Ok(make_event(edit.clone()))).unwrap();
    raw.send(Ok(make_event(cookie))).unwrap();
    let deadline = Instant::now() + TIMEOUT;
    while counters.dispatch_backlog() == 0 {
        assert!(Instant::now() < deadline, "the edit was not held");
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        received.recv_timeout(Duration::from_millis(50)),
        Err(crossbeam_channel::RecvTimeoutError::Timeout)
    );
    assert_eq!(events.recv_timeout(TIMEOUT).unwrap(), first);
    assert_eq!(
        events.recv_timeout(TIMEOUT).unwrap(),
        WatcherDispatchEvent::Paths(vec![edit])
    );
    received.recv_timeout(TIMEOUT).unwrap();
    runtime.shutdown_and_join();
}

#[test]
fn a_final_error_waits_for_full_dispatch_and_keeps_retained_edits() {
    let root = Root::new();
    let (dispatch, events) = crossbeam_channel::bounded(1);
    let first = WatcherDispatchEvent::Paths(vec![root.path.join("earlier.rs")]);
    dispatch.send(first.clone()).unwrap();
    let (raw_sender, attached) = mpsc::channel();
    let runtime = start(&root, None, dispatch, move |_, _, raw| {
        raw_sender.send(raw).unwrap();
        Ok(())
    });
    let raw = attached.recv_timeout(TIMEOUT).unwrap();
    let edit = root.write("later.rs");
    raw.send(Ok(make_event(edit.clone()))).unwrap();
    raw.send_terminal_error(notify::Error::generic("injected completion error"));
    // Let the filter reach final dispatch while the consumer is still blocked.
    let counters = crate::watcher_backend::counters::watcher_counters_for_root(&root.path);
    let deadline = Instant::now() + TIMEOUT;
    while counters.dispatch_backlog() < 2 {
        assert!(Instant::now() < deadline, "final dispatch did not park");
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(events.recv_timeout(TIMEOUT).unwrap(), first);
    assert_eq!(
        events.recv_timeout(TIMEOUT).unwrap(),
        WatcherDispatchEvent::Paths(vec![edit])
    );
    assert_eq!(
        events.recv_timeout(TIMEOUT).unwrap(),
        WatcherDispatchEvent::Error("injected completion error".into())
    );
    assert_eq!(
        events.recv_timeout(TIMEOUT),
        Err(crossbeam_channel::RecvTimeoutError::Disconnected)
    );
    runtime.shutdown_and_join();
}

#[test]
fn native_loss_fences_later_events_and_preserves_its_reason() {
    let root = Root::new();
    let (dispatch, events) = watcher_dispatch_channel();
    let (raw_sender, attached) = mpsc::channel();
    let runtime = start(&root, None, dispatch, move |_, _, raw| {
        raw_sender.send(raw).unwrap();
        Ok(())
    });
    let raw = attached.recv_timeout(TIMEOUT).unwrap();
    for (info, reason) in [
        ("rescan: kernel dropped", RescanReason::KernelDropped),
        ("rescan: user dropped", RescanReason::UserDropped),
        (
            "rescan: native mailbox full",
            RescanReason::NativeMailboxFull,
        ),
    ] {
        raw.send(Ok(Event::new(EventKind::Other)
            .set_flag(Flag::Rescan)
            .set_info(info)))
            .unwrap();
        raw.send(Ok(make_event(root.write("untrusted.rs"))))
            .unwrap();
        assert_eq!(
            events.recv_timeout(TIMEOUT).unwrap(),
            WatcherDispatchEvent::RescanRequired(reason)
        );
    }
    assert!(events.is_empty());
    runtime.shutdown_and_join();
}

#[test]
fn terminal_error_rechecks_the_root_even_with_full_dispatch() {
    let root = Root::new();
    let (dispatch, events) = crossbeam_channel::bounded(1);
    let first = WatcherDispatchEvent::Paths(vec![root.path.join("earlier.rs")]);
    dispatch.send(first.clone()).unwrap();
    let (raw_sender, attached) = mpsc::channel();
    let (entered, running) = crossbeam_channel::bounded(1);
    let (release, proceed) = crossbeam_channel::bounded(0);
    let runtime = start(
        &root,
        Some(IntakeHook::Hold(entered, proceed)),
        dispatch,
        move |_, _, raw| {
            raw_sender.send(raw).unwrap();
            Ok(())
        },
    );
    let raw = attached.recv_timeout(TIMEOUT).unwrap();
    raw.send(Ok(Event::new(EventKind::Other))).unwrap();
    running.recv_timeout(TIMEOUT).unwrap();
    fs::remove_dir(&root.path).unwrap();
    raw.send_terminal_error(notify::Error::generic("injected completion error"));
    drop(release);
    assert_eq!(events.recv_timeout(TIMEOUT).unwrap(), first);
    assert_eq!(
        events.recv_timeout(TIMEOUT).unwrap(),
        WatcherDispatchEvent::RootDeleted
    );
    runtime.shutdown_and_join();
}

#[test]
fn a_panicking_filter_stops_only_its_root_and_reports_the_error() {
    let doomed = Root::new();
    let quiet = Root::new();
    let (doomed_runtime, doomed_events) = start_native(&doomed, Some(IntakeHook::Panic));
    let (quiet_runtime, quiet_events) = start_native(&quiet, None);
    doomed.write("trigger.rs");
    assert_eq!(
        doomed_events.recv_timeout(TIMEOUT).unwrap(),
        WatcherDispatchEvent::Error("watcher filter panicked".to_owned())
    );
    assert_edit_before_marker(&quiet, &quiet_events, 5);
    assert!(matches!(
        doomed_runtime.shutdown_and_join_timeout(TIMEOUT),
        WatcherJoinOutcome::Joined
    ));
    quiet_runtime.shutdown_and_join();
}

#[test]
fn native_stop_is_signaled_without_waiting_for_a_filter_or_native_join() {
    let watched = Root::new();
    let quiet = Root::new();
    let (quiet_runtime, quiet_events) = start_native(&quiet, None);
    let (dispatch, _events) = watcher_dispatch_channel();
    let (entered, running) = crossbeam_channel::bounded(1);
    let (release, proceed) = crossbeam_channel::bounded(0);
    let (stop_native, native_stop) = crossbeam_channel::bounded(1);
    let (native_release, native_proceed) = crossbeam_channel::bounded::<()>(0);
    let (report, stopped) = crossbeam_channel::bounded(1);
    let runtime = start(
        &watched,
        Some(IntakeHook::Hold(entered, proceed)),
        dispatch,
        move |_, _, raw| {
            let exit = raw.register_native_stop(move || {
                let _ = stop_native.try_send(());
            });
            let native = thread::spawn(move || {
                let _exit = exit;
                native_stop.recv().unwrap();
                report.send(()).unwrap();
                let _ = native_proceed.recv();
            });
            raw.send(Ok(Event::new(EventKind::Other))).unwrap();
            struct JoinNative(Option<JoinHandle<()>>);
            impl Drop for JoinNative {
                fn drop(&mut self) {
                    let _ = self.0.take().unwrap().join();
                }
            }
            Ok(JoinNative(Some(native)))
        },
    );
    running.recv_timeout(TIMEOUT).unwrap();
    runtime.request_shutdown();
    stopped
        .recv_timeout(TIMEOUT)
        .expect("native stop does not wait for the held turn");
    drop(release);
    let WatcherJoinOutcome::TimedOut(runtime) =
        runtime.shutdown_and_join_timeout(Duration::from_millis(100))
    else {
        panic!("a running native thread was reported joined")
    };
    assert_edit_before_marker(&quiet, &quiet_events, 6);
    drop(native_release);
    assert!(matches!(
        runtime.shutdown_and_join_timeout(Duration::from_secs(1)),
        WatcherJoinOutcome::Joined
    ));
    quiet_runtime.shutdown_and_join();
}
