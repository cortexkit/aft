//! An unsandboxed shell could change another task's record of credentials
//! already sent to a server. Admission must check more than the task's own sandbox.

#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
#[cfg(target_os = "linux")]
use std::time::{Duration, Instant};

pub(crate) type RevokeOffer = dyn Fn() + Send + Sync;

#[derive(Default)]
struct State {
    user_confined: Option<bool>,
    generation: u64,
    offers: Vec<Weak<RevokeOffer>>,
    #[cfg(target_os = "linux")]
    bubblewrap: Option<bool>,
    #[cfg(target_os = "linux")]
    last_probe: Option<Instant>,
}

static STATE: Mutex<State> = Mutex::new(State {
    user_confined: None,
    generation: 0,
    offers: Vec::new(),
    #[cfg(target_os = "linux")]
    bubblewrap: None,
    #[cfg(target_os = "linux")]
    last_probe: None,
});
#[cfg(target_os = "linux")]
static SANDBOX_REFUSAL: AtomicBool = AtomicBool::new(false);

impl State {
    fn revoke(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        for offer in self.offers.drain(..).filter_map(|offer| offer.upgrade()) {
            offer();
        }
    }
}

/// Publish only the service's approved user settings, or unknown if it has
/// not provided a complete view. Withdraw offers before making Off visible.
pub fn publish_user_roles(confined: Option<bool>) {
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if confined != Some(true) && state.user_confined == Some(true) {
        state.revoke();
    }
    state.user_confined = confined;
}

pub(crate) enum Eligibility {
    Pending,
    Refused,
    Allowed(u64),
}

pub(crate) fn eligibility() -> Eligibility {
    #[cfg(test)]
    if let Some(allowed) = TEST_ELIGIBILITY.get() {
        return if allowed {
            Eligibility::Allowed(0)
        } else {
            Eligibility::Refused
        };
    }
    #[cfg(target_os = "linux")]
    if !require_bubblewrap() {
        return Eligibility::Refused;
    }
    let state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    #[cfg(target_os = "linux")]
    if state.bubblewrap != Some(true) {
        return Eligibility::Refused;
    }
    match state.user_confined {
        None => Eligibility::Pending,
        Some(false) => Eligibility::Refused,
        Some(true) => Eligibility::Allowed(state.generation),
    }
}

#[cfg(test)]
thread_local! {
    static TEST_ELIGIBILITY: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(crate) fn with_eligible_host_for_test(run: impl FnOnce()) {
    TEST_ELIGIBILITY.set(Some(true));
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_ELIGIBILITY.set(None);
        }
    }
    let _reset = Reset;
    run();
}

pub(crate) fn register(generation: u64, offer: &Arc<RevokeOffer>) -> bool {
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if state.generation != generation || state.user_confined != Some(true) {
        return false;
    }
    #[cfg(target_os = "linux")]
    if state.bubblewrap != Some(true) {
        return false;
    }
    state.offers.retain(|offer| offer.strong_count() > 0);
    state.offers.push(Arc::downgrade(offer));
    true
}

#[cfg(target_os = "linux")]
pub fn probe_bubblewrap() -> bool {
    use crate::process_spawn::CommandExt as _;
    use std::process::{Command, Stdio};
    let probe = Command::new("/usr/bin/bwrap")
        .args([
            "--unshare-user",
            "--disable-userns",
            "--dev-bind",
            "/",
            "/",
            "--",
            "/usr/bin/true",
        ])
        .current_dir("/")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .output_locked();
    probe.is_ok_and(|output| output.status.success())
}

#[cfg(target_os = "linux")]
pub(crate) fn require_bubblewrap() -> bool {
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    match state.bubblewrap {
        None => {
            state.bubblewrap = Some(probe_bubblewrap());
            state.last_probe = Some(Instant::now());
        }
        Some(true)
            if SANDBOX_REFUSAL.load(Ordering::Acquire)
                && state
                    .last_probe
                    .is_some_and(|last| last.elapsed() >= Duration::from_secs(60)) =>
        {
            SANDBOX_REFUSAL.store(false, Ordering::Release);
            state.last_probe = Some(Instant::now());
            if !probe_bubblewrap() {
                state.revoke();
                state.bubblewrap = Some(false);
            }
        }
        _ => {}
    }
    state.bubblewrap == Some(true)
}

#[cfg(target_os = "linux")]
pub(crate) fn note_sandbox_refusal() {
    // The next launch or recovery refreshes the probe outside task locks.
    SANDBOX_REFUSAL.store(true, Ordering::Release);
}
