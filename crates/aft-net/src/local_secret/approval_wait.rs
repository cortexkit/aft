//! Observes filed local-secret cards for command reporting, not authorization.

use super::refusal::Program;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
pub struct ApprovalWaits {
    open: Arc<Mutex<Vec<Arc<i64>>>>,
    person_stopped: Arc<AtomicBool>,
    on_ssh_filed: Option<Arc<dyn Fn() + Send + Sync>>,
    on_sudo_filed: Option<Arc<dyn Fn() + Send + Sync>>,
}

pub struct ApprovalWait {
    waits: ApprovalWaits,
    expires_at_ms: Arc<i64>,
}

impl ApprovalWaits {
    pub fn note_person_stop(&self) {
        self.person_stopped.store(true, Ordering::Release);
    }

    pub fn person_stopped(&self) -> bool {
        self.person_stopped.load(Ordering::Acquire)
    }

    pub fn observing_sudo_filings(on_sudo_filed: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            on_sudo_filed: Some(Arc::new(on_sudo_filed)),
            ..Self::default()
        }
    }

    pub fn holds_sudo_queue(&self) -> bool {
        self.on_sudo_filed.is_some()
    }
    pub fn observing_ssh_filings(on_ssh_filed: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            on_ssh_filed: Some(Arc::new(on_ssh_filed)),
            ..Self::default()
        }
    }

    pub fn filed(&self, program: Program, expires_at_ms: i64) -> ApprovalWait {
        let expires_at_ms = Arc::new(expires_at_ms);
        self.open
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(expires_at_ms.clone());
        // Git over SSH also signs through the SSH agent, not the Git HTTPS helper.
        if program == Program::Ssh {
            if let Some(observe) = &self.on_ssh_filed {
                observe();
            }
        }
        if program == Program::Sudo {
            if let Some(observe) = &self.on_sudo_filed {
                observe();
            }
        }
        ApprovalWait {
            waits: self.clone(),
            expires_at_ms,
        }
    }

    pub fn has_open_card(&self, now_ms: i64) -> bool {
        self.open
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .any(|expires_at_ms| **expires_at_ms > now_ms)
    }
}

impl Drop for ApprovalWait {
    fn drop(&mut self) {
        let mut waits = self
            .waits
            .open
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(index) = waits
            .iter()
            .position(|expires_at_ms| Arc::ptr_eq(expires_at_ms, &self.expires_at_ms))
        {
            waits.swap_remove(index);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approval_waits_keeps_other_cards_open_and_ignores_expiry() {
        let waits = ApprovalWaits::default();
        assert!(!waits.has_open_card(0));
        let first = waits.filed(Program::Git, 100);
        let second = waits.filed(Program::Ssh, 100);
        drop(first);
        assert!(waits.has_open_card(99));
        assert!(!waits.has_open_card(100));
        drop(second);
        assert!(!waits.has_open_card(99));
    }

    #[test]
    fn ssh_disconnect_observer_runs_only_for_filed_ssh_questions() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let filings = Arc::new(AtomicUsize::new(0));
        let waits = ApprovalWaits::observing_ssh_filings({
            let filings = filings.clone();
            move || {
                filings.fetch_add(1, Ordering::Relaxed);
            }
        });
        assert_eq!(filings.load(Ordering::Relaxed), 0);
        let _git = waits.filed(Program::Git, 100);
        let _sudo = waits.filed(Program::Sudo, 100);
        assert_eq!(filings.load(Ordering::Relaxed), 0);
        drop(waits.clone().filed(Program::Ssh, 100));
        assert_eq!(filings.load(Ordering::Relaxed), 1);
        assert!(waits.has_open_card(99));
    }
}
