//! Reading the published checkout and the status of its index planes.

use super::{Checkout, CheckoutStatus, CheckoutView, DataError, Live, PlaneStatus, SliceSource};
use std::sync::Arc;

impl CheckoutView {
    /// The records the graph was last resolved against. Unlike current_state,
    /// they do not include edits the graph still has to resolve.
    #[doc(hidden)]
    pub fn callgraph_state(&self) -> &aft_store::checkout::CheckoutState {
        self.refreshed
            .as_deref()
            .map_or(&self.published.state, |refreshed| &refreshed.state)
    }
}

impl Checkout {
    /// Optional per-content inspect facts owned by this checkout's family.
    pub fn inspect_facts(&self) -> aft_store::family::InspectFacts {
        self.family.inspect_facts()
    }

    /// Whether a first build has a sibling publication to try seeding from.
    pub(crate) fn has_sibling_seed_candidate(&self) -> bool {
        self.planes.text
            && self.planes.callgraph
            && self.family.has_sibling_publication(self.checkout)
    }

    pub fn readiness_generation(&self) -> u64 {
        *self
            .readiness
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Keep a build at normal priority while a call waits for its publication.
    #[doc(hidden)]
    pub fn demand_index_build(&self) -> impl Drop + '_ {
        self.resolver_waiters.enter()
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn index_build_demanded_for_test(&self) -> bool {
        self.resolver_waiters.any()
    }

    /// Capture the generation before checking readiness, then wait with no
    /// checkout or writer lock held. A publication between the check and this
    /// wait changes the generation, so its wake cannot be lost.
    pub fn wait_for_readiness_change(&self, generation: &mut u64, wait: std::time::Duration) {
        let guard = self
            .readiness
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (guard, _) = self
            .readiness
            .1
            .wait_timeout_while(guard, wait, |current| *current == *generation)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *generation = *guard;
    }

    pub(crate) fn notify_readiness_change(&self) {
        let mut generation = self
            .readiness
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *generation = generation.wrapping_add(1);
        self.readiness.1.notify_all();
    }

    /// The checkout's data as queries see it now: the last publication with
    /// the changes made since laid over it. `None` until the first build
    /// publishes.
    #[must_use]
    pub fn view(&self) -> Option<CheckoutView> {
        let view = {
            let live = self.live.read().expect("no panics while holding it");
            self.view_from_live(&live)?
        };
        self.note_used();
        Some(view)
    }

    /// An already-published call graph for callers that can do without it.
    /// Never wait for a live-state writer or start index work.
    pub fn try_ready_callgraph_view(&self) -> Option<CheckoutView> {
        let live = self.live.try_read().ok()?;
        if live.building || live.reported_failure().is_some() {
            return None;
        }
        self.view_from_live(&live)
            .filter(|view| view.status().callgraph == PlaneStatus::Ready)
    }

    fn view_from_live(&self, live: &Live) -> Option<CheckoutView> {
        let published = Arc::clone(live.published.as_ref()?);
        let graph: Arc<dyn SliceSource + Send + Sync> = match &live.graph {
            Some(graph) => graph.clone(),
            None => published.graph.clone(),
        };
        Some(CheckoutView {
            memory_epoch: Arc::clone(&self.memory_epoch),
            published,
            planes: self.planes,
            text: Arc::clone(&live.text),
            text_members: Arc::clone(&live.text_members),
            callgraph_pending: Arc::clone(&live.callgraph_pending),
            rescanning: live.rescanning,
            uncompared: live.comparison.uncompared,
            graph,
            refreshed: live.refreshed.clone(),
            sequence: live.sequence,
            unparsed: Arc::clone(&live.unparsed),
            current: live.state.clone(),
        })
    }

    /// Commit work for a pinned meaning view only while its publication and
    /// live checkout state still match. A parser can record a failure in that
    /// state without changing any file contents or advancing the text sequence.
    pub(crate) fn with_current_meaning_view<T>(
        &self,
        view: &CheckoutView,
        commit: impl FnOnce() -> T,
    ) -> Option<T> {
        let live = self.live.read().expect("no panics while holding it");
        let same_overlay = match (&live.state, &view.current) {
            (None, None) => true,
            (Some(current), Some(pinned)) => Arc::ptr_eq(current, pinned),
            _ => false,
        };
        (Arc::ptr_eq(live.published.as_ref()?, &view.published)
            && live.sequence == view.sequence
            && same_overlay)
            .then(commit)
    }

    /// How each plane stands, for status and for replies that disclose
    /// what they could not cover.
    #[must_use]
    pub fn status(&self) -> CheckoutStatus {
        self.status_view().0
    }

    /// Read readiness and the corresponding query view under one lock.
    #[doc(hidden)]
    pub fn status_view(&self) -> (CheckoutStatus, Option<CheckoutView>) {
        let live = self.live.read().expect("no panics while holding it");
        let view = self.view_from_live(&live);
        let status = self.status_from_view(
            view.as_ref(),
            live.building,
            self.effective_failure(live.reported_failure()).is_some(),
        );
        (status, view)
    }

    /// Read status and its view together, without waiting for index publication.
    pub(crate) fn try_status_view(
        &self,
    ) -> (CheckoutStatus, Option<CheckoutView>, Option<Failure>) {
        let Ok(live) = self.live.try_read() else {
            return (self.status_from_view(None, true, false), None, None);
        };
        let view = self.view_from_live(&live);
        let failure = self.effective_failure(live.reported_failure());
        let status = self.status_from_view(view.as_ref(), live.building, failure.is_some());
        (status, view, failure)
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn with_live_write_lock_for_test(&self, run: impl FnOnce()) {
        let _owner = self.write_live();
        run();
    }

    fn status_from_view(
        &self,
        view: Option<&CheckoutView>,
        building: bool,
        failed: bool,
    ) -> CheckoutStatus {
        if let Some(view) = view {
            return CheckoutStatus {
                building,
                failed,
                callgraph_waits: !building && !failed && self.graph_waits_for_reader(view),
                ..view.status()
            };
        }
        let plane = |on: bool| {
            if building && on {
                PlaneStatus::Building {
                    done: 0,
                    total: None,
                }
            } else {
                PlaneStatus::Off
            }
        };
        CheckoutStatus {
            text: plane(self.planes.text),
            callgraph: plane(self.planes.callgraph),
            callgraph_published: false,
            records_published: false,
            callgraph_waits: false,
            planes: self.planes,
            callgraph_pending: 0,
            building,
            unparsed: 0,
            uncompared: false,
            failed,
        }
    }

    /// Why the last build or call-graph refresh failed, until one succeeds.
    #[must_use]
    pub fn failure(&self) -> Option<String> {
        self.last_failure().map(|failure| failure.error)
    }

    /// The last failed build or call-graph refresh, until one succeeds.
    #[must_use]
    pub fn last_failure(&self) -> Option<Failure> {
        let local = self
            .live
            .read()
            .expect("no panics while holding it")
            .reported_failure();
        self.effective_failure(local)
    }

    pub(crate) fn try_last_failure(&self) -> Option<Failure> {
        self.effective_failure(self.live.try_read().ok()?.reported_failure())
    }
}

/// Why the last build or call-graph refresh of a checkout failed, kept until
/// a later one succeeds, so status and health can say why a plane is not
/// ready.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    /// `build`, `refresh` or `compare`.
    pub stage: &'static str,
    pub error: String,
    /// The family-store file a newer build wrote, when that made it fail;
    /// `error` is then its refusal message.
    pub refusal: Option<aft_store::family::NewerFormat>,
    /// Another process held the family store's writer past the wait; the
    /// next attempt may succeed without any change.
    pub busy: bool,
    /// `error` names no file of the checkout: another process held the
    /// store, the store's disk is below AFT's free-disk floor, the repository
    /// could not be identified, or a newer build wrote a store file.
    pub names_no_member: bool,
    /// When it failed, in milliseconds since the Unix epoch.
    pub at_ms: u64,
}

impl Failure {
    pub(super) fn new(stage: &'static str, error: &DataError) -> Self {
        Self {
            stage,
            error: error.to_string(),
            refusal: error.refusal().cloned(),
            busy: matches!(error, DataError::Busy(_)),
            names_no_member: error.names_no_member(),
            at_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| {
                    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
                }),
        }
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.error)
    }
}

impl DataError {
    /// Whether the error's message names no file of the checkout: another
    /// process held the store, disk-full backoff is active, the repository
    /// could not be identified, or a newer build wrote
    /// a store file.
    pub(super) fn names_no_member(&self) -> bool {
        matches!(
            self,
            Self::Busy(_)
                | Self::DiskFull
                | Self::DiskFullWaiting
                | Self::Identity(_)
                | Self::NewerFormat(_)
        )
    }
}
