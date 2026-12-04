use super::*;

#[derive(Default)]
pub(super) struct GapRetry {
    request: u64,
    running: bool,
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
            scanned: false,
        };
        self.runner
            .run("data-watcher-gap-rescan", Pool::Refresh, move || {
                let mut attempt = attempt;
                let work = &attempt.work;
                // A build that started before the watcher armed may still
                // publish stale members. Compare disk with its finished view
                // rather than acknowledging the gap against an older one.
                if work.stopped.load(Ordering::Acquire) || work.checkout.is_building() {
                    return;
                }
                match scan_watcher_gap(&work.checkout) {
                    Ok(_) => {
                        attempt.scanned = true;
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

struct GapAttempt {
    work: Arc<Work>,
    request: u64,
    scanned: bool,
}

impl Drop for GapAttempt {
    fn drop(&mut self) {
        self.work.complete_gap_scan(self.request, self.scanned);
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
