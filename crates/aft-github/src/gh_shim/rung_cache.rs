//! The recorded result of the last check of the write route (the "rung").
//!
//! The record saves short-lived shim processes a probe of the daemon. It says
//! that a route worked for one repository while certain owners were in force,
//! so it must not outlive them: a repository whose bot was removed a moment ago
//! has no route, whatever the record says.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use super::live_owners::OwnerView;
use super::{
    canonical_repository_key, executing_image, read_plain, write_plain, Rung, RungDetermination,
    StatePaths, TargetRepository, DISCOVERY_BUDGET, DISCOVERY_CACHE_TTL, RECENTLY_REACHABLE_WINDOW,
};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct RungRecord {
    pub(super) rung: Rung,
    pub(super) as_of_unix_secs: u64,
    #[serde(default)]
    pub(super) inputs: BTreeMap<String, String>,
    #[serde(default)]
    pub(super) manifest_version: Option<u64>,
    #[serde(default)]
    pub(super) recorded_by_image_path: Option<String>,
    #[serde(default)]
    pub(super) recorded_by_version: Option<String>,
    #[serde(default)]
    pub(super) recorded_by_repo_key: Option<String>,
    #[serde(default)]
    pub(super) last_reachable_unix_secs: Option<u64>,
    /// The owners in force when the route was checked
    /// ([`OwnerView::fingerprint`]). Absent while nobody decides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) owners: Option<String>,
}

#[derive(Clone, Debug)]
pub(super) struct RungRecordProvenance {
    pub(super) image_path: String,
    pub(super) version: String,
    pub(super) repo_key: String,
}

impl RungRecordProvenance {
    pub(super) fn for_target(target: &TargetRepository, cwd: &Path) -> Self {
        Self {
            image_path: executing_image().to_string_lossy().into_owned(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            repo_key: target
                .repository_key(cwd)
                .unwrap_or_else(|| "unresolved (no GitHub origin)".to_string()),
        }
    }
}

impl RungRecord {
    pub(super) fn fresh_at(&self, now: u64) -> bool {
        now.saturating_sub(self.as_of_unix_secs) < DISCOVERY_CACHE_TTL.as_secs()
    }

    pub(super) fn recently_reachable(&self, now: u64) -> bool {
        let reachable_at = self
            .last_reachable_unix_secs
            .unwrap_or(self.as_of_unix_secs);
        now.saturating_sub(reachable_at) < RECENTLY_REACHABLE_WINDOW.as_secs()
    }
}

impl RungDetermination {
    /// Tie the record to the owners that were read before the route was
    /// checked. If they change during the check, the record is not used again.
    pub(super) fn under(mut self, owners: &OwnerView) -> Self {
        self.record.owners = owners.fingerprint();
        self
    }
}

/// The recorded route for this target, if its owners are still in force.
///
/// The state directory is shared by every repository for this user. A rung
/// determined for another target (including a missing binding) says nothing
/// about this target's governance health, even during timeout fallback.
/// Legacy or unresolved provenance cannot establish a repository match.
pub(super) fn for_target(
    paths: &StatePaths,
    provenance: &RungRecordProvenance,
    owners: &OwnerView,
) -> Option<RungRecord> {
    load_rung_record(paths).filter(|record| {
        canonical_repository_key(&provenance.repo_key).is_some()
            && record.recorded_by_repo_key.as_deref() == Some(provenance.repo_key.as_str())
            // Without a list nobody knows whether the owner is still the same.
            && !matches!(owners, OwnerView::Live(None))
            && record.owners == owners.fingerprint()
    })
}

pub(super) fn load_rung_record(paths: &StatePaths) -> Option<RungRecord> {
    serde_json::from_slice(&read_plain(&paths.rung).ok()?).ok()
}

pub(super) fn write_rung_record_silently(paths: &StatePaths, record: &RungRecord) {
    let Ok(bytes) = serde_json::to_vec(record) else {
        return;
    };
    let _ = crate::private_storage::open_root(&paths.root);
    let temporary = paths.root.join("rung-cache.json.tmp");
    if write_plain(&temporary, &bytes).is_ok() {
        let _ = fs::rename(temporary, &paths.rung);
    }
}

/// When a discovery that starts now runs out of time.
pub(super) fn discovery_deadline() -> Instant {
    #[cfg(all(test, unix))]
    if EXPIRED_DISCOVERY.with(std::cell::Cell::get) {
        return Instant::now();
    }
    Instant::now() + DISCOVERY_BUDGET
}

#[cfg(all(test, unix))]
thread_local! {
    static EXPIRED_DISCOVERY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// While this lives, discovery on this thread is out of time at once, as when
/// reading the configuration and asking git took the whole budget.
#[cfg(all(test, unix))]
pub(super) struct ExpiredDiscovery;

#[cfg(all(test, unix))]
impl ExpiredDiscovery {
    pub(super) fn new() -> Self {
        EXPIRED_DISCOVERY.set(true);
        Self
    }
}

#[cfg(all(test, unix))]
impl Drop for ExpiredDiscovery {
    fn drop(&mut self) {
        EXPIRED_DISCOVERY.set(false);
    }
}
