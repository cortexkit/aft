//! Publishing what a query already resolved, on a checkout only workers use.
//!
//! Such a checkout resolves edits only when a query asks (see
//! `Work::background_refresh`), so the timers that publish a head's edits
//! are off for it. What its queries resolve still has to be published: until
//! then the checkout holds every file resolved again in memory, over a
//! hundred kilobytes each, for as long as it is bound, and once its engine is
//! let go nothing can publish them any more. Publishing resolves nothing. It
//! never runs while an edit waits to be resolved; the query that resolves
//! that edit arms the timer again.

use super::*;

impl Work {
    /// Publishes what the last refresh resolved once the checkout has gone
    /// without a recorded change for as long as a head's would: the settle
    /// window when `many` files wait, the quiet period otherwise.
    pub(super) fn arm_resolved_publication(self: &Arc<Self>, many: bool) {
        let (Some(settle), Some(quiet)) = (&self.settle, self.quiet_period) else {
            return;
        };
        let wait = if many { settle.quiet } else { quiet };
        self.publish_resolved_at((settle.last_change() + wait).max(Instant::now()));
    }

    fn publish_resolved_at(self: &Arc<Self>, at: Instant) {
        let mut slot = self.resolved_publication.lock();
        // A stopped checkout clears the slot after setting `stopped`.
        if self.stopped.load(Ordering::Acquire) {
            return;
        }
        slot.at = Some(at);
        slot.timer = self.checkout_retry_timer(at, |work| {
            // A head that joined meanwhile has its own timers.
            if work.background_refresh.load(Ordering::Acquire) {
                return;
            }
            // The refresh that armed this can still be finishing.
            if !work.publish_resolved() {
                let settle = work
                    .settle
                    .as_ref()
                    .map_or(PUBLISH_SETTLE, |timer| timer.quiet);
                work.publish_resolved_at(Instant::now() + settle);
            }
        });
    }

    /// Tries a failed publication again after a wait that doubles with each
    /// failure in a row, as a failed build does. On a full disk the attempt
    /// only looks at the free space until the store's own pause ends (see
    /// `publication_retry_ready`). Does nothing on a checkout that a session
    /// other than a worker's uses: its settle timer tries again.
    pub(super) fn retry_resolved_publication(self: &Arc<Self>) {
        if self.background_refresh.load(Ordering::Acquire) {
            return;
        }
        let Some(settle) = &self.settle else { return };
        let wait = {
            let mut retry = self.resolved_publication.lock();
            retry.in_a_row = retry.in_a_row.saturating_add(1);
            // Sooner than the settle window, a full disk is not looked at.
            backoff(BUILD_RETRY, BUILD_RETRY_MAX, retry.in_a_row).max(settle.quiet)
        };
        self.publish_resolved_at(Instant::now() + wait);
    }

    /// Publishes the resolved changes now, unless an edit still waits to be
    /// resolved. Takes the refresh's place in the pool, so the two never run
    /// together, and gives a query that asked for a refresh meanwhile the
    /// refresh it asked for. False when a refresh or publication is running.
    pub(super) fn publish_resolved(self: &Arc<Self>) -> bool {
        if self.stopped.load(Ordering::Acquire)
            || self.checkout.changed_paths() == 0
            || pending(&self.checkout)
            || self.checkout.is_building()
        {
            return true;
        }
        if self.refreshing.swap(true, Ordering::AcqRel) {
            return false;
        }
        let flag = EndOnDrop::new(&self.refreshing, &self.checkout);
        let work = Arc::clone(self);
        self.runner
            .run_deferred("data-layer-publish-resolved", Pool::Refresh, move || {
                if !work.stopped.load(Ordering::Acquire)
                    && !work.maybe_publish(Publish::Always, false)
                {
                    work.retry_resolved_publication();
                }
                drop(flag);
                if work.refresh_requested.load(Ordering::Acquire) {
                    work.start_refresh(Publish::WhenMany, true);
                }
            });
        true
    }
}

impl DataCheckout {
    /// Publishes what queries resolved since the last publication, now: the
    /// root's last route closed, and it may be a long time before another
    /// opens. The next bind then reads it from the store instead of this
    /// process holding it.
    #[doc(hidden)]
    pub fn publish_resolved(&self) {
        self.work.publish_resolved();
    }

    /// A refresh or publication is queued or running. A query can answer
    /// before its refresh has finished.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn refreshing_for_test(&self) -> bool {
        self.work.refreshing.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use super::publication_fixture::{wait_until, PublicationFixture};
    use super::*;

    const LONG: Duration = Duration::from_secs(600);

    fn worker_checkout(settle: Duration, quiet: Duration) -> PublicationFixture {
        let fixture = PublicationFixture::new(settle, quiet);
        fixture.handle.set_background_refresh(false);
        fixture
    }

    fn callers_ready(fixture: &PublicationFixture) {
        assert!(matches!(
            fixture.handle.fresh_view(Duration::from_secs(60)),
            Fresh::Ready(_)
        ));
        fixture.wait_for_work();
    }

    #[test]
    fn worker_checkout_publishes_many_resolved_files_after_the_settle_window() {
        let fixture = worker_checkout(Duration::from_millis(100), LONG);
        fixture.add("resolved", PUBLISH_AT);
        fixture.refresh();
        let engines = fixture.handle.checkout().engine_starts();
        let refreshes = fixture.refreshes();
        wait_until(|| fixture.handle.checkout().changed_paths() == 0);
        fixture.wait_for_work();
        assert_eq!(fixture.handle.checkout().refreshed_files(), 0);
        assert_eq!(fixture.refreshes(), refreshes, "publishing ran a refresh");

        // The engine moved onto the publication, so the next query goes on
        // from it, and an edit still waits for that query.
        fixture.add("later", 1);
        std::thread::sleep(Duration::from_millis(300));
        assert!(fixture.pending());
        callers_ready(&fixture);
        assert_eq!(fixture.handle.checkout().engine_starts(), engines);
    }

    #[test]
    fn worker_checkout_publishes_few_resolved_files_after_the_quiet_period() {
        let fixture = worker_checkout(Duration::from_millis(1), Duration::from_millis(200));
        fixture.add("resolved", 1);
        fixture.refresh();
        wait_until(|| fixture.handle.checkout().changed_paths() == 0);
        assert_eq!(fixture.publications(), 1);
    }

    #[test]
    fn worker_checkout_never_publishes_while_an_edit_waits() {
        // The timer is moved up only once the edit waits: a short settle window
        // could end before that on a slow machine.
        let fixture = worker_checkout(LONG, LONG);
        fixture.add("resolved", PUBLISH_AT);
        fixture.refresh();
        fixture.add("waiting", 1);
        fixture.handle.work.publish_resolved_at(Instant::now());
        std::thread::sleep(Duration::from_millis(600));
        fixture.handle.publish_resolved();
        fixture.wait_for_work();
        assert_eq!(fixture.publications(), 0);
        assert!(fixture.pending(), "publishing resolved an edit unasked");
        // Once a query has resolved the edit, everything can be published.
        callers_ready(&fixture);
        fixture.handle.publish_resolved();
        wait_until(|| fixture.handle.checkout().changed_paths() == 0);
    }

    #[test]
    fn closing_the_last_route_publishes_resolved_changes_at_once() {
        let fixture = worker_checkout(LONG, LONG);
        fixture.add("resolved", 3);
        fixture.refresh();
        assert!(fixture.handle.checkout().refreshed_files() >= 3);
        let engines = fixture.handle.checkout().engine_starts();
        fixture.handle.publish_resolved();
        wait_until(|| fixture.handle.checkout().changed_paths() == 0);
        fixture.wait_for_work();
        assert_eq!(fixture.handle.checkout().refreshed_files(), 0);
        callers_ready(&fixture);
        assert_eq!(fixture.handle.checkout().engine_starts(), engines);
    }

    #[test]
    fn a_dropped_checkout_leaves_no_publication_timer() {
        let fixture = worker_checkout(LONG, LONG);
        fixture.add("resolved", 1);
        fixture.refresh();
        let work = Arc::clone(&fixture.handle.work);
        let armed = || work.resolved_publication.lock().timer.is_some();
        assert!(armed());
        drop(fixture);
        assert!(!armed());
        work.arm_resolved_publication(true);
        work.retry_resolved_publication();
        assert!(!armed());
    }

    #[test]
    fn worker_checkout_retries_a_publication_the_full_disk_refused() {
        let fixture = worker_checkout(Duration::ZERO, LONG);
        let work = &fixture.handle.work;
        fixture.add("resolved", 1);
        fixture.refresh();
        let refreshes = fixture.refreshes();
        let space = crate::disk_full::free_bytes_for_test(fixture.storage(), Some(100));
        let full = crate::disk_full::fail_write_for_test(fixture.storage(), "publish");
        fixture.handle.publish_resolved();
        fixture.wait_for_work();
        drop(full);
        assert_eq!(fixture.publications(), 1);
        assert!(work.checkout.refreshed_files() > 0);
        let next_try = || work.resolved_publication.lock().at.unwrap();
        assert!(
            next_try() <= Instant::now() + BUILD_RETRY,
            "the failed publication is not tried again"
        );

        // Bring each retry forward instead of waiting for it. Without more
        // free space it writes nothing, and the next one waits longer.
        work.publish_resolved_at(Instant::now());
        wait_until(|| work.resolved_publication.lock().in_a_row == 2);
        fixture.wait_for_work();
        assert!(next_try() > Instant::now() + BUILD_RETRY);
        assert_eq!(fixture.publications(), 1, "wrote to a full disk again");
        assert_eq!(fixture.refreshes(), refreshes, "a retry ran a refresh");

        space.set(Some(100 + (1 << 30)));
        work.publish_resolved_at(Instant::now());
        wait_until(|| work.checkout.changed_paths() == 0);
        fixture.wait_for_work();
        assert_eq!(fixture.publications(), 2);
        assert_eq!(work.checkout.refreshed_files(), 0);
        assert_eq!(fixture.refreshes(), refreshes, "a retry ran a refresh");
        assert_eq!(work.resolved_publication.lock().in_a_row, 0);
    }

    /// The refresh a query runs publishes too once a publication has failed,
    /// and that attempt can be refused as well.
    #[test]
    fn a_publication_refused_after_a_query_is_retried_on_a_worker_checkout() {
        let fixture = worker_checkout(Duration::ZERO, LONG);
        let work = &fixture.handle.work;
        fixture.add("resolved", 1);
        fixture.refresh();
        let _space = crate::disk_full::free_bytes_for_test(fixture.storage(), Some(100));
        let _full = crate::disk_full::fail_write_for_test(fixture.storage(), "publish");
        fixture.handle.publish_resolved();
        fixture.wait_for_work();
        work.resolved_publication.lock().timer.take();

        fixture.add("later", 1);
        callers_ready(&fixture);
        assert!(!fixture.pending());
        assert!(work.checkout.changed_paths() > 0);
        assert!(
            work.resolved_publication.lock().timer.is_some(),
            "the refused publication is not tried again"
        );
    }
}
