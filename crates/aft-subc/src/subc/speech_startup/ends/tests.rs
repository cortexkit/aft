use super::super::tests::{blocked_start, finish_worker, queue_end};
use super::*;
use crate::db::TrackedConnection;
use std::sync::mpsc;
use tokio::sync::mpsc as async_mpsc;

type Attempt = (String, bool);

/// How long a test waits for something that must happen. These waits run on
/// real time and only bound a hang: a busy Windows arm64 runner has taken over
/// five seconds just to start the store worker, so they are kept well above
/// that. They are unrelated to the product's own five-second busy budget,
/// which the tests drive with Tokio's paused clock.
const POSITIVE_WAIT: Duration = Duration::from_secs(30);

struct BlockedWrite {
    startup: Startup,
    ready: Readiness,
    worker: std::thread::JoinHandle<()>,
    storage: tempfile::TempDir,
    connection: TrackedConnection,
    first: oneshot::Receiver<Result<(), Refusal>>,
    second: oneshot::Receiver<Result<(), Refusal>>,
}

async fn block_after_registration(after_write: Hook<Attempt>) -> BlockedWrite {
    start_with_write_conflict(after_write, "BEGIN IMMEDIATE").await
}

async fn start_with_write_conflict(after_write: Hook<Attempt>, conflict_sql: &str) -> BlockedWrite {
    let storage = tempfile::tempdir().unwrap();
    let (startup, ready, release_open, worker) = blocked_start(storage.path()).await;
    let first = queue_end(&ready, "first-end");
    let second = queue_end(&ready, "second-end");
    let (registered, worker_registered) = oneshot::channel();
    let (release_attempt, worker_can_write) = mpsc::channel::<()>();
    {
        let mut hooks = ready.shared.end_hooks.lock();
        hooks.before_first_write = Some(Box::new(move || {
            registered.send(()).unwrap();
            let _ = worker_can_write.recv();
        }));
        hooks.after_write = Some(after_write);
    }
    drop(release_open);
    tokio::time::timeout(POSITIVE_WAIT, worker_registered)
        .await
        .unwrap()
        .unwrap();
    assert!(ready.snapshot().1, "connection must still be Starting");
    assert!(
        crate::gh_shim_speech::test_bridge::lookup(storage.path()).is_some(),
        "service must have registered before injecting the write conflict"
    );
    assert!(
        aft_base::cache_location::acquire_speech_serving_lease(storage.path()).is_err(),
        "startup must own the serving lease before the write conflict"
    );
    let connection = crate::db::open(&storage.path().join("aft.db")).unwrap();
    connection.execute_batch(conflict_sql).unwrap();
    drop(release_attempt);
    BlockedWrite {
        startup,
        ready,
        worker,
        storage,
        connection,
        first,
        second,
    }
}

async fn next_attempt(attempts: &mut async_mpsc::UnboundedReceiver<Attempt>) -> Attempt {
    tokio::time::timeout(POSITIVE_WAIT, attempts.recv())
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn registered_startup_retries_the_failed_head_before_attempting_the_next_proof() {
    let (sent, mut attempts) = async_mpsc::unbounded_channel();
    let (release_second, blocked_second) = mpsc::channel::<()>();
    let blocked_second = parking_lot::Mutex::new(Some(blocked_second));
    let seen = std::sync::atomic::AtomicUsize::new(0);
    let fixture = block_after_registration(Arc::new(move |attempt| {
        let _ = sent.send(attempt);
        if seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 1 {
            let wait = blocked_second.lock().take().unwrap();
            let _ = wait.recv();
        }
    }))
    .await;
    let first_attempt = next_attempt(&mut attempts).await;
    let second_attempt = next_attempt(&mut attempts).await;
    fixture.connection.execute_batch("ROLLBACK").unwrap();
    drop(release_second);
    assert_eq!(first_attempt, ("first-end".into(), false));
    assert_eq!(
        second_attempt,
        ("first-end".into(), false),
        "a failed startup write allowed the next proof to overtake it"
    );
    finish_worker(fixture.worker).await;
    assert!(fixture.ready.service().await.is_some());
    assert_eq!(attempts.try_recv().unwrap(), ("first-end".into(), true));
    assert_eq!(attempts.try_recv().unwrap(), ("second-end".into(), true));
    fixture.first.await.unwrap().unwrap();
    fixture.second.await.unwrap().unwrap();
}

#[tokio::test]
async fn registered_startup_reports_a_nonbusy_failure_and_reaches_ready() {
    let (sent, mut attempts) = async_mpsc::unbounded_channel();
    let fixture = start_with_write_conflict(
        Arc::new(move |attempt| {
            let _ = sent.send(attempt);
        }),
        "CREATE TRIGGER reject_startup_end BEFORE INSERT ON gh_speech_scope_ends
         WHEN NEW.scope_ref = 'first-end' BEGIN SELECT RAISE(ABORT, 'fixture write failure'); END;",
    )
    .await;

    assert_eq!(
        next_attempt(&mut attempts).await,
        ("first-end".into(), false)
    );
    assert_eq!(
        next_attempt(&mut attempts).await,
        ("second-end".into(), true),
        "a permanent write failure must not be retried"
    );
    finish_worker(fixture.worker).await;
    assert_eq!(
        fixture.first.await.unwrap().unwrap_err().reason,
        "snapshot_invalid"
    );
    fixture.second.await.unwrap().unwrap();
    assert!(fixture.ready.service().await.is_some());
    assert!(attempts.try_recv().is_err());
    fixture
        .connection
        .execute_batch("DROP TRIGGER reject_startup_end")
        .unwrap();
    tokio::time::timeout(POSITIVE_WAIT, async {
        while persisted_count(&fixture.connection, "first-end") == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the Ready retry must finish before the fixture drops its store");
}

fn persisted_count(connection: &TrackedConnection, scope_ref: &str) -> i64 {
    connection
        .query_row(
            "SELECT count(*) FROM gh_speech_scope_ends WHERE scope_ref = ?1",
            [scope_ref],
            |row| row.get(0),
        )
        .unwrap()
}

#[tokio::test]
async fn registered_startup_reports_busy_budget_exhaustion_and_reaches_ready() {
    let (sent, mut attempts) = async_mpsc::unbounded_channel();
    let (release_failed, wait_to_retry) = mpsc::channel::<()>();
    let wait_to_retry = parking_lot::Mutex::new(Some(wait_to_retry));
    let fixture = block_after_registration(Arc::new(move |attempt| {
        let wait = wait_to_retry.lock().take();
        let _ = sent.send(attempt);
        if let Some(wait) = wait {
            let _ = wait.recv();
        }
    }))
    .await;
    assert_eq!(
        next_attempt(&mut attempts).await,
        ("first-end".into(), false)
    );

    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(5)).await;
    tokio::time::resume();
    fixture.connection.execute_batch("ROLLBACK").unwrap();
    drop(release_failed);

    assert_eq!(
        next_attempt(&mut attempts).await,
        ("second-end".into(), true),
        "a busy proof must not be retried after its five-second budget"
    );
    finish_worker(fixture.worker).await;
    assert_eq!(
        fixture.first.await.unwrap().unwrap_err().reason,
        "storage_busy"
    );
    fixture.second.await.unwrap().unwrap();
    assert!(fixture.ready.service().await.is_some());
    assert!(attempts.try_recv().is_err());
}

#[tokio::test]
async fn registered_startup_cutoff_warns_at_one_second_and_releases_the_old_lease() {
    let (sent, mut attempts) = async_mpsc::unbounded_channel();
    let (release_failure, blocked_failure) = mpsc::channel::<()>();
    let blocked_failure = parking_lot::Mutex::new(Some(blocked_failure));
    let fixture = block_after_registration(Arc::new(move |attempt| {
        let wait = blocked_failure.lock().take();
        let _ = sent.send(attempt);
        if let Some(wait) = wait {
            let _ = wait.recv();
        }
    }))
    .await;
    assert_eq!(
        next_attempt(&mut attempts).await,
        ("first-end".into(), false)
    );
    let (warn, mut warnings) = async_mpsc::unbounded_channel();
    fixture.ready.shared.end_hooks.lock().warning = Some(Arc::new(move |message| {
        let _ = warn.send(message);
    }));

    tokio::time::pause();
    let handoff_start = handoff_now();
    fixture.startup.handoff_startup();
    assert_eq!(
        fixture.startup.shared.ends.lock().deadline,
        Some(handoff_start + Duration::from_secs(1))
    );
    let wait = fixture.startup.wait_for_handoff();
    tokio::pin!(wait);
    assert!(futures_util::poll!(wait.as_mut()).is_pending());
    tokio::time::advance(Duration::from_millis(999)).await;
    assert!(futures_util::poll!(wait.as_mut()).is_pending());
    assert!(warnings.try_recv().is_err());
    // The absolute deadline is exactly one second; allow Tokio's timer wheel
    // one additional tick to deliver the wake.
    tokio::time::advance(Duration::from_millis(2)).await;
    tokio::task::yield_now().await;
    assert!(futures_util::poll!(wait.as_mut()).is_ready());
    assert_eq!(
        warnings.try_recv().unwrap(),
        "speech startup handoff deadline expired with 2 exact scope end(s) not yet persisted"
    );
    tokio::time::resume();

    drop(release_failure);
    finish_worker(fixture.worker).await;
    let successor_lease =
        aft_base::cache_location::acquire_speech_serving_lease(fixture.storage.path());
    fixture.connection.execute_batch("ROLLBACK").unwrap();
    assert!(
        successor_lease.is_ok(),
        "a failed startup proof kept the old serving lease alive past the cutoff"
    );
    assert!(
        attempts.try_recv().is_err(),
        "no proof should start a new write after the cutoff"
    );
    assert!(
        warnings.try_recv().is_err(),
        "one cutoff should produce one warning"
    );
    assert!(fixture.first.await.is_err());
    assert!(fixture.second.await.is_err());
}

#[tokio::test]
async fn startup_handoff_warns_and_discards_failed_proofs_without_a_ready_retry() {
    let (sent, mut attempts) = async_mpsc::unbounded_channel();
    let (release_second, blocked_second) = mpsc::channel::<()>();
    let blocked_second = parking_lot::Mutex::new(Some(blocked_second));
    let fixture = start_with_write_conflict(Arc::new(move |attempt: Attempt| {
        let is_second = attempt.0 == "second-end";
        let _ = sent.send(attempt);
        if is_second {
            if let Some(wait) = blocked_second.lock().take() { let _ = wait.recv(); }
        }
    }), "CREATE TRIGGER reject_startup_end BEFORE INSERT ON gh_speech_scope_ends BEGIN SELECT RAISE(ABORT, 'fixture write failure'); END;").await;
    assert_eq!(
        next_attempt(&mut attempts).await,
        ("first-end".into(), false)
    );
    assert_eq!(
        next_attempt(&mut attempts).await,
        ("second-end".into(), false)
    );
    assert_eq!(
        fixture.first.await.unwrap().unwrap_err().reason,
        "snapshot_invalid"
    );
    let (warn, mut warnings) = async_mpsc::unbounded_channel();
    fixture.ready.shared.end_hooks.lock().warning = Some(Arc::new(move |message| {
        let _ = warn.send(message);
    }));

    tokio::time::pause();
    fixture.startup.handoff_startup();
    tokio::time::advance(Duration::from_millis(1_001)).await;
    fixture.startup.wait_for_handoff().await;
    assert_eq!(
        warnings.try_recv().unwrap(),
        "speech startup handoff deadline expired with 2 exact scope end(s) not yet persisted"
    );
    tokio::time::resume();

    drop(release_second);
    finish_worker(fixture.worker).await;
    assert!(fixture.ready.service().await.is_none());
    assert!(aft_base::cache_location::acquire_speech_serving_lease(fixture.storage.path()).is_ok());
    fixture
        .connection
        .execute_batch("DROP TRIGGER reject_startup_end")
        .unwrap();
    assert_eq!(persisted_count(&fixture.connection, "first-end"), 0);
    assert_eq!(persisted_count(&fixture.connection, "second-end"), 0);
    assert!(warnings.try_recv().is_err());
}
