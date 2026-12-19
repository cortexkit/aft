use super::super::*;
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use subc_control::disk::DiskStatus;
use subc_os::host::DiskSpace;

const GIB: u64 = 1 << 30;

fn fake_device(path: &Path) -> Option<(PathBuf, u64)> {
    let device = match path.file_name()?.to_str()? {
        "daemon" | "same-volume" => 1,
        "database" | "measured-shared" => 2,
        "cache" | "measured-other" => 3,
        _ => return None,
    };
    Some((path.to_owned(), device))
}

fn disk_sample(path: &str) -> DiskStatus {
    DiskStatus {
        path: std::path::absolute(path)
            .unwrap()
            .into_os_string()
            .into_string()
            .unwrap(),
        available_bytes: 10 * GIB,
        total_bytes: 100 * GIB,
        low: false,
        checked_at_ms: 0,
    }
}

fn sample_described_disk(disk: Option<DiskStatus>, expected_reads: &[&str]) {
    let reads = RefCell::new(Vec::new());
    let observations = Tracker::default().refresh(
        0,
        || ["same-volume", "database"].map(PathBuf::from).into(),
        || disk,
        fake_device,
        |path| {
            reads.borrow_mut().push(path.to_owned());
            Some(DiskSpace {
                free_bytes: GIB,
                total_bytes: 100 * GIB,
            })
        },
    );
    assert_eq!(
        *reads.borrow(),
        expected_reads.iter().map(PathBuf::from).collect::<Vec<_>>()
    );
    assert_eq!(observations.len(), expected_reads.len());
    assert!(observations.iter().all(|row| row.state == State::Low(GIB)));
}

#[test]
fn health_storage_disk_skips_only_the_reported_daemon_device() {
    sample_described_disk(Some(disk_sample("measured-shared")), &["same-volume"]);
}

#[test]
fn health_storage_disk_samples_all_roots_on_other_devices() {
    sample_described_disk(
        Some(disk_sample("measured-other")),
        &["database", "same-volume"],
    );
}

#[test]
fn health_storage_disk_samples_all_roots_without_a_daemon_sample() {
    sample_described_disk(None, &["database", "same-volume"]);
}

#[test]
fn health_storage_disk_uses_byte_and_ratio_hysteresis() {
    let mut tracker = Tracker::default();
    let steps = [
        (2 * GIB, 4 * GIB, State::Ok, State::Ok),
        (
            2 * GIB - 1,
            4 * GIB - 1,
            State::Low(2 * GIB - 1),
            State::Low(4 * GIB - 1),
        ),
        (
            5 * GIB / 2 - 1,
            5 * GIB - 1,
            State::Low(5 * GIB / 2 - 1),
            State::Low(5 * GIB - 1),
        ),
        (5 * GIB / 2, 5 * GIB, State::Ok, State::Ok),
    ];
    for (tick, (db_free, cache_free, db_state, cache_state)) in steps.into_iter().enumerate() {
        let sampled = tracker.refresh(
            tick as u64 * 60_000,
            || ["cache", "database"].map(PathBuf::from).into(),
            || None,
            fake_device,
            |path| {
                let (free_bytes, total_bytes) = if path == Path::new("database") {
                    (db_free, 100 * GIB)
                } else {
                    (cache_free, 400 * GIB)
                };
                Some(DiskSpace {
                    free_bytes,
                    total_bytes,
                })
            },
        );
        assert_eq!(sampled[0].state, cache_state, "cache tick {tick}");
        assert_eq!(sampled[1].state, db_state, "database tick {tick}");
    }
}

#[test]
fn health_storage_disk_skips_daemon_volume_and_samples_at_most_once_a_minute() {
    let reads = RefCell::new(Vec::new());
    let describes = Cell::new(0);
    let mut tracker = Tracker::default();
    let mut refresh = |ms| {
        tracker.refresh(
            ms,
            || ["same-volume", "database"].map(PathBuf::from).into(),
            || {
                describes.set(describes.get() + 1);
                (ms == 0).then(|| disk_sample("daemon"))
            },
            fake_device,
            |path| {
                reads.borrow_mut().push(path.to_owned());
                Some(DiskSpace {
                    free_bytes: GIB,
                    total_bytes: 100 * GIB,
                })
            },
        )
    };
    let first = refresh(0);
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].path, Path::new("database"));
    assert!(Arc::ptr_eq(&first, &refresh(59_999)));
    assert_eq!(describes.get(), 1);
    assert_eq!(*reads.borrow(), [PathBuf::from("database")]);
    assert_eq!(refresh(60_000).len(), 2);
    assert_eq!(describes.get(), 2);
    assert_eq!(
        *reads.borrow(),
        ["database", "database", "same-volume"].map(PathBuf::from)
    );
}

#[test]
fn health_storage_disk_reports_low_and_unknown_without_forgetting_hysteresis() {
    let cache = HealthRollupCache::new();
    let executor = crate::executor::Executor::new();
    let metrics = DispatchPathMetrics::new();
    let app = crate::test_app();
    let mut tracker = Tracker::default();
    let mut report = |tick: u64, free_bytes: Option<u64>| {
        let observations = tracker.refresh(
            tick * 60_000,
            || [PathBuf::from("database")].into(),
            || None,
            fake_device,
            |_| {
                free_bytes.map(|free_bytes| DiskSpace {
                    free_bytes,
                    total_bytes: 100 * GIB,
                })
            },
        );
        let mut rollup = HealthDiagnosticRollup::unavailable();
        rollup.storage_disk = observations;
        rollup.status = HealthStatus::Ok;
        rollup.detail = Some("existing health detail".into());
        rollup.stale_reason = None;
        cache.publish(Some(rollup));
        build_health_report(&cache, &executor, &Default::default(), &metrics, &app)
    };

    let low = report(0, Some(GIB));
    assert_eq!(low.status, HealthStatus::Degraded);
    let detail = low.detail.unwrap();
    assert!(detail.contains("existing health detail"));
    assert!(detail
        .lines()
        .any(|line| line == "low disk space for AFT storage at database (1.00 GiB free)"));
    assert_eq!(
        low.metrics.unwrap()["storage_disk"],
        json!([{"path": "database", "status": "low", "free_bytes": GIB}]),
    );

    let unknown = report(1, None);
    assert_eq!(unknown.status, HealthStatus::Ok);
    assert!(!unknown.detail.unwrap().contains("low disk space"));
    assert_eq!(
        unknown.metrics.unwrap()["storage_disk"],
        json!([{"path": "database", "status": "unknown"}]),
    );
    assert_eq!(report(2, Some(2 * GIB)).status, HealthStatus::Degraded);
    assert_eq!(report(3, Some(5 * GIB / 2)).status, HealthStatus::Ok);
}

#[test]
fn health_storage_disk_locates_a_directory_not_yet_created() {
    let parent = tempfile::tempdir().unwrap();
    let (resolved, device) = locate(parent.path()).unwrap();
    assert_eq!(
        locate(&parent.path().join("not-created").join("aft")),
        Some((resolved, device)),
    );
}
