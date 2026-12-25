use super::{
    inspect_cancellation_requested, request_deadline_terminal, scoped_coverage_candidates,
    InspectCategory, InspectPhaseEntry, InspectPhaseId, InspectPhaseLog, InspectRequestDeadline,
    InspectSnapshot, InspectTerminal, JobScope, DEFERRED_INSPECT_ROOTS,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aft_engine::cache_freshness::{zero_hash, SourceStamp};

pub(super) struct DeferredInspectRootPermit {
    root: PathBuf,
}

impl DeferredInspectRootPermit {
    pub(super) fn acquire(root: PathBuf, deadline: InspectRequestDeadline) -> Option<Self> {
        let (roots, changed) = &*DEFERRED_INSPECT_ROOTS;
        let mut active = roots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while active.contains(&root) {
            if inspect_cancellation_requested() || !deadline.has_work_budget() {
                return None;
            }
            let wait = Duration::from_millis(50)
                .min(deadline.work_at().saturating_duration_since(Instant::now()));
            let (next, _) = changed
                .wait_timeout(active, wait)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            active = next;
        }
        if inspect_cancellation_requested() || !deadline.has_work_budget() {
            return None;
        }
        active.insert(root.clone());
        Some(Self { root })
    }
}

impl Drop for DeferredInspectRootPermit {
    fn drop(&mut self) {
        let (roots, changed) = &*DEFERRED_INSPECT_ROOTS;
        let mut active = roots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        active.remove(&self.root);
        changed.notify_one();
    }
}

/// File states (without content hashes) and manifest hashes. Only a project-wide census carries the
/// inventory shared by its scanners and the checkout that supplied it.
pub(super) struct InspectRootStatSnapshot(
    pub(super) Vec<(PathBuf, SourceStamp)>,
    pub(super) Option<Arc<crate::inspect::inventory::InspectInventory>>,
    pub(super) Vec<(PathBuf, blake3::Hash)>,
    pub(super) Option<Arc<crate::data_layer::runtime::DataCheckout>>,
);

impl std::fmt::Debug for InspectRootStatSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("InspectRootStatSnapshot")
            .field(&self.0)
            .field(&self.1)
            .field(&self.2)
            .field(&self.3.is_some())
            .finish()
    }
}

impl PartialEq for InspectRootStatSnapshot {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0 && self.2 == other.2
    }
}

impl Eq for InspectRootStatSnapshot {}

pub(super) enum InspectStatScope<'a> {
    Project(&'a Path),
    Diagnostics {
        snapshot: &'a InspectSnapshot,
        scope: &'a JobScope,
        include_tests: bool,
    },
}

impl InspectStatScope<'_> {
    pub(super) fn capture(
        &self,
        deadline: InspectRequestDeadline,
        checkout: Option<Arc<crate::data_layer::runtime::DataCheckout>>,
        initial: bool,
    ) -> Result<InspectRootStatSnapshot, String> {
        match self {
            Self::Project(root) => {
                let mut captured =
                    capture_inspect_root_stats_from(root, Some(deadline), checkout, initial)?;
                if initial {
                    // The checks compare their stored rows with these states
                    // instead of reading every file's state again.
                    if let Some(inventory) = captured.1.as_mut().and_then(Arc::get_mut) {
                        inventory.record_census(&captured.0);
                    }
                }
                Ok(captured)
            }
            Self::Diagnostics {
                snapshot,
                scope,
                include_tests,
            } => {
                // The checker reads these files from disk, including explicit
                // files the session project's index or source walker excludes.
                let candidates = scoped_coverage_candidates(
                    snapshot,
                    scope,
                    &snapshot.config,
                    Some(deadline.work_at()),
                    *include_tests,
                );
                let timeout = || deadline.timeout_detail(InspectPhaseId::StatVerification);
                // Diagnostics reports a capped walk separately. Still verify
                // the files it could enumerate within the request budget.
                let files =
                    capture_file_stats(&candidates.files, || deadline.has_work_budget(), timeout)?;
                Ok(InspectRootStatSnapshot(files, None, Vec::new(), None))
            }
        }
    }
}

#[cfg(test)]
pub(super) fn capture_inspect_root_stats_until(
    root: &Path,
    deadline: Option<InspectRequestDeadline>,
) -> Result<InspectRootStatSnapshot, String> {
    capture_inspect_root_stats_from(root, deadline, None, false)
}

/// The root's stat snapshot, listing its sources from `checkout`'s current
/// view when one is bound and stands in for a walk, and from a walk of the
/// folder otherwise.
fn capture_inspect_root_stats_from(
    root: &Path,
    deadline: Option<InspectRequestDeadline>,
    checkout: Option<Arc<crate::data_layer::runtime::DataCheckout>>,
    initial: bool,
) -> Result<InspectRootStatSnapshot, String> {
    capture_root_stats(
        root,
        checkout,
        deadline
            .filter(|_| initial)
            .map(InspectRequestDeadline::work_at),
        move || deadline.is_none_or(InspectRequestDeadline::has_work_budget),
        move || {
            deadline
                .expect("checked request deadline")
                .timeout_detail(InspectPhaseId::StatVerification)
        },
    )
}

#[cfg(test)]
pub(super) fn capture_inspect_root_stats_while(
    root: &Path,
    checkout: Option<Arc<crate::data_layer::runtime::DataCheckout>>,
    has_work_budget: impl Fn() -> bool + Send + Sync + 'static,
    timeout_detail: impl Fn() -> String,
) -> Result<InspectRootStatSnapshot, String> {
    capture_root_stats(root, checkout, None, has_work_budget, timeout_detail)
}

fn capture_root_stats(
    root: &Path,
    checkout: Option<Arc<crate::data_layer::runtime::DataCheckout>>,
    wait_until: Option<Instant>,
    has_work_budget: impl Fn() -> bool + Send + Sync + 'static,
    timeout_detail: impl Fn() -> String,
) -> Result<InspectRootStatSnapshot, String> {
    #[cfg(test)]
    let _profile = crate::walk_profile::Walk::start("freshness_listing");
    let has_work_budget = Arc::new(has_work_budget);
    let walk_budget = Arc::clone(&has_work_budget);
    let from_store = checkout.as_ref().and_then(|checkout| {
        crate::inspect::inventory::InspectInventory::from_bound_checkout(
            root,
            checkout,
            wait_until,
            inspect_cancellation_requested,
        )
    });
    // If the initial census had to walk, use a walk again at verification,
    // even if the checkout became ready in the meantime.
    let checkout = from_store.as_ref().and(checkout);
    let inventory = Arc::new(from_store.unwrap_or_else(|| {
        crate::inspect::inventory::InspectInventory::collect(root, move || walk_budget())
    }));
    let files = capture_file_stats(&inventory.sources, || has_work_budget(), &timeout_detail)?;
    // Verify manifest membership as well as hashes so a manifest added during
    // the request cannot make an earlier snapshot appear current.
    let mut manifests = Vec::new();
    for manifest in &inventory.manifests {
        if !has_work_budget() {
            return Err(timeout_detail());
        }
        let contents = crate::bounded_io::read_config(manifest).map_err(|error| {
            format!(
                "failed to stat {} during inspect verification: {error}",
                manifest.display()
            )
        })?;
        manifests.push((manifest.clone(), blake3::hash(&contents)));
        crate::tool_progress::report();
    }
    if !has_work_budget() {
        return Err(timeout_detail());
    }
    Ok(InspectRootStatSnapshot(
        files,
        Some(inventory),
        manifests,
        checkout,
    ))
}

fn capture_file_stats(
    sources: &[PathBuf],
    has_work_budget: impl Fn() -> bool,
    timeout_detail: impl Fn() -> String,
) -> Result<Vec<(PathBuf, SourceStamp)>, String> {
    let mut files = Vec::new();
    for file in sources {
        if !has_work_budget() {
            return Err(timeout_detail());
        }
        #[cfg(test)]
        INSPECT_STAT_CALLS.with(|count| count.set(count.get() + 1));
        match std::fs::metadata(file) {
            Ok(metadata) => files.push((file.clone(), SourceStamp::new(&metadata, zero_hash()))),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err("a project file changed during inspect stat verification".to_string());
            }
            Err(error) => {
                return Err(format!(
                    "failed to stat {} during inspect verification: {error}",
                    file.display()
                ));
            }
        }
        crate::tool_progress::report();
    }
    // An exhausted iterator may mean timeout, including roots with no source
    // files at all. Never mistake a partial census for a fresh empty snapshot.
    if !has_work_budget() {
        return Err(timeout_detail());
    }
    files.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(files)
}

#[cfg(test)]
thread_local! {
    pub(super) static INSPECT_STAT_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(super) fn verify_final_root_stats(
    stat_scope: &InspectStatScope<'_>,
    initial_stats: &InspectRootStatSnapshot,
    phase_log: &InspectPhaseLog,
    deadline: InspectRequestDeadline,
    categories: impl Iterator<Item = InspectCategory>,
) -> Result<(), InspectTerminal> {
    let phase_entry =
        InspectPhaseEntry::category(InspectPhaseId::StatVerification, InspectCategory::Metrics)
            .with_also_satisfied(categories);
    if !deadline.has_work_budget() {
        return Err(request_deadline_terminal(Some(phase_entry), deadline));
    }
    let stat_phase = phase_log.start(phase_entry);
    match stat_scope.capture(deadline, initial_stats.3.clone(), false) {
        Ok(final_stats) if final_stats == *initial_stats => {
            stat_phase.complete();
            Ok(())
        }
        Ok(_) => {
            stat_phase.fail("project files changed while inspect was running");
            Err(InspectTerminal::Interrupted(
                "files changed during stat verification",
            ))
        }
        Err(detail) if detail.contains("inspect_request_timeout") => {
            stat_phase.fail(&detail);
            Err(InspectTerminal::PhaseFailed {
                failed_phase: Some(InspectPhaseEntry::category(
                    InspectPhaseId::StatVerification,
                    InspectCategory::Metrics,
                )),
                failure_reason: "inspect_request_timeout",
                failure_detail: Some(detail),
            })
        }
        Err(detail) => {
            stat_phase.fail(&detail);
            Err(InspectTerminal::PhaseFailed {
                failed_phase: Some(InspectPhaseEntry::category(
                    InspectPhaseId::StatVerification,
                    InspectCategory::Metrics,
                )),
                failure_reason: "inspect_not_fresh",
                failure_detail: Some(detail),
            })
        }
    }
}
