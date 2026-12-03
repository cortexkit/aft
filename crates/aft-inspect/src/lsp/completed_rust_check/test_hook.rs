//! Test control over the capture that certifies a completed Rust check: a
//! test can hold the capture while it runs, make it look slower than it is,
//! or make it fail, without real slowness or a broken toolchain.

use std::time::{Duration, Instant};

#[derive(Default)]
pub(crate) struct CertifyHook {
    /// Signalled when a certification capture starts.
    pub(crate) entered: Option<crossbeam_channel::Sender<()>>,
    /// When set, the capture waits until a message arrives or the sender is
    /// dropped. Dropping it also frees the capture if the test fails first.
    pub(crate) release: Option<crossbeam_channel::Receiver<()>>,
    /// Time the capture treats as already spent: its deadline moves this much
    /// earlier, as if fingerprinting the inputs had been slow.
    pub(crate) elapsed: Duration,
    /// Make the capture fail, as if the inputs could not be fingerprinted.
    pub(crate) fail: bool,
    /// Make the capture panic.
    pub(crate) panic: bool,
    /// When set, a certification counts as refused this long after it was
    /// requested instead of after the capture budget and its grace period.
    pub(crate) expires_after: Option<Duration>,
}

impl CertifyHook {
    /// Run at the start of a certification capture. Returns the deadline the
    /// capture keeps after the time this hook says was already spent.
    pub(crate) fn enter(&self, deadline: Instant) -> Instant {
        if let Some(entered) = &self.entered {
            let _ = entered.send(());
        }
        if let Some(release) = &self.release {
            let _ = release.recv();
        }
        assert!(!self.panic, "the certification capture panicked");
        deadline
            .checked_sub(self.elapsed)
            .unwrap_or_else(Instant::now)
    }
}
