//! Test-only pause points in the release of a restart-held bash call.
//!
//! A release commits its ledger entry and the task's new notice obligation in
//! one transaction, then updates the task in memory. Tests use this hook to
//! let the command finish inside that window and check that the call still
//! gets one terminal entry and its session exactly one notice.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

pub type Hook = Arc<dyn Fn() + Send + Sync>;

fn hooks() -> &'static Mutex<HashMap<String, Hook>> {
    static HOOKS: OnceLock<Mutex<HashMap<String, Hook>>> = OnceLock::new();
    HOOKS.get_or_init(Default::default)
}

/// Runs `hook` after the release of `task_id` commits its ledger entry and
/// before the task's in-memory update. `None` removes it. Hooks are kept per
/// task so tests running in parallel do not replace each other's.
pub fn set_after_ledger_commit(task_id: &str, hook: Option<Hook>) {
    let mut hooks = hooks()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match hook {
        Some(hook) => hooks.insert(task_id.to_owned(), hook),
        None => hooks.remove(task_id),
    };
}

pub(crate) fn after_ledger_commit(task_id: &str) {
    let hook = hooks()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(task_id)
        .cloned();
    if let Some(hook) = hook {
        hook();
    }
}
