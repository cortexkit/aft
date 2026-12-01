//! Test-only pause points in the release of a restart-held bash call.
//!
//! A release commits its ledger entry and the task's new notice obligation in
//! one transaction, then updates the task in memory. Tests use this hook to
//! let the command finish inside that window and check that the call still
//! gets one terminal entry and its session exactly one notice.

use std::sync::{Arc, Mutex};

pub type Hook = Arc<dyn Fn(&str) + Send + Sync>;

static AFTER_LEDGER_COMMIT: Mutex<Option<Hook>> = Mutex::new(None);

/// Runs `hook` with the task ID after each release's ledger commit and before
/// the task's in-memory update. `None` removes it.
pub fn set_after_ledger_commit(hook: Option<Hook>) {
    *AFTER_LEDGER_COMMIT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = hook;
}

pub(crate) fn after_ledger_commit(task_id: &str) {
    let hook = AFTER_LEDGER_COMMIT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    if let Some(hook) = hook {
        hook(task_id);
    }
}
