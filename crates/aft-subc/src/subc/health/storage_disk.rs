use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use subc_control::disk::DiskStatus;
use subc_os::host::{disk_space, DiskSpace};

use super::{HealthReport, HealthRollupCache, HealthStatus};
use crate::late_result_bus::ConnectionHealth;

const SAMPLE_INTERVAL_MS: u64 = 60_000;
const LOW_DISK_DETAIL: &str = "low disk space for AFT storage at <path> (<free> free)";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum State {
    Unknown,
    Ok,
    Low(u64),
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct Observation {
    path: PathBuf,
    state: State,
}

#[derive(Default)]
struct Tracker {
    checked_at_ms: Option<u64>,
    observations: Arc<[Observation]>,
    low_devices: BTreeMap<PathBuf, u64>,
}

impl Tracker {
    fn refresh(
        &mut self,
        now_ms: u64,
        roots: impl FnOnce() -> BTreeSet<PathBuf>,
        describe_disk: impl FnOnce() -> Option<DiskStatus>,
        locate: impl Fn(&Path) -> Option<(PathBuf, u64)>,
        free_space: impl Fn(&Path) -> Option<DiskSpace>,
    ) -> Arc<[Observation]> {
        if self
            .checked_at_ms
            .is_some_and(|last| now_ms.saturating_sub(last) < SAMPLE_INTERVAL_MS)
        {
            return self.observations.clone();
        }
        self.checked_at_ms = Some(now_ms);
        let daemon_device = describe_disk().and_then(|disk| {
            let path = Path::new(&disk.path);
            // A relative path is relative to the daemon's working directory.
            if !path.is_absolute() {
                return None;
            }
            locate(path).map(|(_, device)| device)
        });
        let mut previous_low = std::mem::take(&mut self.low_devices);
        self.observations = roots()
            .into_iter()
            .filter_map(|path| {
                let last_low = previous_low.remove(&path);
                let (state, remember_low) = match locate(&path) {
                    Some((_, device)) if daemon_device == Some(device) => return None,
                    Some((resolved, device)) => {
                        let was_low = last_low == Some(device);
                        match free_space(&resolved) {
                            Some(space) => {
                                let low = subc_control::disk::is_low(
                                    space.free_bytes,
                                    space.total_bytes,
                                    was_low,
                                );
                                if low {
                                    (State::Low(space.free_bytes), Some(device))
                                } else {
                                    (State::Ok, None)
                                }
                            }
                            None => (State::Unknown, last_low.filter(|_| was_low)),
                        }
                    }
                    None => (State::Unknown, last_low),
                };
                // A failed read is unknown now, but cannot prove recovery.
                if let Some(device) = remember_low {
                    self.low_devices.insert(path.clone(), device);
                }
                Some(Observation { path, state })
            })
            .collect();
        self.observations.clone()
    }
}

fn locate(path: &Path) -> Option<(PathBuf, u64)> {
    // Sample the nearest existing directory for a store not yet created.
    // Broken links and permission errors cannot identify the intended volume.
    for ancestor in std::path::absolute(path).ok()?.ancestors() {
        match ancestor.canonicalize() {
            Ok(resolved) => {
                let (_, device) = aft_base::volume::volume_anchor(&resolved)?;
                return Some((resolved, device));
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                if !ancestor
                    .symlink_metadata()
                    .is_err_and(|error| error.kind() == ErrorKind::NotFound)
                {
                    return None;
                }
            }
            Err(_) => return None,
        }
    }
    None
}

#[derive(Default)]
pub(super) struct StorageDisk {
    startup_roots: BTreeSet<PathBuf>,
    bus_health: Option<ConnectionHealth>,
    tracker: Mutex<Tracker>,
}

impl StorageDisk {
    pub(super) fn refresh<'a>(
        &self,
        now_ms: u64,
        roots: impl Iterator<Item = &'a PathBuf>,
    ) -> Arc<[Observation]> {
        let Some(bus_health) = self.bus_health.as_ref() else {
            return Arc::default();
        };
        self.tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .refresh(
                now_ms,
                || {
                    self.startup_roots
                        .iter()
                        .cloned()
                        .chain(roots.cloned())
                        .collect()
                },
                // The module channel accepts only module ops. The bus already
                // has a consumer connection for the client op server.describe.
                || bus_health.describe_daemon().and_then(|reply| reply.disk),
                locate,
                disk_space,
            )
    }
}

impl HealthRollupCache {
    pub(in crate::subc) fn with_storage_disk(
        mut self,
        storage_dir: &Path,
        startup_ctx: Option<&crate::context::AppContext>,
        bus_health: ConnectionHealth,
    ) -> Self {
        self.storage_disk.bus_health = Some(bus_health);
        self.storage_disk
            .startup_roots
            .insert(storage_dir.to_owned());
        if let Some(ctx) = startup_ctx {
            self.storage_disk.startup_roots.insert(ctx.cache_dir());
        }
        self
    }
}

pub(super) fn apply(observations: &[Observation], report: &mut HealthReport) {
    if observations.is_empty() {
        return;
    }
    let rows = observations.iter().map(|observation| {
        let path = super::abbreviated_health_path(&observation.path.to_string_lossy());
        match observation.state {
            State::Unknown => json!({"path": path, "status": "unknown"}),
            State::Ok => json!({"path": path, "status": "ok"}),
            State::Low(bytes) => {
                if report.status == HealthStatus::Ok {
                    report.status = HealthStatus::Degraded;
                }
                let detail = report.detail.get_or_insert_with(String::new);
                if !detail.is_empty() {
                    detail.push('\n');
                }
                detail.push_str(
                    &LOW_DISK_DETAIL
                        .replace("<free>", &format_free(bytes))
                        .replace("<path>", &path.replace(['\n', '\r'], " ")),
                );
                json!({"path": path, "status": "low", "free_bytes": bytes})
            }
        }
    });
    let rows = Value::Array(rows.collect());
    if let Some(metrics) = report.metrics.as_mut() {
        metrics["storage_disk"] = rows;
    }
}

fn format_free(bytes: u64) -> String {
    for (unit, divisor) in [("GiB", 1 << 30), ("MiB", 1 << 20), ("KiB", 1 << 10)] {
        if bytes >= divisor {
            return format!("{:.2} {unit}", bytes as f64 / divisor as f64);
        }
    }
    format!("{bytes} B")
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use super::*;
    use crate::subc::health::{build_health_report, DispatchPathMetrics, HealthDiagnosticRollup};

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
            cache.publish(Some(HealthDiagnosticRollup {
                storage_disk: observations,
                status: HealthStatus::Ok,
                detail: Some("existing health detail".into()),
                stale_reason: None,
                ..HealthDiagnosticRollup::unavailable()
            }));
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
}
