//! Which panics end only their own call.
//!
//! A job that changes a project can leave it half changed when it panics, so
//! its actor is fatal and the module restarts. A read, a search or an
//! inspection leaves nothing behind but caches, and restarting for it would
//! fail every other agent's call as well.
//!
//! One thing can outlast such a panic: a standard lock that was held stays
//! poisoned, and later calls panic on it. So the module still restarts when
//! contained panics repeat.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::Lane;

const RESTART_AT: usize = 3;
const WINDOW: Duration = Duration::from_secs(10 * 60);

/// The contained panics of one executor.
pub(super) struct ContainedPanics(Mutex<RecentPanics>);

impl ContainedPanics {
    pub(super) fn new() -> Self {
        Self(Mutex::new(RecentPanics(VecDeque::new())))
    }

    /// Whether a panic on `lane` ends only its call. Counts the panic when it
    /// may.
    pub(super) fn contain(&self, lane: Lane) -> bool {
        lane_only_reads(lane)
            && self
                .0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .contain(Instant::now())
    }
}

fn lane_only_reads(lane: Lane) -> bool {
    match lane {
        Lane::PureRead
        | Lane::SerialLspStatus
        | Lane::HeavyInit
        | Lane::WarmSearch
        | Lane::ProviderMetadata
        | Lane::UrlFetch => true,
        Lane::Mutating | Lane::MaintenanceCommit | Lane::CallLedger => false,
    }
}

struct RecentPanics(VecDeque<Instant>);

impl RecentPanics {
    fn contain(&mut self, now: Instant) -> bool {
        self.0
            .retain(|at| now.saturating_duration_since(*at) < WINDOW);
        self.0.push_back(now);
        self.0.len() < RESTART_AT
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_third_panic_within_ten_minutes_is_not_contained() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut recent = RecentPanics(VecDeque::new());
        assert!(recent.contain(at(0)));
        assert!(recent.contain(at(300)));
        assert!(!recent.contain(at(599)));

        let mut recent = RecentPanics(VecDeque::new());
        assert!(recent.contain(at(0)));
        assert!(recent.contain(at(300)));
        assert!(recent.contain(at(600)), "the first one is old enough");
    }

    #[test]
    fn a_job_that_changes_something_is_never_contained() {
        let panics = ContainedPanics::new();
        for lane in [Lane::Mutating, Lane::MaintenanceCommit, Lane::CallLedger] {
            assert!(!panics.contain(lane), "{lane:?}");
        }
    }
}
