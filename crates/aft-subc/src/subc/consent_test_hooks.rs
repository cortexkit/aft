//! Controls that let consent tests observe and pause settlement.
use super::*;

pub struct FinishGate {
    request: String,
    after_claim: bool,
    pub entered: AtomicBool,
    pub completed: AtomicBool,
    released: StdMutex<bool>,
    wake: std::sync::Condvar,
}

static FINISH_GATE: StdMutex<Option<Arc<FinishGate>>> = StdMutex::new(None);

#[cfg(all(feature = "test-hooks", unix))]
pub struct FinishGateOverride(pub Arc<FinishGate>);

#[cfg(all(feature = "test-hooks", unix))]
impl FinishGateOverride {
    pub fn install(request: &str, after_claim: bool) -> Self {
        let gate = Arc::new(FinishGate {
            request: request.into(),
            after_claim,
            entered: AtomicBool::new(false),
            completed: AtomicBool::new(false),
            released: StdMutex::new(false),
            wake: std::sync::Condvar::new(),
        });
        assert!(FINISH_GATE
            .lock()
            .unwrap()
            .replace(Arc::clone(&gate))
            .is_none());
        Self(gate)
    }

    pub fn release(&self) {
        *self
            .0
            .released
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        self.0.wake.notify_all();
    }
}

#[cfg(all(feature = "test-hooks", unix))]
impl Drop for FinishGateOverride {
    fn drop(&mut self) {
        self.release();
        FINISH_GATE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
    }
}

pub(super) fn wait_at_finish(request: &str, after_claim: bool) {
    let gate = FINISH_GATE.lock().unwrap().clone();
    if let Some(gate) = gate.filter(|gate| gate.request == request) {
        if gate.after_claim == after_claim {
            gate.entered.store(true, Ordering::SeqCst);
            let released = gate.released.lock().unwrap();
            // The test bounds its waits and releases the gate on drop, even
            // when an assertion fails before it can release the gate itself.
            drop(
                gate.wake
                    .wait_while(released, |released| !*released)
                    .unwrap(),
            );
        }
        if after_claim {
            gate.completed.store(true, Ordering::SeqCst);
        }
    }
}

pub static SETTLED_DEADLINE_WAITING: AtomicBool = AtomicBool::new(false);
pub static SETTLED_WAITER_JOINED: AtomicBool = AtomicBool::new(false);
// Regression checks can disable either synchronization path without rebuilding
// the non-test library.
pub static SETTLED_DEADLINE_ENABLED: AtomicBool = AtomicBool::new(true);
pub static SETTLED_JOIN_ENABLED: AtomicBool = AtomicBool::new(true);
pub static SETTLED_GROUP_RETENTION_ENABLED: AtomicBool = AtomicBool::new(true);
pub static SETTLED_WAIT_OVERRIDE_MS: AtomicU64 = AtomicU64::new(0);

pub(super) fn settled_deadline_waiting() {
    SETTLED_DEADLINE_WAITING.store(true, Ordering::SeqCst);
}

pub(super) fn settled_waiter_joined() {
    SETTLED_WAITER_JOINED.store(true, Ordering::SeqCst);
}
