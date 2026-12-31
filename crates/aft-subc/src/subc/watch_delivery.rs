//! Health reporting for durable watch gaps.
use super::*;
use std::sync::{Mutex, Weak};

#[derive(Default)]
pub(super) struct WatchDelivery {
    executor: Mutex<Weak<Executor>>,
}

impl WatchDelivery {
    pub(super) fn install(&self, executor: &Arc<Executor>) {
        *self.executor.lock().unwrap() = Arc::downgrade(executor);
    }

    pub(super) fn health(&self) -> serde_json::Value {
        let attached = self.executor.lock().unwrap().upgrade().is_some();
        let (gaps, missing, uncertain) = if attached {
            crate::db::bash_watches::watch_gap_health()
        } else {
            (0, 0, false)
        };
        health_from_census(gaps, missing, uncertain)
    }
}

pub fn health_from_census(gaps: u64, missing: u64, uncertain: bool) -> serde_json::Value {
    let reason = if gaps > 0 {
        Some("retry_overflow")
    } else if uncertain {
        Some("watch_gap_persistence_unconfirmed")
    } else {
        None
    };
    serde_json::json!({
        "outstanding_watch_gaps": gaps,
        "known_missing_occurrences": missing,
        "status": if reason.is_some() { "degraded" } else { "ok" },
        "reason": reason,
    })
}
