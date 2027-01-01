use std::sync::mpsc;
use std::time::{Duration, Instant};

use super::*;

const WAIT: Duration = Duration::from_secs(5);

fn attach(
    slot: &'static ReaderSlot,
    root: &Path,
    panic_on_event: bool,
) -> (
    NativeWatcher,
    mpsc::Receiver<Event>,
    mpsc::Receiver<notify::Error>,
) {
    attach_with_init(slot, root, panic_on_event, open_inotify)
}

fn attach_with_init(
    slot: &'static ReaderSlot,
    root: &Path,
    panic_on_event: bool,
    init: impl FnOnce() -> io::Result<OwnedFd>,
) -> (
    NativeWatcher,
    mpsc::Receiver<Event>,
    mpsc::Receiver<notify::Error>,
) {
    let (events, rx) = mpsc::channel();
    let (failure, failed) = mpsc::channel();
    let mut watch = NativeWatcher::new_with_init(
        slot,
        move |event| {
            assert!(!panic_on_event, "test delivery callback panicked");
            let _ = events.send(event.unwrap());
        },
        move |error| {
            let _ = failure.send(error);
        },
        init,
    )
    .unwrap();
    watch.watch(root, RecursiveMode::NonRecursive).unwrap();
    (watch, rx, failed)
}

fn check_edit(root: &Path, rx: &mpsc::Receiver<Event>, file: &str) {
    let path = root.join(file);
    std::fs::write(&path, "updated").unwrap();
    expect_edit(&path, rx);
}

fn expect_edit(path: &Path, rx: &mpsc::Receiver<Event>) {
    let end = Instant::now() + WAIT;
    loop {
        let event = rx
            .recv_timeout(end.saturating_duration_since(Instant::now()))
            .unwrap();
        if event
            .paths
            .iter()
            .any(|seen| seen.file_name() == path.file_name())
        {
            assert_eq!(event.paths, [path]);
            return;
        }
    }
}

#[test]
fn panicking_delivery_fails_only_its_source() {
    static SLOT: ReaderSlot = parking_lot::const_mutex(None);
    let hot = tempfile::tempdir().unwrap();
    let quiet = tempfile::tempdir().unwrap();
    let (hot_watch, _hot_events, hot_failed) = attach(&SLOT, hot.path(), true);
    let (quiet_watch, quiet_events, quiet_failed) = attach(&SLOT, quiet.path(), false);
    assert!(Arc::ptr_eq(&hot_watch.reader, &quiet_watch.reader));

    std::fs::write(hot.path().join("panic.txt"), "panic").unwrap();
    assert!(hot_failed
        .recv_timeout(WAIT)
        .unwrap()
        .to_string()
        .contains("delivery panicked"));
    check_edit(quiet.path(), &quiet_events, "still-live.txt");
    assert!(matches!(
        quiet_failed.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));
}

#[test]
fn reader_exit_reports_all_sources_and_an_old_drop_cannot_unpublish_the_replacement() {
    static SLOT: ReaderSlot = parking_lot::const_mutex(None);
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let c = tempfile::tempdir().unwrap();
    let d = tempfile::tempdir().unwrap();
    let (old_a, _, failed_a) = attach(&SLOT, a.path(), false);
    let (old_b, _, failed_b) = attach(&SLOT, b.path(), false);
    assert!(Arc::ptr_eq(&old_a.reader, &old_b.reader));

    old_a.reader.force_wait_error.store(true, Ordering::Release);
    old_a.reader.wake();
    for failed in [failed_a, failed_b] {
        let error = failed.recv_timeout(WAIT).unwrap();
        assert!(
            matches!(error.kind, notify::ErrorKind::Io(error) if error.raw_os_error() == Some(libc::EIO))
        );
    }

    let (live_c, events_c, _failed_c) = attach(&SLOT, c.path(), false);
    assert!(!Arc::ptr_eq(&live_c.reader, &old_a.reader));
    drop(old_a);
    drop(old_b);
    let (live_d, events_d, _failed_d) = attach(&SLOT, d.path(), false);
    assert!(Arc::ptr_eq(&live_c.reader, &live_d.reader));
    check_edit(c.path(), &events_c, "continued.txt");
    check_edit(d.path(), &events_d, "new-attachment.txt");
}

fn limit_instances_to(count: usize) -> impl FnMut() -> io::Result<OwnedFd> {
    let mut remaining = count;
    move || {
        if remaining == 0 {
            return Err(io::Error::from_raw_os_error(libc::EMFILE));
        }
        remaining -= 1;
        open_inotify()
    }
}

#[test]
fn exhausted_instances_share_the_least_loaded_queue() {
    static SLOT: ReaderSlot = parking_lot::const_mutex(None);
    let mut init = limit_instances_to(2);
    let dirs = (0..4)
        .map(|_| tempfile::tempdir().unwrap())
        .collect::<Vec<_>>();
    let (a, a_events, _) = attach_with_init(&SLOT, dirs[0].path(), false, &mut init);
    let (b, _, _) = attach_with_init(&SLOT, dirs[1].path(), false, &mut init);
    let (c, c_events, _) = attach_with_init(&SLOT, dirs[2].path(), false, &mut init);
    let (d, d_events, _) = attach_with_init(&SLOT, dirs[3].path(), false, &mut init);
    assert!(
        !Arc::ptr_eq(&a.source, &b.source),
        "projects normally get private queues"
    );
    assert!(Arc::ptr_eq(&a.source, &c.source));
    assert!(
        Arc::ptr_eq(&b.source, &d.source),
        "choose the less loaded queue"
    );
    check_edit(dirs[2].path(), &c_events, "third.txt");
    check_edit(dirs[0].path(), &a_events, "first.txt");
    check_edit(dirs[3].path(), &d_events, "fourth.txt");
}

#[test]
fn overlapping_projects_both_see_edits_and_survive_detaching_the_first_subscriber() {
    static SLOT: ReaderSlot = parking_lot::const_mutex(None);
    let mut init = limit_instances_to(1);
    let dir = tempfile::tempdir().unwrap();
    let nested = dir.path().join("nested");
    let alias = dir.path().join("alias");
    std::fs::create_dir(&nested).unwrap();
    std::os::unix::fs::symlink(&nested, &alias).unwrap();
    let (mut parent, parent_events, _) = attach_with_init(&SLOT, dir.path(), false, &mut init);
    parent.watch(&nested, RecursiveMode::NonRecursive).unwrap();
    let (child, child_events, _) = attach_with_init(&SLOT, &alias, false, &mut init);

    check_edit(&nested, &parent_events, "both.txt");
    expect_edit(&alias.join("both.txt"), &child_events);
    // Releasing either kind of subscription must leave the other path live.
    parent.unwatch(&nested).unwrap();
    check_edit(&alias, &child_events, "only-child.txt");
    parent.watch(&nested, RecursiveMode::NonRecursive).unwrap();
    let queue = Arc::downgrade(&parent.source);
    drop(parent);
    check_edit(&alias, &child_events, "after-drop.txt");
    drop(child);
    assert!(SLOT.lock().is_none());
    assert!(queue.upgrade().is_none(), "the last drop closes the queue");
}

#[test]
fn a_kernel_overflow_is_reported_to_every_project_on_the_queue() {
    static SLOT: ReaderSlot = parking_lot::const_mutex(None);
    let mut init = limit_instances_to(2);
    let hot_dir = tempfile::tempdir().unwrap();
    let quiet_dir = tempfile::tempdir().unwrap();
    let shared_dir = tempfile::tempdir().unwrap();
    let (hot, hot_events, _) = attach_with_init(&SLOT, hot_dir.path(), false, &mut init);
    let (_quiet, quiet_events, _) = attach_with_init(&SLOT, quiet_dir.path(), false, &mut init);
    let (_shared, shared_events, _) = attach_with_init(&SLOT, shared_dir.path(), false, &mut init);
    let (paused, overflows) = hot.pause_reads();
    let limit: usize = std::fs::read_to_string("/proc/sys/fs/inotify/max_queued_events")
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    for index in 0..=limit {
        std::fs::File::create(hot_dir.path().join(format!("burst-{index}"))).unwrap();
    }
    drop(paused);

    let end = Instant::now() + WAIT;
    assert!(shared_events.recv_timeout(WAIT).unwrap().need_rescan());
    while !hot_events
        .recv_timeout(end.saturating_duration_since(Instant::now()))
        .unwrap()
        .need_rescan()
    {}
    assert_eq!(overflows.load(Ordering::Relaxed), 1);
    check_edit(quiet_dir.path(), &quiet_events, "unshared.txt");
    assert!(quiet_events.try_iter().all(|event| !event.need_rescan()));
}
