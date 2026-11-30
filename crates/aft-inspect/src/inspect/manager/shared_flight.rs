//! Cancellation of a shared Tier-2 flight.
//!
//! Several `aft_inspect` calls join one flight per category. The flight must
//! not stop because one of them was withdrawn: it stops when every joined
//! caller has been cancelled (each caller's token also reports an abandoned
//! or deleted root), and a stop for cancellation is not a builder failure.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, MutexGuard};
use std::time::Instant;

use super::{
    builder_failure_terminal, callgraph_unavailable_payload, CallgraphSnapshot,
    InFlightRegistration, InspectManager, Waiter, WaiterTx,
};
use crate::executor::JobCancellation;
use crate::inspect::job::{InspectSnapshot, JobKey, JobOutcome, JobScope};

type CancelCheck = Arc<dyn Fn() -> bool + Send + Sync>;
type FlightMapGuard<'a> = MutexGuard<'a, HashMap<JobKey, InFlightRegistration>>;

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
        }
    }
}

impl InspectManager {
    /// Once every waiter is cancelled, a late caller must wait for publication
    /// rather than join a worker that is already stopping.
    fn lock_joinable_flight(
        &self,
        key: &JobKey,
        deadline: Option<Instant>,
    ) -> Result<Option<FlightMapGuard<'_>>, String> {
        let lock_error = || "inspect in-flight map lock poisoned".to_string();
        let mut in_flight = self.in_flight.lock().map_err(|_| lock_error())?;
        #[cfg(test)]
        super::shared_flight_cancellation_tests::notify_registration_attempt();
        while in_flight.get(key).is_some_and(|flight| flight.cancelling) {
            in_flight = if let Some(deadline) = deadline {
                let remaining = deadline.saturating_duration_since(registration_now());
                if remaining.is_zero() {
                    return Ok(None);
                }
                let (guard, waited) = self
                    .in_flight_changed
                    .wait_timeout(in_flight, remaining)
                    .map_err(|_| lock_error())?;
                if waited.timed_out() {
                    return Ok(None);
                }
                guard
            } else {
                self.in_flight_changed
                    .wait(in_flight)
                    .map_err(|_| lock_error())?
            };
            #[cfg(test)]
            {
                if !in_flight.get(key).is_some_and(|flight| flight.cancelling) {
                    if let Some(pause) =
                        super::shared_flight_cancellation_tests::take_registration_wake()
                    {
                        // Give a competitor the lock before the notified caller can
                        // inspect the registration, as in a delayed reacquisition.
                        drop(in_flight);
                        pause();
                        in_flight = self.in_flight.lock().map_err(|_| lock_error())?;
                    }
                }
            }
        }
        Ok(Some(in_flight))
    }

    pub(super) fn register_tier2_reuse_waiter(
        &self,
        key: &JobKey,
        waiter_tx: WaiterTx,
    ) -> Result<bool, String> {
        let mut in_flight = self.lock_joinable_flight(key, None)?.expect("no deadline");
        if let Some(registration) = in_flight.get_mut(key) {
            registration.waiters.push(Waiter::new(waiter_tx));
            return Ok(false);
        }

        in_flight.insert(
            key.clone(),
            InFlightRegistration::new(vec![Waiter::new(waiter_tx)]),
        );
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
        let Some(mut in_flight) = self.lock_joinable_flight(&key, Some(deadline))? else {
            return Ok(false);
        };
        if let Some(registration) = in_flight.get_mut(&key) {
            registration.waiters.push(Waiter::new(waiter_tx));
            return Ok(true);
        }

        in_flight.insert(
            key.clone(),
            InFlightRegistration::new(vec![Waiter::new(waiter_tx)]),
        );
        drop(in_flight);
        self.record_flight_start(&key);

        if let Err(message) = self.enqueue_new_job(
            snapshot,
            key.category,
            caller_scope,
            key.clone(),
            callgraph_snapshot,
        ) {
            let outcome = JobOutcome::Failed { message };
            if let Some(waiters) = self.take_waiters(&key, None) {
                Self::deliver_waiters(waiters, outcome);
            }
            self.clear_builder_state(&key);
        }
        Ok(true)
    }

    fn flight_callers_cancelled(&self, key: &JobKey, identity: &Arc<()>) -> bool {
        let tokens = {
            let Ok(in_flight) = self.in_flight.lock() else {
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
        let Ok(mut in_flight) = self.in_flight.lock() else {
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

/// Mark this thread as running the shared flight for `key` until the guard
/// drops.
pub(super) fn enter(
    manager: &Arc<InspectManager>,
    key: JobKey,
    identity: Option<Arc<()>>,
) -> FlightGuard {
    let manager = Arc::clone(manager);
    let check: CancelCheck = Arc::new(move || {
        identity
            .as_ref()
            .is_some_and(|identity| manager.flight_callers_cancelled(&key, identity))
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
