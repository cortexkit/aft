//! Comparing the checkout's files with its state, and what the view says
//! while a needed comparison has not succeeded.

use super::*;

/// The [`Failure::stage`] of a checkout that could not be compared with its
/// files.
pub(crate) const COMPARE_STAGE: &str = "compare";

pub(crate) struct Compared {
    pub(crate) files: usize,
    pub(crate) changed: Vec<Vec<u8>>,
}

pub(super) fn scan_error(error: aft_store::scan::ScanError) -> DataError {
    match error {
        aft_store::scan::ScanError::Cancelled => DataError::Cancelled,
        error => DataError::Scan(error.to_string()),
    }
}

/// Whether the checkout's state may lack a change that a comparison with its
/// files would find.
#[derive(Default)]
pub(super) struct Comparison {
    /// The last comparison failed, or a reported change could not be recorded.
    /// No plane is ready until a comparison succeeds.
    pub(super) uncompared: bool,
    /// Set once the comparison failed so often that it is no longer retried
    /// on its own, and kept until one succeeds.
    pub(super) failure: Option<Failure>,
}

impl Live {
    /// The state queries see now, or `None` before the first publication.
    pub(super) fn current(&self) -> Option<&CheckoutState> {
        self.state
            .as_deref()
            .or_else(|| self.published.as_ref().map(|published| &published.state))
    }

    /// The failure to report. An index that may lack changes is the wider
    /// problem, so it goes before a failed build or refresh.
    pub(super) fn reported_failure(&self) -> Option<Failure> {
        self.comparison
            .failure
            .clone()
            .or_else(|| self.failure.clone())
    }
}

#[cfg(test)]
impl DataLayer {
    /// Scans under a rule of its own, like another process with other settings.
    pub(crate) fn checking_opened(mut self, check: aft_store::scan::CheckOpened) -> Self {
        self.policy.check_opened = Some(check);
        self
    }
}

impl Checkout {
    /// Marks a rescan as started: until [`Self::end_rescan`], the call
    /// graph is reported building, so a reader that needs exact answers
    /// waits for what the rescan finds instead of answering without it.
    pub fn begin_rescan(&self) {
        self.write_live().rescanning = true;
    }

    /// Ends what [`Self::begin_rescan`] started.
    pub fn end_rescan(&self) {
        self.write_live().rescanning = false;
    }

    /// Notes that the state may lack changes, so no plane reports ready until
    /// [`Self::note_compared`]. `failure` is given when nothing retries the
    /// comparison any more.
    pub(crate) fn note_uncompared(&self, failure: Option<&DataError>) {
        {
            let mut live = self.write_live();
            live.comparison.uncompared = true;
            if let Some(error) = failure {
                live.comparison.failure = Some(Failure::new(COMPARE_STAGE, error));
                self.touch_memory();
            }
        }
        self.notify_readiness_change();
    }

    /// Notes that a comparison covered every change.
    pub(crate) fn note_compared(&self) {
        let before = std::mem::take(&mut self.write_live().comparison);
        if before.failure.is_some() {
            self.touch_memory();
        }
    }

    /// Compares the checkout's files with its current state and records
    /// every difference as a change: files edited, added or removed while no
    /// watcher reported them, because the root was unbound or the event had
    /// not arrived yet. Like a bind, it reads only files whose stat no longer
    /// proves their recorded content. Returns how many paths it recorded.
    ///
    /// # Errors
    ///
    /// When the checkout cannot be scanned.
    pub fn rescan(&self) -> Result<usize, DataError> {
        self.rescan_under(&self.layer.policy)
            .map(|compared| compared.changed.len())
    }

    /// [`Self::rescan`] on one thread, for a comparison nobody waits for.
    /// Returns the paths that differed.
    pub(crate) fn rescan_on_one_thread(&self) -> Result<Vec<Vec<u8>>, DataError> {
        self.rescan_quietly(None).map(|compared| compared.changed)
    }

    pub(crate) fn rescan_quietly(
        &self,
        cancellation: Option<aft_store::scan::ScanCancellation>,
    ) -> Result<Compared, DataError> {
        self.rescan_under(&ScanPolicy {
            threads: 1,
            cancellation,
            ..self.layer.policy.clone()
        })
    }

    fn rescan_under(&self, policy: &ScanPolicy) -> Result<Compared, DataError> {
        let Some(current) = self.state_now() else {
            return Ok(Compared {
                files: 0,
                changed: Vec::new(),
            });
        };
        note_source_work(&self.root, |work| work.comparisons += 1);
        let scanned =
            scan(&self.root, policy, Some(&current), &ChangeSink::default()).map_err(scan_error)?;
        let changed = changed_members(&current, &scanned.state);
        let mut retry = changed.iter().cloned().collect::<BTreeSet<_>>();
        retry.extend(current.skipped_directories().keys().cloned());
        retry.extend(scanned.state.skipped_directories().keys().cloned());
        // Recording scans each path again under the same rules, so a change
        // recorded meanwhile is taken from the disk once more, not lost.
        // The quiet lane uses the same one-thread and cancellation policy
        // for the second walk. Other rescans keep their normal recording policy.
        let recording = if policy.cancellation.is_some() {
            policy
        } else {
            &self.layer.policy
        };
        self.record_paths_under(&retry.into_iter().collect::<Vec<_>>(), false, recording)?;
        Ok(Compared {
            files: scanned.counters.files,
            changed,
        })
    }

    /// The state queries see now, or `None` before the first publication.
    pub(crate) fn state_now(&self) -> Option<Arc<CheckoutState>> {
        let live = self.live.read().expect("no panics while holding it");
        live.state
            .clone()
            .or_else(|| live.current().cloned().map(Arc::new))
    }

    /// Folders and files that could not be read. Becoming readable changes
    /// no content, so no watcher reports it reliably.
    pub(crate) fn unread_paths(&self) -> BTreeSet<Vec<u8>> {
        // A recording that runs now may be about to add some.
        drop(self.recording.lock().expect("no panics while holding it"));
        let Some(state) = self.state_now() else {
            return BTreeSet::new();
        };
        state
            .skipped_directories()
            .keys()
            .map(Vec::as_slice)
            .chain(
                state
                    .paths()
                    .iter()
                    .filter(|record| record.kind == PathKind::Unreadable)
                    .map(|record| record.path.as_slice()),
            )
            .map(<[u8]>::to_vec)
            .collect()
    }
}
