use super::super::publication_fixture::{wait_until, PublicationFixture};
use super::*;
use crate::data_layer::checkout::PlaneStatus;
use std::collections::BTreeMap;
use std::sync::mpsc::{channel, Receiver, Sender};

type PerRoot<T> = parking_lot::Mutex<BTreeMap<PathBuf, T>>;

/// Fails one scan and reports it.
static GAP_SCAN_FAILURES: PerRoot<Sender<()>> = parking_lot::Mutex::new(BTreeMap::new());
/// How many more scans of a root fail.
static FAILING_SCANS: PerRoot<usize> = parking_lot::Mutex::new(BTreeMap::new());
/// Roots whose next recording fails.
static FAILING_RECORDINGS: PerRoot<()> = parking_lot::Mutex::new(BTreeMap::new());
/// Holds one scan after it compared the files and before it ends.
static FINISHED_SCANS: PerRoot<(Sender<()>, Receiver<()>)> =
    parking_lot::Mutex::new(BTreeMap::new());

/// How many more scans have the watcher lose events before they end.
static LOSSES_DURING_SCANS: PerRoot<(Arc<DataCheckout>, usize)> =
    parking_lot::Mutex::new(BTreeMap::new());

pub(super) fn before_scan(root: &Path) -> Result<(), DataError> {
    if let Some(injected) = GAP_SCAN_FAILURES.lock().remove(root) {
        injected.send(()).unwrap();
        return Err(DataError::Scan("injected scan failure".to_string()));
    }
    if let Some(left) = FAILING_SCANS.lock().get_mut(root).filter(|left| **left > 0) {
        *left -= 1;
        return Err(DataError::Scan("too many open files".to_string()));
    }
    Ok(())
}

pub(super) fn after_scan(root: &Path) {
    if let Some((checkout, left)) = LOSSES_DURING_SCANS.lock().get_mut(root) {
        if *left > 0 {
            *left -= 1;
            checkout.rescan();
        }
    }
    let gate = FINISHED_SCANS.lock().remove(root);
    if let Some((entered, release)) = gate {
        entered.send(()).unwrap();
        release.recv().unwrap();
    }
}

pub(in super::super) fn before_recording(root: &Path) -> Result<(), DataError> {
    match FAILING_RECORDINGS.lock().remove(root) {
        Some(()) => Err(DataError::Scan("too many open files".to_string())),
        None => Ok(()),
    }
}

fn fixture() -> PublicationFixture {
    let fixture = PublicationFixture::new(Duration::from_secs(60), Duration::from_secs(60));
    fixture.checkout_handle().work.gap_retry.lock().first_wait = Some(Duration::from_millis(20));
    fixture
}

fn holds(checkout: &DataCheckout, path: &str) -> bool {
    let view = checkout.view().unwrap();
    view.current_state().get(path.as_bytes()).is_some()
}

fn compared(checkout: &DataCheckout) -> bool {
    let gap = checkout.work.gap_retry.lock();
    !gap.owed() && !gap.running
}

/// A second loss while a comparison runs, with a file the scan already passed.
#[test]
fn loss_reported_while_a_comparison_runs_is_compared_again() {
    let fixture = fixture();
    let checkout = fixture.checkout_handle();
    let (entered_tx, entered) = channel();
    let (release, release_rx) = channel();
    FINISHED_SCANS
        .lock()
        .insert(fixture.root().to_path_buf(), (entered_tx, release_rx));
    checkout.rescan();
    entered.recv_timeout(Duration::from_secs(30)).unwrap();
    let lost = fixture.root().join("src/second_loss.rs");
    std::fs::write(&lost, "pub fn second_loss() {}\n").unwrap();
    let scans = checkout.work.gap_retry.lock().request;
    for _ in 0..5 {
        checkout.rescan();
    }
    assert_eq!(checkout.work.gap_retry.lock().request, scans + 5);
    release.send(()).unwrap();
    wait_until(|| compared(&checkout));
    fixture.wait_for_work();
    let view = checkout.view().unwrap();
    assert!(!view.rescanning());
    assert_eq!(view.status().text, PlaneStatus::Ready);
    assert!(
        holds(&checkout, "src/second_loss.rs"),
        "the checkout is ready without the file"
    );
}

/// Nothing but the comparison finds what the watcher lost, so the checkout
/// says that it may lack changes until the comparison has recorded them.
#[test]
fn lost_changes_are_missing_until_a_comparison_made_after_the_loss_ends() {
    let fixture = fixture();
    let checkout = fixture.checkout_handle();
    let hold = || {
        let (entered_tx, entered) = channel();
        let (release, release_rx) = channel();
        FINISHED_SCANS
            .lock()
            .insert(fixture.root().to_path_buf(), (entered_tx, release_rx));
        (entered, release)
    };
    // A comparison for another reason is no sign of a loss.
    let (entered, release) = hold();
    checkout.rescan();
    entered.recv_timeout(Duration::from_secs(30)).unwrap();
    assert!(!checkout.may_lack_lost_changes());

    // It began before this loss, so its end proves nothing about it.
    std::fs::write(fixture.root().join("src/lost.rs"), "pub fn lost() {}\n").unwrap();
    checkout.rescan_after_loss();
    assert!(checkout.may_lack_lost_changes());
    let (entered, release_second) = hold();
    release.send(()).unwrap();
    entered.recv_timeout(Duration::from_secs(30)).unwrap();
    assert!(checkout.may_lack_lost_changes());
    release_second.send(()).unwrap();
    wait_until(|| !checkout.may_lack_lost_changes());
    assert!(holds(&checkout, "src/lost.rs"));
}

/// A comparison made during a build is made once more after it. The first one
/// has recorded the lost changes, so answers need not wait for the build.
#[test]
fn lost_changes_are_found_while_a_build_runs() {
    let fixture = fixture();
    let checkout = fixture.checkout_handle();
    let reservation = checkout.work.checkout.reserve_build().unwrap();
    // The start of a watcher asks for a comparison made after the build.
    let (done_tx, done_rx) = channel();
    checkout.rescan_watcher_gap(move |scanned| done_tx.send(scanned).unwrap());
    wait_until(|| checkout.work.gap_retry.lock().waiting_for_build.is_some());
    std::fs::write(fixture.root().join("src/lost.rs"), "pub fn lost() {}\n").unwrap();
    checkout.rescan_after_loss();
    wait_until(|| !checkout.may_lack_lost_changes());
    assert!(holds(&checkout, "src/lost.rs"));
    assert!(checkout.work.checkout.is_building());
    assert!(done_rx.try_recv().is_err(), "the build has not ended");
    drop(reservation);
    assert_eq!(done_rx.recv_timeout(Duration::from_secs(30)), Ok(true));
    wait_until(|| compared(&checkout));
}

/// Losses that keep coming while the scan runs must not keep it running
/// without a pause, and nothing is ready while the next one waits.
#[test]
fn repeated_losses_are_compared_with_growing_pauses() {
    let fixture = fixture();
    let checkout = fixture.checkout_handle();
    checkout.work.gap_retry.lock().first_wait = Some(Duration::from_millis(200));
    LOSSES_DURING_SCANS
        .lock()
        .insert(fixture.root().to_path_buf(), (Arc::clone(&checkout), 4));
    let started = Instant::now();
    checkout.rescan();
    let mut waited_unready = false;
    while !compared(&checkout) {
        assert!(started.elapsed() < Duration::from_secs(60));
        let gap = checkout.work.gap_retry.lock();
        if gap.retry.timer.is_some() {
            let status = checkout.checkout().status().text;
            assert!(matches!(status, PlaneStatus::Building { .. }), "{status:?}");
            waited_unready = true;
        }
        drop(gap);
        std::thread::sleep(Duration::from_millis(5));
    }
    // The first repeat starts at once, the next three after 1, 2 and 4 waits.
    assert!(waited_unready && started.elapsed() >= Duration::from_millis(1_400));
    assert_eq!(checkout.checkout().status().text, PlaneStatus::Ready);
    LOSSES_DURING_SCANS.lock().remove(fixture.root());
}

#[test]
fn a_failed_comparison_is_tried_again_and_nothing_is_ready_meanwhile() {
    let fixture = fixture();
    let checkout = fixture.checkout_handle();
    checkout.work.gap_retry.lock().first_wait = Some(Duration::from_millis(500));
    std::fs::write(fixture.root().join("src/unseen.rs"), "pub fn unseen() {}\n").unwrap();
    FAILING_SCANS.lock().insert(fixture.root().to_path_buf(), 1);
    checkout.rescan();
    wait_until(|| checkout.work.gap_retry.lock().retry.in_a_row == 1);
    let status = checkout.checkout().status();
    assert!(
        matches!(status.text, PlaneStatus::Building { .. }),
        "{status:?}"
    );
    assert!(
        matches!(status.callgraph, PlaneStatus::Building { .. }),
        "{status:?}"
    );
    assert!(checkout.last_failure().is_none(), "it is still being tried");
    assert!(matches!(
        checkout.fresh_view(Duration::from_secs(30)),
        Fresh::Ready(_)
    ));
    assert!(holds(&checkout, "src/unseen.rs"));
    assert_eq!(checkout.checkout().status().text, PlaneStatus::Ready);
}

#[test]
fn a_change_that_could_not_be_recorded_is_found_by_a_comparison() {
    let fixture = fixture();
    let checkout = fixture.checkout_handle();
    let added = fixture.root().join("src/added.rs");
    std::fs::write(&added, "pub fn added() {}\n").unwrap();
    FAILING_RECORDINGS
        .lock()
        .insert(fixture.root().to_path_buf(), ());
    checkout.note_paths(&[added]);
    assert!(matches!(
        checkout.fresh_view(Duration::from_secs(30)),
        Fresh::Ready(_)
    ));
    assert!(holds(&checkout, "src/added.rs"));
}

#[test]
fn a_comparison_that_keeps_failing_ends_with_its_reason_and_one_try_per_request() {
    let fixture = fixture();
    let checkout = fixture.checkout_handle();
    let root = fixture.root().to_path_buf();
    checkout.work.gap_retry.lock().first_wait = Some(Duration::from_millis(1));
    std::fs::write(root.join("src/unseen.rs"), "pub fn unseen() {}\n").unwrap();
    FAILING_SCANS.lock().insert(root.clone(), 1_000);
    let left = || 1_000 - FAILING_SCANS.lock()[&root];
    let (done_tx, done_rx) = channel();
    checkout.rescan_watcher_gap(move |scanned| done_tx.send(scanned).unwrap());
    wait_until(|| checkout.last_failure().is_some());
    assert_eq!(left(), COMPARE_TRIES as usize);
    let failure = checkout.last_failure().unwrap();
    assert_eq!(failure.stage, "compare");
    assert_eq!(
        failure.error,
        "AFT could not scan this checkout: too many open files"
    );
    assert!(checkout.work.gap_retry.lock().retry.timer.is_none());
    assert!(!checkout.work.running(), "nothing runs until someone asks");
    let report = crate::data_layer::surfaces::report_of(&checkout);
    for plane in [&report.text, &report.callgraph] {
        assert_eq!(
            (plane.status, plane.reason),
            ("unavailable", Some("compare_failed"))
        );
    }

    // A query asks for one more try and gets the reason.
    checkout.work.gap_retry.lock().retry.at = None;
    assert!(matches!(
        checkout.fresh_view(Duration::from_secs(30)),
        Fresh::Failed(failure) if failure.stage == "compare"
    ));
    assert_eq!(left(), COMPARE_TRIES as usize + 1);

    // Once the files can be read again, the next one finds the change.
    FAILING_SCANS.lock().remove(&root);
    checkout.work.gap_retry.lock().retry.at = None;
    assert!(matches!(
        checkout.fresh_view(Duration::from_secs(30)),
        Fresh::Ready(_)
    ));
    assert!(holds(&checkout, "src/unseen.rs"));
    assert_eq!(done_rx.recv_timeout(Duration::from_secs(30)), Ok(true));
    assert!(checkout.last_failure().is_none());
}

#[test]
fn watcher_review2_dropped_checkout_completes_pending_gap() {
    let fixture = PublicationFixture::new(Duration::from_secs(60), Duration::from_secs(60));
    let (failed_out, failed_in) = std::sync::mpsc::channel();
    GAP_SCAN_FAILURES
        .lock()
        .insert(fixture.root().to_path_buf(), failed_out);
    let (done_out, done_in) = std::sync::mpsc::channel();
    fixture
        .checkout_handle()
        .rescan_watcher_gap(move |scanned| done_out.send(scanned).unwrap());
    failed_in.recv_timeout(Duration::from_secs(30)).unwrap();
    drop(fixture);
    assert_eq!(
        done_in.recv_timeout(Duration::from_secs(30)),
        Ok(true),
        "the removed checkout still counted toward the open gap"
    );
}

#[test]
fn watcher_review_failed_checkout_gap_scan_retries_without_new_events() {
    let fixture = PublicationFixture::new(Duration::from_secs(60), Duration::from_secs(60));
    let (failure_tx, failure_rx) = std::sync::mpsc::channel();
    GAP_SCAN_FAILURES
        .lock()
        .insert(fixture.root().to_path_buf(), failure_tx);
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    fixture
        .checkout_handle()
        .rescan_watcher_gap(move |scanned| done_tx.send(scanned).unwrap());
    failure_rx.recv_timeout(Duration::from_secs(30)).unwrap();
    assert!(
        done_rx
            .recv_timeout(Duration::from_secs(15))
            .expect("the failed gap scan never retried"),
        "the gap completed with a failure instead of retrying"
    );
}

/// The status listener asks for the TODO markers whenever it is told of a
/// change, and takes the TODO count once they become readable.
#[test]
fn todo_markers_become_readable_after_a_bind_during_the_first_build() {
    let root = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let path = std::fs::canonicalize(root.path()).unwrap();
    std::fs::write(path.join("lib.rs"), "// TODO: later\npub fn first() {}\n").unwrap();
    let held = hold_builds_for_test(&path);
    let checkout = DataCheckout::open_with_periods(
        &path,
        storage.path(),
        None,
        Planes::ALL,
        Duration::from_secs(60),
        Duration::from_secs(60),
    )
    .unwrap();
    let (readable, became_readable) = channel();
    let asked = Arc::downgrade(&checkout);
    checkout.on_status_change(Arc::new(move || {
        if asked.upgrade().is_some_and(|it| it.take_todos_readable()) {
            let _ = readable.send(());
        }
    }));
    checkout.request_refresh();
    assert!(checkout.work.checkout.is_building());
    checkout.work.start_rescan(true);
    wait_until(|| checkout.work.gap_retry.lock().waiting_for_build.is_some());
    drop(held);
    became_readable
        .recv_timeout(Duration::from_secs(20))
        .expect("nobody was told that the TODO markers became readable");
}

#[test]
fn watcher_gap_scan_runs_promptly_after_build_completes() {
    let fixture = PublicationFixture::new(Duration::from_secs(60), Duration::from_secs(60));
    let checkout = fixture.checkout_handle();
    let reservation = checkout.work.checkout.reserve_build().unwrap();
    let (done_tx, done_rx) = channel();
    checkout.rescan_watcher_gap(move |scanned| {
        let _ = done_tx.send(scanned);
    });
    // Let the first attempt meet the reservation before releasing it.
    wait_until(|| !checkout.work.gap_retry.lock().running);
    assert_eq!(
        done_rx.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    );
    drop(reservation);
    assert_eq!(
        done_rx.recv_timeout(Duration::from_secs(2)),
        Ok(true),
        "releasing the build must wake the scan before the failure backoff"
    );
}
