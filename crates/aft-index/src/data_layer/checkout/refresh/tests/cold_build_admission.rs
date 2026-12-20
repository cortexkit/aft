use super::*;
use std::sync::{mpsc, Barrier};
use std::time::Duration;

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
    let start = Arc::new(Barrier::new(REFRESHES));
    let (progress, events) = mpsc::channel();
    let mut workers = Vec::new();
    let mut releases = Vec::new();
    for id in 0..REFRESHES {
        let (root, store, checkout) = edited_checkout(format!("cold admission {id}").as_bytes());
        let start = Arc::clone(&start);
        let progress = progress.clone();
        let (release, proceed) = mpsc::channel::<()>();
        releases.push(release);
        workers.push(std::thread::spawn(move || {
            let _fixture = (root, store);
            cold_build_probe::install(true, move || {
                progress.send(Stage::Entered).unwrap();
                let _ = proceed.recv();
            });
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
    assert_eq!(entered, 2, "cold build admission: {stages:?}");
    assert_eq!(
        stages
            .iter()
            .filter(|&&stage| stage == Stage::Waiting)
            .count(),
        2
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
        cold_build_probe::install(true, || {});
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
