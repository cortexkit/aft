//! Whether anyone uses the shim on the daemon connection of this process.
//!
//! AFT asks Service Connections who decides about bots only then. A computer
//! where the shim is switched off gets no question.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use super::automatic;

/// One attachment to the daemon. It ends with the connection.
#[derive(Default)]
#[doc(hidden)]
pub struct Attachment(AtomicBool);

// A shell's start can note the use without keeping an ended connection alive.
static ATTACHED: Mutex<Weak<Attachment>> = Mutex::new(Weak::new());

fn attached() -> Option<Arc<Attachment>> {
    ATTACHED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .upgrade()
}

impl Attachment {
    /// Note that a session or a shell came that has the shim switched on.
    pub fn note_use(&self) {
        self.0.store(true, Ordering::Release);
    }

    fn new_current() -> Arc<Self> {
        let attachment = Arc::new(Self::default());
        *ATTACHED.lock().unwrap_or_else(PoisonError::into_inner) = Arc::downgrade(&attachment);
        attachment
    }
}

/// Whether a route or a shell with the shim switched on came to this daemon
/// connection.
pub(crate) fn shim_switched_on() -> bool {
    attached().is_some_and(|attachment| attachment.0.load(Ordering::Acquire))
}

/// Note that a shell starts with the shim switched on.
#[doc(hidden)]
pub fn note_launch() {
    if let Some(attachment) = attached() {
        attachment.note_use();
    }
}

/// Called only by subc startup after registration, never by a standalone shim.
#[doc(hidden)]
pub fn attach(connection_file: &Path) -> Option<Arc<Attachment>> {
    if !aft_base::registration::module_consumer_allowed()
        || aft_base::registration::module_id().as_deref() != Some("aft")
    {
        return None;
    }
    automatic::note_daemon_connection(connection_file);
    Some(Attachment::new_current())
}

/// Make `shim_switched_on` true while the returned attachment lives.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn switch_on_for_test() -> Arc<Attachment> {
    let attachment = Attachment::new_current();
    attachment.note_use();
    attachment
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shim_counts_as_used_only_after_a_use_and_until_the_connection_ends() {
        let _lock = crate::test_env::process_env_lock();
        let attachment = Attachment::new_current();
        assert!(!shim_switched_on());
        note_launch();
        assert!(shim_switched_on());
        let next = Attachment::new_current();
        assert!(!shim_switched_on(), "a new connection starts anew");
        next.note_use();
        assert!(shim_switched_on());
        drop((attachment, next));
        assert!(!shim_switched_on());
        note_launch();
        assert!(!shim_switched_on());
    }
}
