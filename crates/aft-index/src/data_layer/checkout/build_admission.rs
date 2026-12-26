use std::path::Path;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

use super::whole_builds::BuildAhead;
use super::{
    checkpoint, elapsed_ms, BuildCourse, BuildReport, BuildReservation, Built, Checkout, DataError,
    UpdateStats, WriteClass,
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
                break Ok(ColdSlot {
                    admission: self,
                    waited: waiting.is_some(),
                });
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

struct ColdSlot<'a> {
    admission: &'a ColdBuildAdmission,
    waited: bool,
}

/// How far [`Checkout::build_inner`] got while it held one of the few places
/// for whole builds.
pub(super) enum BuildStep {
    Done(Built),
    /// A running build resolves nearly the same files: wait for it.
    After(BuildAhead),
}

impl Drop for ColdSlot<'_> {
    fn drop(&mut self) {
        *self.admission.running.lock() -= 1;
        self.admission.released.notify_all();
    }
}

impl Checkout {
    /// Replaces this checkout's publication after a refresh gave up on
    /// `paths` paths: from another checkout's publication when one is much
    /// closer, and otherwise by building everything.
    pub(super) fn build_after_refresh(
        &self,
        reservation: BuildReservation,
        paths: usize,
    ) -> Result<UpdateStats, DataError> {
        let started = Instant::now();
        let result = self.build_in_turn(false, BuildCourse::after_refresh(paths));
        drop(reservation);
        request_checkout_allocator_relief(CheckoutReliefSource::RefreshFallback);
        self.note_outcome("build", &result);
        let built = result?;
        Ok(match built.refreshed {
            Some(stats) => UpdateStats {
                published: true,
                ..stats
            },
            None => UpdateStats {
                cold_build: true,
                published: true,
                cold_reused_records: built.report.stored_records,
                total_ms: elapsed_ms(started),
                ..UpdateStats::default()
            },
        })
    }

    /// Runs a reserved build once a build place is free. The ways around
    /// resolving every file come first, in this order: a checkout with
    /// nothing published starts from its closest sibling; after a refresh
    /// gave up, one start from a sibling that is much closer; and a build
    /// waits for a running one of nearly the same files, to start from that.
    /// A sibling is looked for again after each wait, since one may have been
    /// published meanwhile, but only one start from there may give up.
    pub(super) fn build_in_turn(
        &self,
        measure: bool,
        mut course: BuildCourse,
    ) -> Result<Built, DataError> {
        // A graph reservation keeps readers on the installed publication
        // while we wait. Text-only builds never use a place.
        #[cfg(test)]
        let test_admission = super::cold_build_probe::admission();
        #[cfg(test)]
        let admission = test_admission.as_deref().unwrap_or(&ADMISSION);
        #[cfg(not(test))]
        let admission = &ADMISSION;
        let mut look = course.after_refresh;
        loop {
            // Before asking for a place: a start from a sibling is a refresh,
            // which needs none.
            if look {
                if let Some(built) = self.start_from_closer_sibling(&mut course)? {
                    return Ok(built);
                }
            }
            let place = self
                .planes
                .callgraph
                .then(|| admission.acquire(&self.root, course.after_refresh))
                .transpose()?;
            if look && place.as_ref().is_some_and(|place| place.waited) {
                if let Some(built) = self.start_from_closer_sibling(&mut course)? {
                    return Ok(built);
                }
            }
            // A refresh already inside the engine finishes first. The
            // reservation blocks new refreshes, so no decoded engine overlaps
            // the cold scan.
            let step = self.disk_write_attempt(WriteClass::Large, |attempt| {
                if attempt.adopt_installed()? && !self.needs_build() {
                    return Ok(BuildStep::Done(
                        BuildReport {
                            superseded: true,
                            ..BuildReport::default()
                        }
                        .into(),
                    ));
                }
                self.clear_engine_for_build();
                let _alloc_label = crate::alloc_trace::scope(
                    crate::alloc_trace::Label::INDEX_BUILD,
                    Some(&self.root),
                );
                self.build_inner(measure, &mut course, attempt)
            })?;
            drop(place);
            match step {
                BuildStep::Done(built) => return Ok(built),
                BuildStep::After(ahead) => {
                    ahead.wait(self)?;
                    look = true;
                }
            }
        }
    }
}
