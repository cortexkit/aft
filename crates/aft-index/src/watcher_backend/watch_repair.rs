#[cfg(target_os = "linux")]
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Weak,
};

#[derive(Debug, PartialEq, Eq)]
pub enum RepairStatus {
    Pending,
    Complete,
    Failed,
}

/// A fence for an authoritative content scan after the backend repairs its watches.
#[derive(Debug, Default)]
#[doc(hidden)]
pub struct WatchRepair {
    unavailable: bool,
    #[cfg(target_os = "linux")]
    request: Option<(Weak<BackendWatchRepair>, u64)>,
}

impl WatchRepair {
    pub fn status(&self) -> RepairStatus {
        if self.unavailable {
            return RepairStatus::Failed;
        }
        #[cfg(target_os = "linux")]
        if let Some((backend, sequence)) = &self.request {
            let Some(backend) = backend.upgrade() else {
                return RepairStatus::Failed;
            };
            return if backend.acknowledged.load(Ordering::Acquire) >= *sequence {
                RepairStatus::Complete
            } else {
                RepairStatus::Pending
            };
        }
        RepairStatus::Complete
    }

    #[cfg(target_os = "linux")]
    pub(super) fn request(backend: &Arc<BackendWatchRepair>) -> Self {
        Self {
            request: Some((Arc::downgrade(backend), backend.request())),
            unavailable: false,
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn unavailable() -> Self {
        Self {
            unavailable: true,
            request: None,
        }
    }

    #[cfg(test)]
    pub(super) fn is_complete(&self) -> bool {
        self.status() == RepairStatus::Complete
    }
}

#[cfg(target_os = "linux")]
#[derive(Debug, Default)]
pub(super) struct BackendWatchRepair {
    requested: AtomicU64,
    acknowledged: AtomicU64,
    pub(super) attached_after_loss: Option<u64>,
}

#[cfg(target_os = "linux")]
impl BackendWatchRepair {
    pub(super) fn new(attached_after_loss: Option<u64>) -> Self {
        Self {
            attached_after_loss,
            ..Self::default()
        }
    }
    pub(super) fn request(&self) -> u64 {
        self.requested.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub(super) fn pending(&self) -> Option<u64> {
        let sequence = self.requested.load(Ordering::Acquire);
        (sequence > self.acknowledged.load(Ordering::Relaxed)).then_some(sequence)
    }

    pub(super) fn acknowledge(&self, sequence: u64) {
        self.acknowledged.store(sequence, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    use super::*;

    #[test]
    fn watcher_repair_without_a_registered_backend_is_immediate() {
        let counters = crate::watcher_backend::counters::WatcherCounters::default();
        let matcher = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1));
        assert!(counters.request_watch_repair(&matcher).is_complete());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn watcher_repair_old_acknowledgment_leaves_new_loss_pending() {
        let backend = Arc::new(BackendWatchRepair::default());
        let first = WatchRepair::request(&backend);
        let walking = backend.pending().unwrap();
        let second = WatchRepair::request(&backend);
        backend.acknowledge(walking);
        assert!(first.is_complete());
        assert!(!second.is_complete());
        backend.acknowledge(backend.pending().unwrap());
        assert!(second.is_complete());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn watcher_review_dropped_backend_fails_repair_fence() {
        let backend = Arc::new(BackendWatchRepair::default());
        let fence = WatchRepair::request(&backend);
        assert_eq!(fence.status(), RepairStatus::Pending);
        drop(backend);
        assert_eq!(fence.status(), RepairStatus::Failed);
    }
}
