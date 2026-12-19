use super::{App, AppContext};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

impl App {
    pub fn set_open_route_count(&self, count: usize) {
        self.open_routes.store(count, Ordering::SeqCst);
    }

    pub fn open_route_count(&self) -> usize {
        self.open_routes.load(Ordering::SeqCst)
    }
}

/// Owned by an installed route that can open meaning search for this actor.
#[doc(hidden)]
#[derive(Debug)]
pub struct MeaningOpenerGuard(Arc<AtomicUsize>);

impl Drop for MeaningOpenerGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl AppContext {
    /// Standing ownership exempts a root from idle artifact eviction only. It
    /// does not bypass strict verification, budgets, breaker checks, or leases.
    pub fn set_standing_artifact_exempt(&self, exempt: bool) {
        self.standing_artifact_exempt
            .store(exempt, Ordering::Release);
        self.sync_background_callgraph_refresh();
    }

    pub fn set_worker_only_routes(&self, worker_only: bool) {
        self.worker_only_routes
            .store(worker_only, Ordering::Release);
        self.sync_background_callgraph_refresh();
    }

    pub(crate) fn background_callgraph_refresh_allowed(&self) -> bool {
        !self.worker_only_routes.load(Ordering::Acquire)
            || self.standing_artifact_exempt.load(Ordering::Acquire)
            || self.project_folder_index_held.load(Ordering::Acquire)
    }

    #[doc(hidden)]
    pub fn set_project_folder_index_held(&self, held: bool) {
        self.project_folder_index_held
            .store(held, Ordering::Release);
        self.sync_background_callgraph_refresh();
    }

    fn sync_background_callgraph_refresh(&self) {
        if let Some(checkout) = self.data_checkout.lock().as_ref() {
            checkout.set_background_refresh(self.background_callgraph_refresh_allowed());
        }
    }

    #[doc(hidden)]
    pub fn track_meaning_opener(&self) -> MeaningOpenerGuard {
        self.meaning_openers.fetch_add(1, Ordering::AcqRel);
        MeaningOpenerGuard(Arc::clone(&self.meaning_openers))
    }

    #[doc(hidden)]
    pub fn has_meaning_opener(&self) -> bool {
        self.meaning_openers.load(Ordering::Acquire) != 0
    }
}
