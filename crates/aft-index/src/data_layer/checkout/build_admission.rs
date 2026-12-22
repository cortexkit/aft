use std::path::Path;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

use super::{
    checkpoint, BuildCause, BuildReport, BuildReservation, Checkout, DataError, WriteClass,
};
use crate::memory::{request_checkout_allocator_relief, CheckoutReliefSource};

pub(in crate::data_layer) const COLD_BUILD_CAP: usize = 2;
static ADMISSION: ColdBuildAdmission = ColdBuildAdmission::new(COLD_BUILD_CAP);

pub(super) struct ColdBuildAdmission {
    limit: usize,
    running: Mutex<usize>,
    released: Condvar,
}

impl ColdBuildAdmission {
    pub(super) const fn new(limit: usize) -> Self {
        Self {
            limit,
            running: Mutex::new(0),
            released: Condvar::new(),
        }
    }

    fn acquire(&self, root: &Path, fallback: bool) -> Result<ColdSlot<'_>, DataError> {
        let mut waiting = None;
        let result = loop {
            if let Err(error) = checkpoint() {
                break Err(error);
            }
            let mut running = self.running.lock();
            if *running < self.limit {
                *running += 1;
                break Ok(ColdSlot(self));
            }
            if waiting.is_none() {
                waiting = Some(Instant::now());
                #[cfg(test)]
                super::cold_build_probe::waiting();
            }
            // Unbind and deletion are observed at executor checkpoints, not
            // signalled on this condvar. Don't wait for a build to finish to
            // notice that the root no longer needs the queued work.
            self.released
                .wait_for(&mut running, Duration::from_millis(50));
        };
        let result = result.and_then(|slot| {
            checkpoint()?;
            Ok(slot)
        });
        if let Some(started) = waiting.filter(|_| fallback) {
            crate::slog_info!(
                "call-graph refresh fallback waited for cold build slot: root={} wait_ms={} cancelled={}",
                root.display(),
                started.elapsed().as_millis(),
                result.is_err(),
            );
        }
        result
    }
}

struct ColdSlot<'a>(&'a ColdBuildAdmission);

impl Drop for ColdSlot<'_> {
    fn drop(&mut self) {
        *self.0.running.lock() -= 1;
        self.0.released.notify_all();
    }
}

impl Checkout {
    pub(super) fn build_reserved_as(
        &self,
        measure: bool,
        reservation: BuildReservation,
        cause: BuildCause,
    ) -> Result<BuildReport, DataError> {
        let fallback = matches!(cause, BuildCause::RefreshFallback);
        // A graph reservation keeps readers on the installed publication
        // while we wait. A sibling refresh uses this attempt's slot instead
        // of reserving a second one. Text-only builds never use the slot.
        #[cfg(test)]
        let test_admission = super::cold_build_probe::admission();
        #[cfg(test)]
        let admission = test_admission.as_deref().unwrap_or(&ADMISSION);
        #[cfg(not(test))]
        let admission = &ADMISSION;
        let _slot = self
            .planes
            .callgraph
            .then(|| admission.acquire(&self.root, fallback))
            .transpose()?;
        // A refresh already inside the engine finishes first. The reservation
        // blocks new refreshes, so no decoded engine overlaps the cold scan.
        let result = self.disk_write_attempt(WriteClass::Large, |attempt| {
            if attempt.adopt_installed()? && !self.needs_build() {
                return Ok(BuildReport {
                    superseded: true,
                    ..BuildReport::default()
                });
            }
            self.clear_engine_for_build();
            let _alloc_label =
                crate::alloc_trace::scope(crate::alloc_trace::Label::INDEX_BUILD, Some(&self.root));
            self.build_inner(measure, cause, attempt)
        });
        drop(reservation);
        if fallback {
            request_checkout_allocator_relief(CheckoutReliefSource::RefreshFallback);
        }
        self.note_outcome("build", &result);
        result
    }
}
