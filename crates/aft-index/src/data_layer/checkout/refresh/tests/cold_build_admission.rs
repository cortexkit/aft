use super::*;
use crate::executor::root_lifecycle::SubcLifecycleAdmission;
use crate::executor::{install_job_cancellation, JobCancellation};
use std::sync::atomic::AtomicU64;
use std::sync::{mpsc, Barrier};
use std::time::Duration;

use super::super::super::build_admission::{ColdBuildAdmission, COLD_BUILD_CAP};
use super::super::super::cold_build_probe;

const DEADLINE: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Stage {
    Entered,
    Waiting,
}

#[test]
fn cold_build_admission_caps_concurrent_refresh_fallbacks() {
    const REFRESHES: usize = 4;
    let admission = Arc::new(ColdBuildAdmission::new(COLD_BUILD_CAP));
    let start = Arc::new(Barrier::new(REFRESHES));
    let (progress, events) = mpsc::channel();
    let mut workers = Vec::new();
    let mut releases = Vec::new();
    for id in 0..REFRESHES {
        let (root, store, checkout) = edited_checkout(format!("cold admission {id}").as_bytes());
        let start = Arc::clone(&start);
        let admission = Arc::clone(&admission);
        let progress = progress.clone();
        let waiting = progress.clone();
        let (release, proceed) = mpsc::channel::<()>();
        releases.push(release);
        workers.push(std::thread::spawn(move || {
            let _fixture = (root, store);
            cold_build_probe::install(
                admission,
                true,
                move || {
                    progress.send(Stage::Entered).unwrap();
                    let _ = proceed.recv();
                },
                move || waiting.send(Stage::Waiting).unwrap(),
            );
            start.wait();
            assert!(checkout.refresh_callgraph().unwrap().unwrap().cold_build);
        }));
    }
    drop(progress);
    let stages = (0..REFRESHES)
        .map(|_| events.recv_timeout(DEADLINE).unwrap())
        .collect::<Vec<_>>();
    drop(releases);
    for worker in workers {
        worker.join().unwrap();
    }
    let entered = stages
        .iter()
        .filter(|&&stage| stage == Stage::Entered)
        .count();
    assert_eq!(entered, COLD_BUILD_CAP, "cold build admission: {stages:?}");
    assert_eq!(
        stages
            .iter()
            .filter(|&&stage| stage == Stage::Waiting)
            .count(),
        REFRESHES - COLD_BUILD_CAP,
    );
}

#[test]
fn cold_build_admission_does_not_reacquire_for_a_sibling_fallback() {
    let base = tempfile::tempdir().unwrap();
    let sibling = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    let family = FamilyId::from_digest(Digest128::of(b"sibling cold admission"));
    let layer = Arc::new(DataLayer::new(8 << 20, 2));
    for root in [&base, &sibling] {
        std::fs::write(root.path().join("go.mod"), "module example.com/p\n").unwrap();
        for id in 0..4 {
            std::fs::write(
                root.path().join(format!("p{id}.go")),
                format!("package p\nfunc P{id}() {{}}\n"),
            )
            .unwrap();
        }
    }
    let checkout = Checkout::bind(Arc::clone(&layer), store.path(), family, base.path()).unwrap();
    assert_eq!(checkout.build().unwrap().started_from_sibling, None);
    std::fs::write(
        sibling.path().join("p0.go"),
        "package p\nfunc P0() { P1() }\n",
    )
    .unwrap();
    let checkout = Checkout::bind(layer, store.path(), family, sibling.path()).unwrap();
    let (done, completed) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let _fixture = (base, sibling, store);
        cold_build_probe::install(
            Arc::new(ColdBuildAdmission::new(1)),
            true,
            || {},
            || {
                panic!("a sibling refresh tried to acquire another cold slot");
            },
        );
        let report = checkout.build().unwrap();
        done.send((
            report.started_from_sibling,
            checkout.refresh_counts().guard_fallbacks,
        ))
        .unwrap();
    });
    assert_eq!(completed.recv_timeout(DEADLINE).unwrap(), (Some(1), 1));
    worker.join().unwrap();
}

#[test]
fn cold_build_admission_cancels_waiting_fallback_after_unbind() {
    let admission = Arc::new(ColdBuildAdmission::new(1));
    let (direct_root, direct_store, direct) = edited_checkout(b"direct build holding cold slot");
    let (entered, entry) = mpsc::channel();
    let (release, proceed) = mpsc::channel::<()>();
    let holding_admission = Arc::clone(&admission);
    let holder = std::thread::spawn(move || {
        let _fixture = (direct_root, direct_store);
        cold_build_probe::install(
            holding_admission,
            false,
            move || {
                entered.send(()).unwrap();
                let _ = proceed.recv();
            },
            || {},
        );
        direct.build().unwrap();
    });
    entry.recv_timeout(DEADLINE).unwrap();

    let (root, _store, checkout) = edited_checkout(b"cancelled cold refresh");
    let checkout = Arc::new(checkout);
    let published = published_graph_sections(&checkout);
    let lifecycle = SubcLifecycleAdmission::default();
    lifecycle.set_abandon_grace_for_test(Duration::ZERO);
    let token = JobCancellation::new()
        .with_root(root.path())
        .with_lifecycle(lifecycle.clone());
    let (waiting, queued) = mpsc::channel();
    let (done, completed) = mpsc::channel();
    let worker_checkout = Arc::clone(&checkout);
    let worker = std::thread::spawn(move || {
        let _cancel = install_job_cancellation(token);
        cold_build_probe::install(
            admission,
            true,
            || {
                panic!("cancelled fallback must not build");
            },
            move || waiting.send(()).unwrap(),
        );
        let (result, log) =
            crate::logging::capture_log_lines(|| worker_checkout.refresh_callgraph());
        assert!(matches!(result, Err(DataError::Cancelled)), "{result:?}");
        done.send(log).unwrap();
    });
    queued.recv_timeout(DEADLINE).unwrap();
    assert!(
        checkout.is_building(),
        "the fallback keeps its build reservation"
    );
    assert!(published_graph_sections(&checkout) == published);
    lifecycle.mark_unbound(&AtomicU64::new(0));
    let log = completed.recv_timeout(DEADLINE).unwrap();
    let prefix = format!(
        "INFO call-graph refresh fallback waited for cold build slot: root={} wait_ms=",
        root.path().display()
    );
    assert_eq!(
        log.iter()
            .filter(|line| line.starts_with(&prefix) && line.ends_with("cancelled=true"))
            .count(),
        1,
        "{log:?}"
    );
    assert!(!checkout.is_building());
    assert!(published_graph_sections(&checkout) == published);
    assert_eq!(checkout.changed_paths(), 1);
    drop(release);
    worker.join().unwrap();
    holder.join().unwrap();
}
