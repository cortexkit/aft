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
