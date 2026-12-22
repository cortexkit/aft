//! Admission of [`Lane::UrlFetch`]: calls that read only a remote URL must not
//! hold the root's epoch gate, so a slow fetch never delays a writer on the
//! same root, and must not wait for a writer either.

use std::sync::Arc;
use std::time::Duration;

use super::test_support::test_executor;
use super::*;
use crate::config::Config;
use crate::context::AppContext;
use crate::parser::TreeSitterProvider;
#[allow(unused_imports)]
use aft_base::executor::tests::*;

fn test_ctx() -> Arc<AppContext> {
    Arc::new(AppContext::new(
        Box::new(TreeSitterProvider::new()),
        Config::default(),
    ))
}

const WAIT: Duration = Duration::from_secs(30);

/// A job that reports when it starts and then runs until released.
fn held_job(
    name: &'static str,
) -> (
    ExecutorJob<AppContext>,
    crossbeam_channel::Receiver<()>,
    crossbeam_channel::Sender<()>,
) {
    let (started_tx, started_rx) = crossbeam_channel::bounded(1);
    let (release_tx, release_rx) = crossbeam_channel::bounded::<()>(1);
    let job: ExecutorJob<AppContext> = Box::new(move |_| {
        started_tx.send(()).unwrap();
        release_rx
            .recv_timeout(Duration::from_secs(60))
            .unwrap_or_else(|_| panic!("release {name}"));
        ok(name)
    });
    (job, started_rx, release_tx)
}

#[test]
fn url_fetch_starts_beside_a_reader_and_does_not_delay_the_writer_waiting_for_it() {
    let executor = test_executor(6, 2, 2, 1);
    let (_dir, root) = test_root("url-fetch-beside-writer");
    assert!(executor.register_actor(root.clone(), test_ctx()));

    // A running read keeps the writer queued behind it.
    let (read_job, read_started, release_read) = held_job("held-read");
    let read = executor.submit_async(root.clone(), Lane::PureRead, "held-read".into(), read_job);
    read_started.recv_timeout(WAIT).unwrap();
    let (writer_ran_tx, writer_ran) = crossbeam_channel::bounded(1);
    let writer = executor.submit_async(
        root.clone(),
        Lane::Mutating,
        "waiting-writer".into(),
        Box::new(move |_| {
            writer_ran_tx.send(()).unwrap();
            ok("waiting-writer")
        }),
    );

    // A slow fetch starts while the writer waits.
    let (fetch_job, fetch_started, release_fetch) = held_job("slow-fetch");
    let fetch = executor.submit_async(root.clone(), Lane::UrlFetch, "slow-fetch".into(), fetch_job);
    fetch_started
        .recv_timeout(WAIT)
        .expect("a URL fetch waited for the running read or the queued writer");

    // Once the read ends, the writer runs although the fetch is still running.
    release_read.send(()).unwrap();
    assert!(recv_async(read, "held read").success);
    let ran = writer_ran.recv_timeout(WAIT);
    release_fetch.send(()).unwrap();
    ran.expect("the writer waited for a running URL fetch");
    assert!(recv_async(writer, "waiting writer").success);
    assert!(recv_async(fetch, "slow fetch").success);
}

#[test]
fn url_fetch_runs_while_a_writer_holds_the_root() {
    let executor = test_executor(4, 2, 2, 1);
    let (_dir, root) = test_root("url-fetch-under-writer");
    assert!(executor.register_actor(root.clone(), test_ctx()));
    let (writer_job, writer_started, release_writer) = held_job("held-writer");
    let writer = executor.submit_async(
        root.clone(),
        Lane::Mutating,
        "held-writer".into(),
        writer_job,
    );
    writer_started.recv_timeout(WAIT).unwrap();
    let (ran_tx, ran_rx) = crossbeam_channel::bounded(1);
    let fetch = executor.submit_async(
        root.clone(),
        Lane::UrlFetch,
        "fetch-under-writer".into(),
        Box::new(move |_| {
            ran_tx.send(()).unwrap();
            ok("fetch-under-writer")
        }),
    );
    let ran = ran_rx.recv_timeout(WAIT);
    release_writer.send(()).unwrap();
    ran.expect("a URL fetch waited for the writer holding its root");
    assert!(recv_async(fetch, "fetch").success);
    assert!(recv_async(writer, "held writer").success);
}

#[test]
fn url_fetch_runs_at_most_its_cap_per_actor_outside_the_interactive_cap() {
    // One interactive slot per actor: the fetches must not take it.
    let executor = test_executor(8, 1, 1, 1);
    let (_dir, root) = test_root("url-fetch-cap");
    assert!(executor.register_actor(root.clone(), test_ctx()));
    let mut held = Vec::new();
    for index in 0..URL_FETCH_CAP {
        let (job, started, release) = held_job("capped-fetch");
        let pending =
            executor.submit_async(root.clone(), Lane::UrlFetch, format!("fetch-{index}"), job);
        started.recv_timeout(WAIT).unwrap();
        held.push((pending, release));
    }
    let (extra_job, extra_started, release_extra) = held_job("extra-fetch");
    let extra = executor.submit_async(
        root.clone(),
        Lane::UrlFetch,
        "fetch-extra".into(),
        extra_job,
    );
    assert!(
        extra_started
            .recv_timeout(Duration::from_millis(200))
            .is_err(),
        "a URL fetch ran past the per-actor cap"
    );
    let read = executor.submit_async(
        root.clone(),
        Lane::PureRead,
        "read-beside-fetches".into(),
        Box::new(|_| ok("read-beside-fetches")),
    );
    assert!(
        recv_async(read, "read beside fetches").success,
        "running fetches took the actor's interactive slot"
    );

    let (first, release_first) = held.remove(0);
    release_first.send(()).unwrap();
    assert!(recv_async(first, "first fetch").success);
    extra_started
        .recv_timeout(WAIT)
        .expect("a queued URL fetch did not start when a slot freed");
    release_extra.send(()).unwrap();
    assert!(recv_async(extra, "extra fetch").success);
    for (pending, release) in held {
        release.send(()).unwrap();
        assert!(recv_async(pending, "held fetch").success);
    }
}

#[test]
fn url_fetch_lane_refuses_maintenance_admission() {
    let executor = test_executor(4, 2, 2, 1);
    let (_dir, root) = test_root("url-fetch-maintenance");
    assert!(executor.register_actor(root.clone(), test_ctx()));
    let refused = executor.submit_maintenance_async(
        root,
        Lane::UrlFetch,
        "maintenance-fetch".into(),
        Box::new(|_| ok("maintenance-fetch")),
    );
    let response = recv_async(refused, "maintenance fetch job");
    assert!(!response.success);
    assert_eq!(response.data["code"], "invalid_lane");
}

/// Wait for a reply for at most `within`, so a reply that never comes fails
/// the test instead of hanging it.
fn reply_within(
    rx: tokio::sync::oneshot::Receiver<crate::protocol::Response>,
    within: Duration,
    awaited: &str,
) -> crate::protocol::Response {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
        .block_on(async {
            match tokio::time::timeout(within, rx).await {
                Ok(Ok(response)) => response,
                Ok(Err(_)) => panic!("reply sender dropped while awaiting {awaited}"),
                Err(_) => panic!("no reply within {within:?} for {awaited}"),
            }
        })
}

/// A writer that panics makes its actor fatal, and every call still queued on
/// that actor, URL fetches included, is answered `actor_fatal` at once: the
/// scheduler never visits a fatal actor again, so a call left queued would
/// never get a reply.
#[test]
fn queued_url_fetches_are_answered_when_a_writer_panic_makes_the_actor_fatal() {
    let executor = test_executor(8, 2, 2, 1);
    let (_dir, root) = test_root("url-fetch-fatal-actor");
    assert!(executor.register_actor(root.clone(), test_ctx()));
    // Fill the per-actor fetch cap so the next fetch stays queued.
    let mut held = Vec::new();
    for index in 0..URL_FETCH_CAP {
        let (job, started, release) = held_job("running-fetch");
        let pending = executor.submit_async(
            root.clone(),
            Lane::UrlFetch,
            format!("running-{index}"),
            job,
        );
        started.recv_timeout(WAIT).unwrap();
        held.push((pending, release));
    }
    let queued = executor.submit_async(
        root.clone(),
        Lane::UrlFetch,
        "queued-fetch".into(),
        Box::new(|_| ok("queued-fetch")),
    );
    let writer = executor.submit_async(
        root.clone(),
        Lane::Mutating,
        "panicking-writer".into(),
        Box::new(|_| -> crate::protocol::Response { panic!("writer panics on purpose") }),
    );
    assert!(!reply_within(writer, WAIT, "panicking writer").success);

    let response = reply_within(queued, Duration::from_secs(10), "queued fetch");
    assert!(!response.success);
    assert_eq!(response.data["code"], "actor_fatal");
    for (pending, release) in held {
        release.send(()).unwrap();
        assert!(reply_within(pending, WAIT, "running fetch").success);
    }
}

/// URL fetches never take the general workers other lanes need: on the
/// smallest pool, with fetches queued to their per-actor cap on two roots,
/// a read, an edit and call-ledger work still run while the fetches hold
/// every slot they may take.
#[test]
fn ordinary_work_runs_while_url_fetches_hold_their_maximum() {
    let executor = test_executor(2, 1, 1, 1);
    let mut roots = Vec::new();
    let mut fetches = Vec::new();
    let mut started = Vec::new();
    for label in ["url-fetch-reserve-a", "url-fetch-reserve-b"] {
        let (dir, root) = test_root(label);
        assert!(executor.register_actor(root.clone(), test_ctx()));
        for index in 0..URL_FETCH_CAP {
            let (job, started_rx, release) = held_job("slow-fetch");
            let pending = executor.submit_async(
                root.clone(),
                Lane::UrlFetch,
                format!("{label}-{index}"),
                job,
            );
            fetches.push((pending, release));
            started.push(started_rx);
        }
        roots.push((dir, root));
    }
    // Let every fetch that may start do so.
    started[0].recv_timeout(WAIT).expect("no URL fetch started");
    std::thread::sleep(Duration::from_millis(200));
    let running = 1 + started[1..]
        .iter()
        .filter(|started| started.try_recv().is_ok())
        .count();
    // A two-worker pool keeps one general worker for other lanes.
    assert_eq!(running, 1, "{running} fetches ran on a two-worker pool");

    let (root_a, root_b) = (roots[0].1.clone(), roots[1].1.clone());
    let within = Duration::from_secs(10);
    let read = executor.submit_async(
        root_a.clone(),
        Lane::PureRead,
        "read-beside-fetches".into(),
        Box::new(|_| ok("read-beside-fetches")),
    );
    assert!(reply_within(read, within, "read beside fetches").success);
    let edit = executor.submit_async(
        root_b,
        Lane::Mutating,
        "edit-beside-fetches".into(),
        Box::new(|_| ok("edit-beside-fetches")),
    );
    assert!(reply_within(edit, within, "edit beside fetches").success);
    let ledger = executor.submit_async(
        root_a,
        Lane::CallLedger,
        "ledger-beside-fetches".into(),
        Box::new(|_| ok("ledger-beside-fetches")),
    );
    assert!(reply_within(ledger, within, "call-ledger job beside fetches").success);

    // Release every fetch before waiting: only one runs at a time here, and
    // the scheduler picks which root's fetch goes next.
    let pending: Vec<_> = fetches
        .into_iter()
        .map(|(pending, release)| {
            release.send(()).unwrap();
            pending
        })
        .collect();
    for pending in pending {
        assert!(reply_within(pending, WAIT, "slow fetch").success);
    }
}
