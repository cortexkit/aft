use std::sync::{atomic::Ordering, Arc};

use super::DispatchPathMetrics;

pub(in crate::subc) struct DeferredBashWaitGuard {
    metrics: Arc<DispatchPathMetrics>,
}

impl DeferredBashWaitGuard {
    pub(in crate::subc) fn new(metrics: &Arc<DispatchPathMetrics>) -> Self {
        metrics
            .deferred_bash_waits_in_flight
            .fetch_add(1, Ordering::Relaxed);
        Self {
            metrics: Arc::clone(metrics),
        }
    }
}

impl Drop for DeferredBashWaitGuard {
    fn drop(&mut self) {
        self.metrics
            .deferred_bash_waits_in_flight
            .fetch_sub(1, Ordering::Relaxed);
    }
}

pub(in crate::subc) struct ResponseTaskGuard {
    metrics: Arc<DispatchPathMetrics>,
}

impl ResponseTaskGuard {
    pub(in crate::subc) fn new(metrics: &Arc<DispatchPathMetrics>) -> Self {
        metrics.response_tasks_live.fetch_add(1, Ordering::Relaxed);
        Self {
            metrics: Arc::clone(metrics),
        }
    }
}

impl Drop for ResponseTaskGuard {
    fn drop(&mut self) {
        self.metrics
            .response_tasks_live
            .fetch_sub(1, Ordering::Relaxed);
    }
}
