use std::time::{Duration, Instant};

// Give the server time to prepare cleanup for when its last session disconnects,
// if the proxy's initialize request is already on the wire.
const INITIALIZE_CANCEL_GRACE: Duration = Duration::from_secs(10);

/// Shared by the startup worker and proxy registration, so process exit can
/// shorten the wait even after the manager drops its startup reservation.
#[derive(Debug, Default)]
pub(super) struct InitializeCancellation(parking_lot::Mutex<Option<Instant>>);

impl InitializeCancellation {
    pub(super) fn cancel(&self, cutoff: Option<Instant>) {
        let mut deadline = self.0.lock();
        let grace = Instant::now() + INITIALIZE_CANCEL_GRACE;
        let cutoff = cutoff.map_or(grace, |cutoff| cutoff.min(grace));
        *deadline = Some(deadline.map_or(cutoff, |previous| previous.min(cutoff)));
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        *self.0.lock()
    }
}
