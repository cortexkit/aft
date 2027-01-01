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
    let (events, rx) = mpsc::channel();
    let (failure, failed) = mpsc::channel();
    let mut watch = NativeWatcher::new_in(
        slot,
        move |event| {
            assert!(!panic_on_event, "test delivery callback panicked");
            let _ = events.send(event.unwrap());
        },
        move |error| {
            let _ = failure.send(error);
        },
    )
    .unwrap();
    watch.watch(root, RecursiveMode::NonRecursive).unwrap();
    (watch, rx, failed)
}

fn check_edit(root: &Path, rx: &mpsc::Receiver<Event>, file: &str) {
    let path = root.join(file);
    std::fs::write(&path, "updated").unwrap();
    let end = Instant::now() + WAIT;
    while !rx
        .recv_timeout(end.saturating_duration_since(Instant::now()))
        .unwrap()
        .paths
        .contains(&path)
    {}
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
