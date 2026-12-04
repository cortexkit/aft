use super::*;

#[derive(Default)]
pub(super) struct GapRetry {
    request: u64,
    running: bool,
    waiting_for_build: bool,
    done: Option<Box<dyn FnOnce(bool) + Send>>,
    retry: BuildRetry,
}

impl Work {
    pub(super) fn request_gap_scan(self: &Arc<Self>, done: Box<dyn FnOnce(bool) + Send>) {
        {
            let mut gap = self.gap_retry.lock();
            if self.stopped.load(Ordering::Acquire) {
                drop(gap);
                done(true);
                return;
            }
            gap.request += 1;
            gap.done = Some(done);
            gap.retry = BuildRetry::default();
        }
        self.start_gap_scan();
    }

    pub(super) fn complete_stopped_gap(&self) {
        // A checkout that no longer serves views cannot hold up the root's
        // gap scan. Take the callback once, then run it outside the lock.
        let done = std::mem::take(&mut *self.gap_retry.lock()).done;
        if let Some(done) = done {
            done(true);
        }
    }

    fn start_gap_scan(self: &Arc<Self>) {
        let request = {
            let mut gap = self.gap_retry.lock();
            if self.stopped.load(Ordering::Acquire) {
                drop(gap);
                self.complete_stopped_gap();
                return;
            }
            if gap.running
                || gap.waiting_for_build
                || gap.done.is_none()
                || gap.retry.at.is_some_and(|at| Instant::now() < at)
            {
                return;
            }
            gap.running = true;
            gap.request
        };
        // An executor refusal drops the attempt without running it. Let the
        // executor decide again when the retry runs instead of scanning now.
        let attempt = GapAttempt {
            work: Arc::clone(self),
            request,
            outcome: GapOutcome::Failed,
        };
        self.runner
            .run("data-watcher-gap-rescan", Pool::Refresh, move || {
                let mut attempt = attempt;
                let work = &attempt.work;
                if work.stopped.load(Ordering::Acquire) {
                    return;
                }
                // A build that scanned before the watcher armed may still
                // publish stale members. Its reservation wakes the gap scan
                // at release so we compare disk with the finished view.
                if work.defer_gap_scan_for_build() {
                    attempt.outcome = GapOutcome::WaitingForBuild;
                    return;
                }
                match scan_watcher_gap(&work.checkout) {
                    Ok(_) => {
                        attempt.outcome = GapOutcome::Scanned;
                        if let Some(settle) = &work.settle {
                            settle.note_change();
                        }
                        work.catch_up(Publish::WhenMany, false);
                    }
                    Err(error) => crate::slog_warn!(
                        "watcher gap rescan did not cover {}: {error}",
                        work.checkout.root().display()
                    ),
                }
            });
    }

    fn defer_gap_scan_for_build(self: &Arc<Self>) -> bool {
        let mut gap = self.gap_retry.lock();
        let work = Arc::downgrade(self);
        if !self.checkout.defer_while_building(move || {
            if let Some(work) = work.upgrade() {
                work.gap_retry.lock().waiting_for_build = false;
                work.start_gap_scan();
            }
        }) {
            return false;
        }
        gap.running = false;
        gap.waiting_for_build = true;
        true
    }

    fn complete_gap_scan(self: &Arc<Self>, request: u64, scanned: bool) {
        let mut gap = self.gap_retry.lock();
        gap.running = false;
        if self.stopped.load(Ordering::Acquire) {
            drop(gap);
            self.complete_stopped_gap();
            return;
        }
        if gap.request != request {
            drop(gap);
            self.start_gap_scan();
        } else if scanned {
            gap.retry = BuildRetry::default();
            let done = gap.done.take();
            drop(gap);
            if let Some(done) = done {
                done(true);
            }
        } else {
            let retry = &mut gap.retry;
            retry.in_a_row = retry.in_a_row.saturating_add(1);
            let at = Instant::now() + backoff(BUILD_RETRY, BUILD_RETRY_MAX, retry.in_a_row);
            retry.at = Some(at);
            retry.timer = self.checkout_retry_timer(at, move |work| {
                {
                    let mut gap = work.gap_retry.lock();
                    if gap.request != request {
                        return;
                    }
                    gap.retry.timer.take();
                }
                work.start_gap_scan();
            });
        }
    }
}

enum GapOutcome {
    Failed,
    WaitingForBuild,
    Scanned,
}

struct GapAttempt {
    work: Arc<Work>,
    request: u64,
    outcome: GapOutcome,
}

impl Drop for GapAttempt {
    fn drop(&mut self) {
        match self.outcome {
            GapOutcome::Failed => self.work.complete_gap_scan(self.request, false),
            GapOutcome::WaitingForBuild => {}
            GapOutcome::Scanned => self.work.complete_gap_scan(self.request, true),
        }
    }
}

fn scan_watcher_gap(checkout: &Checkout) -> Result<usize, DataError> {
    #[cfg(test)]
    if let Some(injected) = tests::GAP_SCAN_FAILURES.lock().remove(checkout.root()) {
        injected.send(()).unwrap();
        return Err(DataError::Scan("injected scan failure".to_string()));
    }
    checkout.rescan()
}

#[cfg(test)]
mod build_completion_tests {
    use super::super::publication_fixture::{wait_until, PublicationFixture};
    use super::*;

    #[test]
    fn watcher_gap_scan_runs_promptly_after_build_completes() {
        let fixture = PublicationFixture::new(Duration::from_secs(60), Duration::from_secs(60));
        let checkout = fixture.checkout_handle();
        let reservation = checkout.work.checkout.reserve_build().unwrap();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        checkout.rescan_watcher_gap(move |scanned| {
            let _ = done_tx.send(scanned);
        });
        // Let the first attempt meet the reservation before releasing it.
        wait_until(|| !checkout.work.gap_retry.lock().running);
        assert_eq!(
            done_rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        );
        drop(reservation);
        assert_eq!(
            done_rx.recv_timeout(Duration::from_secs(2)),
            Ok(true),
            "releasing the build must wake the scan before the failure backoff"
        );
    }
}
