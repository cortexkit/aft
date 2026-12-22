//! Cancellation of a shared Tier-2 flight.
//!
//! Several `aft_inspect` calls join one flight per category. The flight must
//! not stop because one of them was withdrawn: it stops when every joined
//! caller has been cancelled (each caller's token also reports an abandoned
//! or deleted root), and a stop for cancellation is not a builder failure.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crossbeam_channel::{bounded, Sender};

use super::{
    builder_failure_terminal, callgraph_unavailable_payload, scope_files, CallgraphSnapshot,
    InFlightRegistration, InspectManager, Waiter, WaiterTx,
};
use crate::executor::JobCancellation;
use crate::inspect::inventory::{self, InspectInventory};
use crate::inspect::job::{
    InspectCategory, InspectJob, InspectSnapshot, JobKey, JobOutcome, JobScope,
};

type CancelCheck = Arc<dyn Fn() -> bool + Send + Sync>;
type FlightMap = HashMap<JobKey, InFlightRegistration>;
type FlightMapGuard<'a> = MutexGuard<'a, FlightMap>;

const MAP_LOCK_POISONED: &str = "inspect in-flight map lock poisoned";

/// How often a caller waiting for a scan of another census looks for its result.
const OTHER_CENSUS_POLL: Duration = Duration::from_millis(20);

pub(super) struct DeferredReuseWaiter {
    waiter: Waiter,
    handoff: Sender<Handoff>,
}

enum Handoff {
    Start,
    Join,
    Cancelled,
}

fn registration_now() -> Instant {
    #[cfg(test)]
    if let Some(now) = super::shared_flight_cancellation_tests::registration_clock() {
        return now;
    }
    Instant::now()
}

thread_local! {
    /// Set on the thread running a shared flight: true once every joined
    /// caller has been cancelled.
    static FLIGHT_CALLERS_CANCELLED: RefCell<Option<CancelCheck>> = const { RefCell::new(None) };
}

impl Waiter {
    /// A waiter for the calling thread, carrying that caller's cancellation.
    pub(super) fn new(tx: super::WaiterTx) -> Self {
        Self {
            tx,
            cancellation: crate::executor::current_job_cancellation(),
            census: inventory::inherited().filter(|inventory| inventory.has_census()),
        }
    }

    /// Whether a flight comparing files with `census` can answer this caller. A
    /// file edited after that census was taken looks unchanged to the flight,
    /// and the caller's own closing census would not notice the edit either.
    fn accepts(&self, census: Option<&InspectInventory>) -> bool {
        census.is_none_or(|census| {
            self.census
                .as_ref()
                .is_some_and(|own| own.same_census(census))
        })
    }
}

impl InFlightRegistration {
    fn joinable_by(&self, waiter: &Waiter) -> bool {
        !self.cancelling && waiter.accepts(self.census.as_deref())
    }
}

impl InspectManager {
    fn lock_flights_for_registration(&self) -> Result<FlightMapGuard<'_>, String> {
        let in_flight = self
            .in_flight
            .lock()
            .map_err(|_| MAP_LOCK_POISONED.to_string())?;
        #[cfg(test)]
        super::shared_flight_cancellation_tests::notify_registration_attempt();
        Ok(in_flight)
    }

    /// Once every waiter is cancelled, a late caller must wait for publication
    /// rather than join a worker that is already stopping. So must a caller
    /// whose census found other file states than the worker's.
    fn lock_joinable_flight_until(
        &self,
        key: &JobKey,
        waiter: &Waiter,
        deadline: Instant,
    ) -> Result<Option<FlightMapGuard<'_>>, String> {
        let must_wait = |in_flight: &FlightMap| {
            in_flight
                .get(key)
                .is_some_and(|flight| !flight.joinable_by(waiter))
        };
        let mut in_flight = self.lock_flights_for_registration()?;
        while must_wait(&in_flight) {
            let remaining = deadline.saturating_duration_since(registration_now());
            if remaining.is_zero() {
                return Ok(None);
            }
            let other_census = in_flight.get(key).is_some_and(|flight| !flight.cancelling);
            let wait = if other_census {
                remaining.min(OTHER_CENSUS_POLL)
            } else {
                remaining
            };
            let (guard, waited) = self
                .in_flight_changed
                .wait_timeout(in_flight, wait)
                .map_err(|_| MAP_LOCK_POISONED.to_string())?;
            if other_census {
                // The request that started this scan may have given up, which
                // leaves nobody else to pass on its result and end the flight.
                drop(guard);
                self.drain_completions();
                in_flight = self
                    .in_flight
                    .lock()
                    .map_err(|_| MAP_LOCK_POISONED.to_string())?;
                continue;
            }
            if waited.timed_out() {
                return Ok(None);
            }
            in_flight = guard;
            #[cfg(test)]
            {
                if !must_wait(&in_flight) {
                    if let Some(pause) =
                        super::shared_flight_cancellation_tests::take_registration_wake()
                    {
                        // Give a competitor the lock before the notified caller can
                        // inspect the registration, as in a delayed reacquisition.
                        drop(in_flight);
                        pause();
                        in_flight = self
                            .in_flight
                            .lock()
                            .map_err(|_| MAP_LOCK_POISONED.to_string())?;
                    }
                }
            }
            // A notification can beat the timer while reacquiring the lock does not.
            if registration_now() >= deadline {
                return Ok(None);
            }
        }
        Ok(Some(in_flight))
    }

    pub(super) fn register_tier2_reuse_waiter(
        &self,
        key: &JobKey,
        waiter_tx: WaiterTx,
    ) -> Result<bool, String> {
        let mut in_flight = self.lock_flights_for_registration()?;
        let waiter = Waiter::new(waiter_tx);
        if let Some(registration) = in_flight.get_mut(key) {
            if registration.joinable_by(&waiter) {
                registration.waiters.push(waiter);
                return Ok(false);
            }
            let (handoff, ready) = bounded(1);
            registration
                .deferred_reuse_waiters
                .push(DeferredReuseWaiter { waiter, handoff });
            drop(in_flight);
            let admission = ready
                .recv()
                .map_err(|_| "inspect Tier-2 handoff disconnected".to_string())?;
            #[cfg(test)]
            if let Some(pause) = super::shared_flight_cancellation_tests::take_registration_wake() {
                pause();
            }
            return match admission {
                Handoff::Start => {
                    self.record_flight_start(key);
                    Ok(true)
                }
                Handoff::Join => Ok(false),
                Handoff::Cancelled => Err(
                    "inspect Tier-2 request was cancelled while waiting for the next flight"
                        .to_string(),
                ),
            };
        }

        in_flight.insert(key.clone(), InFlightRegistration::new(vec![waiter]));
        drop(in_flight);
        self.record_flight_start(key);
        Ok(true)
    }

    /// Returns false if a cancelling flight does not publish by the deadline.
    pub(super) fn enqueue_with_waiter(
        &self,
        snapshot: InspectSnapshot,
        caller_scope: JobScope,
        key: JobKey,
        waiter_tx: WaiterTx,
        callgraph_snapshot: Option<Arc<CallgraphSnapshot>>,
        deadline: Instant,
    ) -> Result<bool, String> {
        let waiter = Waiter::new(waiter_tx);
        let census = waiter.census.clone();
        let Some(mut in_flight) = self.lock_joinable_flight_until(&key, &waiter, deadline)? else {
            return Ok(false);
        };
        if let Some(registration) = in_flight.get_mut(&key) {
            registration.waiters.push(waiter);
            return Ok(true);
        }

        in_flight.insert(key.clone(), InFlightRegistration::new(vec![waiter]));
        drop(in_flight);
        self.record_flight_start(&key);

        if let Err(message) = self.enqueue_new_job(
            snapshot,
            key.category,
            caller_scope,
            key.clone(),
            callgraph_snapshot,
            Some(deadline),
            census,
        ) {
            let outcome = JobOutcome::Failed { message };
            if let Some(waiters) = self.take_waiters(&key, None) {
                Self::deliver_waiters(waiters, outcome);
            }
            self.clear_builder_state(&key);
        }
        Ok(true)
    }

    pub(super) fn enqueue_new_job(
        &self,
        snapshot: InspectSnapshot,
        category: InspectCategory,
        caller_scope: JobScope,
        key: JobKey,
        callgraph_snapshot: Option<Arc<CallgraphSnapshot>>,
        deadline: Option<Instant>,
        census: Option<Arc<InspectInventory>>,
    ) -> Result<(), String> {
        let job =
            self.prepare_dispatch_job(snapshot, category, caller_scope, key, callgraph_snapshot);
        self.dispatcher.submit_with_deadline(job, deadline, census);
        Ok(())
    }

    pub(super) fn prepare_dispatch_job(
        &self,
        snapshot: InspectSnapshot,
        category: InspectCategory,
        caller_scope: JobScope,
        key: JobKey,
        callgraph_snapshot: Option<Arc<CallgraphSnapshot>>,
    ) -> InspectJob {
        let scan_scope = if category.is_tier2() {
            JobScope::for_project(snapshot.project_root.clone())
        } else {
            caller_scope
        };
        let scope_files = scope_files(&snapshot.project_root, &scan_scope);
        InspectJob {
            job_id: self.next_job_id.fetch_add(1, Ordering::Relaxed),
            key,
            category,
            scope_files,
            project_root: snapshot.project_root,
            inspect_dir: snapshot.inspect_dir,
            config: snapshot.config,
            symbol_cache: snapshot.symbol_cache,
            inspect_writer: snapshot.inspect_writer,
            callgraph_writer: snapshot.callgraph_writer,
            callgraph_snapshot,
        }
    }

    pub(super) fn take_waiters_after(
        &self,
        key: &JobKey,
        identity: Option<&Arc<()>>,
        keep_background_rerun: bool,
        publish: impl FnOnce(),
    ) -> Option<Vec<Waiter>> {
        let mut in_flight = self
            .in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let registration = in_flight.get(key)?;
        // A worker exiting after publication must not consume its replacement.
        if identity.is_some_and(|identity| !Arc::ptr_eq(&registration.identity, identity)) {
            return None;
        }
        // Idle must imply that the terminal state (including the retry pause)
        // is visible. Otherwise an automatic refresh can rerun a failed build
        // between flight removal and publication of its failure.
        publish();
        let registration = in_flight.remove(key).expect("flight still registered");
        let mut next_waiters = Vec::new();
        let mut replies = Vec::new();
        let mut still_deferred = Vec::new();
        for DeferredReuseWaiter { waiter, handoff } in registration.deferred_reuse_waiters {
            // Do not probe the root or signal cancellation while holding the map lock.
            let admission = if waiter
                .cancellation
                .as_ref()
                .is_some_and(JobCancellation::cancel_already_requested)
            {
                Handoff::Cancelled
            } else if next_waiters
                .first()
                .is_some_and(|starter: &Waiter| !waiter.accepts(starter.census.as_deref()))
            {
                still_deferred.push(DeferredReuseWaiter { waiter, handoff });
                continue;
            } else {
                let admission = if next_waiters.is_empty() {
                    Handoff::Start
                } else {
                    Handoff::Join
                };
                next_waiters.push(waiter);
                admission
            };
            replies.push((handoff, admission));
        }
        let mut rerun = registration
            .background_rerun
            .filter(|_| keep_background_rerun);
        if !next_waiters.is_empty() || rerun.is_some() {
            // Reserve the successor before waking anyone so newcomers cannot
            // claim the key ahead of callers waiting on the sealed flight.
            let mut successor = InFlightRegistration::new(next_waiters);
            successor.deferred_reuse_waiters = still_deferred;
            if !successor.waiters.is_empty() {
                // The reuse handoff owns the next flight. Keep the background
                // refresh for its completion; reuse may answer without a scan.
                successor.background_rerun = rerun.take();
            }
            in_flight.insert(key.clone(), successor);
        }
        drop(in_flight);
        if let Some(job) = rerun {
            self.record_flight_start(key);
            self.dispatcher.submit(*job);
        }
        self.in_flight_changed.notify_all();
        for (handoff, admission) in replies {
            let _ = handoff.send(admission);
        }
        Some(registration.waiters)
    }

    fn flight_callers_cancelled(
        in_flight: &Mutex<FlightMap>,
        key: &JobKey,
        identity: &Arc<()>,
    ) -> bool {
        let tokens = {
            let Ok(in_flight) = in_flight.lock() else {
                return false;
            };
            let Some(registration) = in_flight
                .get(key)
                .filter(|flight| Arc::ptr_eq(&flight.identity, identity))
            else {
                return false;
            };
            if registration.cancelling {
                return true;
            }
            registration
                .waiters
                .iter()
                .map(|waiter| waiter.cancellation.clone())
                .collect::<Vec<_>>()
        };
        // A caller without a token can never be cancelled, so it keeps the
        // flight running; so does a flight nobody waits for. Probe outside the
        // map lock because checking a token can touch the filesystem.
        if tokens.is_empty()
            || !tokens.iter().all(|token| {
                token
                    .as_ref()
                    .is_some_and(JobCancellation::cancel_requested_before_commit)
            })
        {
            return false;
        }
        let Ok(mut in_flight) = in_flight.lock() else {
            return false;
        };
        // Waiters only append until publication. Reject a stale snapshot and
        // close a genuinely cancelled flight under the same lock used to join.
        in_flight.get_mut(key).is_some_and(|registration| {
            if !Arc::ptr_eq(&registration.identity, identity)
                || registration.waiters.len() != tokens.len()
            {
                return false;
            }
            registration.cancelling = true;
            true
        })
    }
}

/// A shared worker inherits the root lifecycle, not its starter's request.
pub(super) fn fresh_cancellation() -> Option<JobCancellation> {
    crate::executor::current_job_cancellation().map(|token| token.fresh())
}

/// Mark this thread as running the shared flight for `key` until the guard
/// drops.
pub(super) fn enter(
    manager: &InspectManager,
    key: JobKey,
    identity: Option<Arc<()>>,
) -> FlightGuard {
    let in_flight = Arc::clone(&manager.in_flight);
    let check: CancelCheck = Arc::new(move || {
        identity.as_ref().is_some_and(|identity| {
            InspectManager::flight_callers_cancelled(&in_flight, &key, identity)
        })
    });
    FlightGuard(FLIGHT_CALLERS_CANCELLED.with(|slot| slot.replace(Some(check))))
}

pub(super) struct FlightGuard(Option<CancelCheck>);

impl Drop for FlightGuard {
    fn drop(&mut self) {
        FLIGHT_CALLERS_CANCELLED.with(|slot| *slot.borrow_mut() = self.0.take());
    }
}

/// The cancellation check for work on this thread, usable from another
/// thread. Outside a shared flight it is the installed job token's check.
/// Inside one, it is "every joined caller was cancelled", or the flight's own
/// token (which carries the root, not any caller's request) being cancelled.
pub(super) fn current() -> impl Fn() -> bool + Send + Sync + 'static {
    let callers_cancelled = FLIGHT_CALLERS_CANCELLED.with(|slot| slot.borrow().clone());
    let token = crate::executor::current_job_cancellation();
    move || {
        if callers_cancelled
            .as_ref()
            .is_some_and(|cancelled| cancelled())
        {
            // Let the flight's own checkpoints see it too.
            if let Some(token) = &token {
                token.request_cancel();
            }
            return true;
        }
        token
            .as_ref()
            .is_some_and(JobCancellation::cancel_requested_before_commit)
    }
}

/// [`current`], checked once.
pub(super) fn cancelled() -> bool {
    current()()
}

pub(super) enum BuilderAttemptTerminal {
    Succeeded,
    CacheWriterLeaseWait,
    /// The published call graph view's database was locked.
    ViewBusyWait,
    Failed(String),
    Inconclusive,
}

/// Messages of a Tier-2 run stopped because its callers were cancelled or its
/// root was abandoned. Such a stop says nothing about whether the build works.
fn is_cancellation(message: &str) -> bool {
    message.starts_with("tier2 pass cancelled")
        || message == "explicit inspect Tier-2 cold-build admission was cancelled"
}

pub(super) fn builder_attempt_terminal(outcome: &JobOutcome) -> BuilderAttemptTerminal {
    match outcome {
        JobOutcome::Fresh { payload }
            if payload["status"] == "pending" && payload["code"] == "callgraph_building" =>
        {
            BuilderAttemptTerminal::ViewBusyWait
        }
        JobOutcome::Fresh { payload } if payload["status"] == "pending" => {
            BuilderAttemptTerminal::Inconclusive
        }
        JobOutcome::Fresh { payload } if callgraph_unavailable_payload(payload) => {
            BuilderAttemptTerminal::Failed("callgraph_unavailable".to_string())
        }
        JobOutcome::Fresh { .. } => BuilderAttemptTerminal::Succeeded,
        JobOutcome::Failed { message } if message.contains("writer_lease_timeout:") => {
            BuilderAttemptTerminal::CacheWriterLeaseWait
        }
        JobOutcome::Failed { message } if is_cancellation(message) => {
            BuilderAttemptTerminal::Inconclusive
        }
        JobOutcome::Failed { message } => {
            BuilderAttemptTerminal::Failed(builder_failure_terminal(message))
        }
        JobOutcome::Stale { .. } | JobOutcome::Pending { .. } => {
            BuilderAttemptTerminal::Inconclusive
        }
    }
}
