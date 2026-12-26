//! Earlier calls that a build-server job did not wait out.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

/// An earlier call of the job's model step, or of the session whose Code Mode
/// program started the job, that could still change files when the job stopped
/// waiting for it. The daemon's step gate keeps this up to date
/// until the call ends; the job reads it when the build server is about to copy
/// the checkout.
#[doc(hidden)]
#[derive(Default)]
pub struct EarlierStepCall {
    /// Set once the call is a shell command running on this machine.
    local_task: OnceLock<String>,
    finished: AtomicBool,
}

impl EarlierStepCall {
    #[doc(hidden)]
    pub fn started_locally(&self, task_id: &str) {
        self.local_task.get_or_init(|| task_id.to_owned());
    }

    #[doc(hidden)]
    pub fn finish(&self) {
        self.finished.store(true, Ordering::SeqCst);
    }

    #[doc(hidden)]
    pub fn is_finished(&self) -> bool {
        self.finished.load(Ordering::SeqCst)
    }

    pub(crate) fn local_task(&self) -> Option<&str> {
        self.local_task.get().map(String::as_str)
    }
}

/// The calls the job being started on this thread did not wait out.
pub(crate) fn for_spawn() -> Vec<std::sync::Arc<EarlierStepCall>> {
    super::CURRENT_SPAWN_RECEIPT.with(|slot| {
        slot.borrow()
            .as_ref()
            .map(|receipt| receipt.earlier_step_calls.clone())
            .unwrap_or_default()
    })
}
