use super::*;

/// The timer of a refresh that was refused as busy. It starts the refresh
/// again and again, with growing waits, until this is cleared. So another
/// refusal needs no timer of its own.
#[derive(Default)]
pub(super) struct BusyRetry {
    timer: Option<crate::shared_timer::Timer>,
    #[cfg(test)]
    first_wait: Option<Duration>,
    /// When the timer fired, and when it is due again.
    #[cfg(test)]
    fired: Vec<(Instant, Instant)>,
}

impl BusyRetry {
    pub(super) fn clear(&mut self) {
        self.timer = None;
    }

    fn first_wait(&self) -> Duration {
        #[cfg(test)]
        if let Some(first) = self.first_wait {
            return first;
        }
        BUILD_RETRY
    }
}

impl Work {
    /// Starts a refused refresh again after a wait. The holder of the lock can
    /// be a second copy of this root in the same process, and its end wakes
    /// nothing here. Without this timer the failure stays until a file changes.
    /// A root that only workers use waits for its next query.
    pub(super) fn retry_busy_refresh(self: &Arc<Self>) {
        let mut retry = self.busy_retry.lock();
        // The checkout can close while the refused refresh still runs. It clears
        // the retry after it sets `stopped`, so no timer starts from here on.
        if retry.timer.is_some() || !self.maintains_folds() {
            return;
        }
        let first = retry.first_wait();
        let mut in_a_row = 1;
        let at = Instant::now() + backoff(first, BUILD_RETRY_MAX, in_a_row);
        let weak = Arc::downgrade(self);
        retry.timer = crate::shared_timer::Timer::at(at, move || {
            let work = weak.upgrade().filter(|work| work.busy_retry_is_needed())?;
            in_a_row += 1;
            let now = Instant::now();
            let next = now + backoff(first, BUILD_RETRY_MAX, in_a_row);
            #[cfg(test)]
            work.busy_retry.lock().fired.push((now, next));
            work.start_refresh(Publish::WhenMany, false);
            Some(next)
        })
        .ok();
    }

    /// Clears the timer when a build has covered the changes of the refused
    /// refresh. A refusal after this check sets a new one.
    fn busy_retry_is_needed(&self) -> bool {
        let mut retry = self.busy_retry.lock();
        let needed = self.maintains_folds() && pending(&self.checkout);
        if !needed {
            retry.clear();
        }
        needed
    }
}

#[cfg(test)]
mod tests {
    use super::super::publication_fixture::{wait_until, PublicationFixture};
    use super::*;
    use crate::shared_timer::Timer;

    const LONG: Duration = Duration::from_secs(100);

    /// A checkout with more changes than a refresh applies in place, whose
    /// first refresh was refused because the second value has the build lock.
    /// The third value counts the refreshes up to and with that one.
    fn refused(
        first_wait: Option<Duration>,
        workers_only: bool,
    ) -> (PublicationFixture, impl Sized, usize) {
        let idle = Duration::from_secs(600);
        let fixture = PublicationFixture::new(idle, idle);
        fixture.handle.work.busy_retry.lock().first_wait = first_wait;
        fixture.handle.set_background_refresh(!workers_only);
        let checkout = fixture.handle.checkout();
        let held = checkout.hold_build_lock_for_test();
        fixture.add("many", 1100);
        let refreshes = fixture.refreshes() + 1;
        fixture.handle.request_refresh();
        // The refresh gives up on so many changes and builds, so for a moment
        // the failure it leaves is that of the build.
        wait_until(|| {
            checkout
                .last_failure()
                .is_some_and(|failure| failure.stage == "refresh")
        });
        let refused = checkout.last_failure().unwrap();
        assert!(refused.busy, "{refused:?}");
        assert_eq!(
            refused.error,
            "Another build is writing this repository's index; try again shortly."
        );
        assert!(pending(checkout));
        (fixture, held, refreshes)
    }

    fn timer(work: &Work) -> Option<u64> {
        let retry = work.busy_retry.lock();
        retry.timer.as_ref().map(Timer::registration_for_test)
    }

    /// Two copies of one root can refresh at the same time. One builds, the
    /// other is refused. No later change or query comes to start the refused
    /// one.
    #[test]
    fn a_refresh_refused_as_busy_runs_again_without_a_new_change() {
        let (fixture, held, _) = refused(None, false);
        let checkout = fixture.handle.checkout();
        drop(held);
        wait_until(|| checkout.failure().is_none());
        assert!(!pending(checkout));
        wait_until(|| timer(&fixture.handle.work).is_none());
    }

    #[test]
    fn a_lock_that_stays_taken_gives_one_refresh_for_each_wait() {
        let first = Duration::from_millis(50);
        let (fixture, _held, before) = refused(Some(first), false);
        let work = &fixture.handle.work;
        // The lock is still taken, so each of these was refused.
        wait_until(|| fixture.refreshes() >= before + 2);
        wait_until(|| work.busy_retry.lock().fired.len() >= 4);
        // In this order, no refresh is counted without the firing before it.
        let refreshes = fixture.refreshes() - before;
        let fired = work.busy_retry.lock().fired.clone();
        assert!(refreshes <= fired.len(), "{refreshes}: {fired:?}");
        for (i, (now, next)) in fired.iter().enumerate() {
            assert_eq!(*next - *now, first * (2 << i));
            assert!(i == 0 || *now >= fired[i - 1].1, "{fired:?}");
        }
    }

    #[test]
    fn a_second_refusal_keeps_the_only_timer_and_the_close_ends_it() {
        let (fixture, held, refreshes) = refused(Some(LONG), false);
        let work = Arc::clone(&fixture.handle.work);
        wait_until(|| !work.running());
        let only = timer(&work).unwrap();
        fixture.handle.request_refresh();
        wait_until(|| fixture.refreshes() > refreshes && !work.running());
        assert_eq!(timer(&work), Some(only));

        drop(fixture);
        assert!(!Timer::registered_for_test(only));
        // A refresh that was still running cannot set a timer again.
        work.retry_busy_refresh();
        assert_eq!(timer(&work), None);
        drop(held);
    }

    #[test]
    fn a_refresh_that_succeeds_ends_the_timer() {
        let (fixture, held, _) = refused(Some(LONG), false);
        let work = &fixture.handle.work;
        wait_until(|| !work.running());
        assert!(timer(work).is_some());
        drop(held);
        fixture.handle.request_refresh();
        wait_until(|| timer(work).is_none());
    }

    #[test]
    fn a_build_that_covers_the_changes_ends_the_timer() {
        let (fixture, held, _) = refused(Some(Duration::from_secs(1)), false);
        let work = &fixture.handle.work;
        // No refresh can run from here on, so only the timer can end itself.
        wait_until(|| !work.refreshing.swap(true, Ordering::AcqRel));
        assert!(timer(work).is_some());
        drop(held);
        work.start_build(true);
        wait_until(|| timer(work).is_none());
        assert!(!pending(&work.checkout));
        work.refreshing.store(false, Ordering::Release);
    }

    #[test]
    fn a_root_that_only_workers_use_gets_no_timer() {
        let (fixture, _held, _) = refused(Some(LONG), true);
        let work = &fixture.handle.work;
        wait_until(|| !work.running());
        assert_eq!(timer(work), None);

        fixture.handle.set_background_refresh(true);
        fixture.handle.request_refresh();
        wait_until(|| timer(work).is_some());
        fixture.handle.set_background_refresh(false);
        assert_eq!(timer(work), None);
    }
}
