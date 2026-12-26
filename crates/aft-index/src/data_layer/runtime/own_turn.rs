//! Publishing the own call graph over one of another AFT version, when the
//! time for that has come (see [`Checkout::own_turn_at`]).
//!
//! Nothing else may start a refresh by then: the checkout can be quiet, with
//! nothing changed since the other version published. Until this checkout has
//! published, the files of the generation it still reads stay on disk.

use super::*;

/// How long a publication that was due and didn't happen waits, as while the
/// root is unbound or an edit of a worker's folder waits to be resolved.
const TRY_AGAIN: Duration = BUILD_RETRY_MAX;

impl Work {
    /// Waits for the time to publish, unless it does already, or the store
    /// holds no publication of another version.
    pub(super) fn arm_own_turn(self: &Arc<Self>) {
        let Some(at) = self.checkout.own_turn_at() else {
            return;
        };
        let mut timer = self.own_turn.lock();
        // A stopped checkout clears the timer after setting `stopped`.
        if timer.is_none() && !self.stopped.load(Ordering::Acquire) {
            *timer = self.checkout_retry_timer(at, |work| {
                work.own_turn.lock().take();
                work.take_own_turn();
            });
        }
    }

    pub(super) fn take_own_turn(self: &Arc<Self>) {
        if !self.checkout.own_turn_due() {
            // Published meanwhile, and perhaps given way to again since.
            return self.arm_own_turn();
        }
        // Publishing resolves nothing on a checkout only workers use.
        if self.background_refresh.load(Ordering::Acquire) || !pending(&self.checkout) {
            self.start_refresh(Publish::Always, true);
        }
        let mut timer = self.own_turn.lock();
        if !self.stopped.load(Ordering::Acquire) {
            *timer = self.checkout_retry_timer(Instant::now() + TRY_AGAIN, |work| {
                work.own_turn.lock().take();
                work.take_own_turn();
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::publication_fixture::{wait_until, PublicationFixture};
    use super::*;

    const LONG: Duration = Duration::from_secs(600);

    fn cold_builds(fixture: &PublicationFixture) -> usize {
        crate::data_layer::checkout::source_work_for_test(fixture.root()).cold_builds
    }

    fn assert_serves(fixture: &PublicationFixture, file: &str) {
        fixture.refresh();
        let view = fixture.handle.view().unwrap();
        assert!(view.callgraph_has_file(file), "{file} is missing");
    }

    #[test]
    fn a_head_publishes_over_the_older_version_once_when_its_time_comes() {
        let fixture = PublicationFixture::new(Duration::from_millis(1), Duration::from_millis(100));
        let (work, checkout) = (&fixture.handle.work, fixture.handle.checkout());
        let built = cold_builds(&fixture);
        for round in ["first", "second"] {
            checkout.publish_as_older_version_for_test();
            fixture.add(round, 1);
            assert_serves(&fixture, &format!("src/{round}0.rs"));
        }
        wait_until(|| checkout.own_turn_at().is_some());
        fixture.wait_for_work();
        assert!(work.own_turn.lock().is_some(), "nothing publishes later");
        assert!(!checkout.publishes_current_graph_for_test());

        checkout.end_giving_way_for_test();
        work.take_own_turn();
        wait_until(|| checkout.publishes_current_graph_for_test());
        fixture.wait_for_work();
        assert_eq!(checkout.changed_paths(), 0);
        assert_eq!(cold_builds(&fixture), built, "the graph was built again");

        // It gives way again to the next one.
        checkout.publish_as_older_version_for_test();
        fixture.add("third", 1);
        wait_until(|| checkout.own_turn_at().is_some());
        assert_serves(&fixture, "src/third0.rs");
        assert!(!checkout.publishes_current_graph_for_test());
    }

    #[test]
    fn a_workers_checkout_publishes_in_its_turn_only_what_is_resolved() {
        let fixture = PublicationFixture::new(LONG, LONG);
        fixture.handle.set_background_refresh(false);
        let (work, checkout) = (&fixture.handle.work, fixture.handle.checkout());
        checkout.publish_as_older_version_for_test();
        fixture.add("resolved", 1);
        fixture.refresh();
        fixture.handle.publish_resolved();
        wait_until(|| checkout.own_turn_at().is_some());
        fixture.wait_for_work();

        fixture.add("waiting", 1);
        checkout.end_giving_way_for_test();
        let refreshes = fixture.refreshes();
        work.take_own_turn();
        fixture.wait_for_work();
        assert_eq!(fixture.refreshes(), refreshes, "resolved an edit unasked");
        assert!(work.own_turn.lock().is_some(), "it is not tried again");

        assert_serves(&fixture, "src/waiting0.rs");
        work.take_own_turn();
        wait_until(|| checkout.publishes_current_graph_for_test());
    }

    #[test]
    fn a_dropped_checkout_leaves_no_timer_for_its_turn() {
        let fixture = PublicationFixture::new(LONG, LONG);
        let work = Arc::clone(&fixture.handle.work);
        work.checkout.publish_as_older_version_for_test();
        work.checkout.meet_newest_for_test();
        work.arm_own_turn();
        assert!(work.own_turn.lock().is_some());
        drop(fixture);
        assert!(work.own_turn.lock().is_none());
        work.arm_own_turn();
        assert!(work.own_turn.lock().is_none());
    }

    #[test]
    fn a_build_takes_its_turn_by_the_calls_that_wait_for_its_checkout() {
        let fixture = PublicationFixture::new(LONG, LONG);
        let runner = &fixture.handle.work.runner;
        let turn = runner.turn(BUILD_REQUEST, Pool::Build);
        let waiters = &fixture.handle.checkout().resolver_waiters;
        assert!(matches!(turn, Turn::Build { waiters: counted } if Arc::ptr_eq(&counted, waiters)));
    }
}
