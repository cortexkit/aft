#[cfg(target_os = "linux")]
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, OnceLock, Weak,
};

#[derive(Debug, PartialEq, Eq)]
pub enum RepairStatus {
    Pending,
    Complete,
    Failed,
}

/// A repair target for one filter runtime. The native watcher fills the slot
/// once at attachment; the drain reads the slot carried by the installed
/// `WatcherThreadHandle`, never a slot from an unpublished watcher. Backend
/// exit fails its fences, and replacing the dispatch receiver retires the
/// entire slot together with any recovery for that receiver.
#[derive(Clone, Debug, Default)]
#[doc(hidden)]
pub struct WatchRepairSlot {
    #[cfg(target_os = "linux")]
    target: Arc<OnceLock<RepairTarget>>,
}

#[cfg(target_os = "linux")]
#[derive(Debug)]
struct RepairTarget {
    repair: Arc<BackendWatchRepair>,
    wake: Weak<super::mailbox::Wake>,
}

impl WatchRepairSlot {
    #[cfg(target_os = "linux")]
    pub(super) fn install(
        &self,
        repair: &Arc<BackendWatchRepair>,
        wake: &Arc<super::mailbox::Wake>,
    ) {
        assert!(
            self.target
                .set(RepairTarget {
                    repair: repair.clone(),
                    wake: Arc::downgrade(wake)
                })
                .is_ok(),
            "a watcher runtime has only one native backend"
        );
    }

    pub fn pending_native_loss(&self) -> Option<u64> {
        #[cfg(target_os = "linux")]
        return self
            .target
            .get()
            .and_then(|target| target.repair.pending_native_loss());
        #[cfg(not(target_os = "linux"))]
        None
    }

    pub fn finish_native_loss(&self, sequence: u64) {
        #[cfg(target_os = "linux")]
        if let Some(target) = self.target.get() {
            target
                .repair
                .repaired_through
                .fetch_max(sequence, Ordering::AcqRel);
        }
        #[cfg(not(target_os = "linux"))]
        let _ = sequence;
    }

    pub fn request_watch_repair(&self) -> WatchRepair {
        #[cfg(target_os = "linux")]
        {
            if let Some(target) = self
                .target
                .get()
                .filter(|target| !target.repair.stopped.load(Ordering::Acquire))
            {
                if let Some(wake) = target.wake.upgrade() {
                    let request = WatchRepair::request(&target.repair);
                    if wake.signal() {
                        return request;
                    }
                }
            }
            WatchRepair::unavailable()
        }
        #[cfg(not(target_os = "linux"))]
        WatchRepair::default()
    }

    #[cfg(all(target_os = "linux", feature = "test-support"))]
    pub fn note_native_loss_for_test(&self) {
        self.target
            .get()
            .expect("test attached the native backend")
            .repair
            .note_loss();
    }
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
            if backend.stopped.load(Ordering::Acquire) {
                return RepairStatus::Failed;
            }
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
    stopped: AtomicBool,
    native_loss: AtomicU64,
    repaired_through: AtomicU64,
}

#[cfg(target_os = "linux")]
impl BackendWatchRepair {
    pub(super) fn note_loss(&self) {
        // The raw inbox may be full. Keep loss information even if it drops
        // the rescan event or the backend exits before the drain receives it.
        self.native_loss.fetch_add(1, Ordering::Release);
    }

    fn pending_native_loss(&self) -> Option<u64> {
        let loss = self.native_loss.load(Ordering::Acquire);
        (loss > self.repaired_through.load(Ordering::Acquire)).then_some(loss)
    }

    pub(super) fn lifetime(self: &Arc<Self>) -> RepairLifetime {
        RepairLifetime(self.clone())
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

#[cfg(target_os = "linux")]
pub(super) struct RepairLifetime(Arc<BackendWatchRepair>);

#[cfg(target_os = "linux")]
impl Drop for RepairLifetime {
    fn drop(&mut self) {
        self.0.stopped.store(true, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watcher_repair_without_a_registered_backend_is_immediate() {
        let fence = WatchRepairSlot::default().request_watch_repair();
        #[cfg(target_os = "linux")]
        assert_eq!(fence.status(), RepairStatus::Failed);
        #[cfg(not(target_os = "linux"))]
        assert!(fence.is_complete());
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
