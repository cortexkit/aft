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
pub enum State {
    Unknown,
    Ok,
    Low(u64),
}

#[derive(Debug, Eq, PartialEq)]
pub struct Observation {
    pub path: PathBuf,
    pub state: State,
}

#[derive(Default)]
pub struct Tracker {
    checked_at_ms: Option<u64>,
    observations: Arc<[Observation]>,
    low_devices: BTreeMap<PathBuf, u64>,
}

impl Tracker {
    pub fn refresh(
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

pub fn locate(path: &Path) -> Option<(PathBuf, u64)> {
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
