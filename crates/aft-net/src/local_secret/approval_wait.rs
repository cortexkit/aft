//! Observes filed local-secret cards for command reporting, not authorization.

use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
pub struct ApprovalWaits(Arc<Mutex<Vec<Arc<i64>>>>);

pub struct ApprovalWait {
    waits: ApprovalWaits,
    expires_at_ms: Arc<i64>,
}

impl ApprovalWaits {
    pub fn filed(&self, expires_at_ms: i64) -> ApprovalWait {
        let expires_at_ms = Arc::new(expires_at_ms);
        self.0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(expires_at_ms.clone());
        ApprovalWait {
            waits: self.clone(),
            expires_at_ms,
        }
    }

    pub fn has_open_card(&self, now_ms: i64) -> bool {
        self.0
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
            .0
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
        let first = waits.filed(100);
        let second = waits.filed(100);
        drop(first);
        assert!(waits.has_open_card(99));
        assert!(!waits.has_open_card(100));
        drop(second);
        assert!(!waits.has_open_card(99));
    }
}
