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
    bubblewrap: Bubblewrap,
}

/// What this process has seen of bubblewrap.
#[cfg(target_os = "linux")]
#[derive(Default)]
struct Bubblewrap {
    works: bool,
    /// Stays set once bubblewrap has worked. A command can make bubblewrap fail,
    /// for example by using up the user namespaces, and must not thereby get the
    /// weaker sandbox for the commands after it.
    required: bool,
    last_probe: Option<Instant>,
}

#[cfg(target_os = "linux")]
impl Bubblewrap {
    /// Look once at the start, then at most once a minute: after a refused
    /// launch, or while it doesn't work.
    fn probe_due(&self, refused: bool, now: Instant) -> bool {
        self.last_probe.is_none_or(|last| {
            (refused || !self.works)
                && now.saturating_duration_since(last) >= Duration::from_secs(60)
        })
    }

    /// Returns whether bubblewrap has stopped working since the last look.
    fn record(&mut self, works: bool, now: Instant) -> bool {
        let lost = self.works && !works;
        self.works = works;
        self.required |= works;
        self.last_probe = Some(now);
        lost
    }
}

static STATE: Mutex<State> = Mutex::new(State {
    user_confined: None,
    generation: 0,
    offers: Vec::new(),
    #[cfg(target_os = "linux")]
    bubblewrap: Bubblewrap {
        works: false,
        required: false,
        last_probe: None,
    },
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
    if !state.bubblewrap.works {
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
    if !state.bubblewrap.works {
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

/// Whether commands may start only inside bubblewrap.
#[cfg(target_os = "linux")]
pub(crate) fn require_bubblewrap() -> bool {
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    if state
        .bubblewrap
        .probe_due(SANDBOX_REFUSAL.load(Ordering::Acquire), now)
    {
        // Cleared before the look, so that a refusal during it counts for the next.
        SANDBOX_REFUSAL.store(false, Ordering::Release);
        if state.bubblewrap.record(probe_bubblewrap(), now) {
            state.revoke();
        }
    }
    state.bubblewrap.required
}

#[cfg(target_os = "linux")]
pub(crate) fn note_sandbox_refusal() {
    // The next launch or recovery refreshes the probe outside task locks.
    SANDBOX_REFUSAL.store(true, Ordering::Release);
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn bubblewrap_that_worked_once_stays_required_when_it_fails() {
        let start = Instant::now();
        let after = |seconds| start + Duration::from_secs(seconds);
        let mut bubblewrap = Bubblewrap::default();
        assert!(bubblewrap.probe_due(false, start));
        assert!(!bubblewrap.record(true, start));
        assert!(bubblewrap.required);
        // While it works, only a refused launch is a reason to look again.
        assert!(!bubblewrap.probe_due(false, after(600)));
        assert!(!bubblewrap.probe_due(true, after(59)));
        assert!(bubblewrap.probe_due(true, after(60)));

        assert!(bubblewrap.record(false, after(60)), "offers are withdrawn");
        assert!(bubblewrap.required && !bubblewrap.works);
        assert!(!bubblewrap.probe_due(true, after(119)));
        assert!(bubblewrap.probe_due(false, after(120)));
        assert!(!bubblewrap.record(true, after(120)));
        assert!(bubblewrap.required && bubblewrap.works);
    }

    #[test]
    fn a_computer_without_bubblewrap_keeps_the_other_sandbox_until_it_appears() {
        let start = Instant::now();
        let mut bubblewrap = Bubblewrap::default();
        assert!(!bubblewrap.record(false, start));
        assert!(!bubblewrap.required);
        let later = start + Duration::from_secs(60);
        assert!(bubblewrap.probe_due(false, later));
        assert!(!bubblewrap.record(true, later));
        assert!(bubblewrap.required);
    }
}
