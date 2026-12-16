use super::*;

/// Sandbox-owned grants for one context and its weakly owned expiry timer.
#[doc(hidden)]
#[derive(Default)]
pub struct EscalationGrantState(parking_lot::Mutex<EscalationGrantStore>);

impl EscalationGrantState {
    pub(super) fn inner_lock(&self) -> parking_lot::MutexGuard<'_, EscalationGrantStore> {
        self.0.lock()
    }

    #[cfg(all(unix, feature = "test-support"))]
    #[doc(hidden)]
    pub fn lock(&self) -> EscalationGrantInspection<'_> {
        EscalationGrantInspection(self.inner_lock())
    }
}

#[cfg(all(unix, feature = "test-support"))]
#[doc(hidden)]
pub struct EscalationGrantInspection<'a>(parking_lot::MutexGuard<'a, EscalationGrantStore>);

#[cfg(all(unix, feature = "test-support"))]
impl EscalationGrantInspection<'_> {
    pub(crate) fn count(&self) -> usize {
        self.0.len_for_test()
    }
}

#[derive(Debug, Default)]
pub struct EscalationGrantStore {
    pub(super) grants: HashMap<String, EscalationGrant>,
    #[cfg(unix)]
    pub(super) provider_timer_running: bool,
}

impl EscalationGrantStore {
    #[cfg(all(unix, any(test, feature = "test-support")))]
    pub(crate) fn len_for_test(&self) -> usize {
        self.grants.len()
    }

    pub(super) fn mint_id(&self) -> Result<String, String> {
        loop {
            let mut random = [0_u8; 16];
            getrandom::fill(&mut random)
                .map_err(|error| format!("failed to mint sandbox escalation grant: {error}"))?;
            let candidate = format!("esc_{}", hex_bytes(&random));
            if !self.grants.contains_key(&candidate) {
                return Ok(candidate);
            }
        }
    }

    /// Even a mismatched invocation burns the grant. Keep the record so
    /// callers can distinguish an attempted replay from an unknown grant.
    /// An unapproved worker escape remains unspent until its card is answered.
    pub(super) fn check_and_consume(
        &mut self,
        principal: &AuthenticatedPrincipal,
        attempt: &HostEscalationAttempt,
        now: Instant,
    ) -> Result<&mut EscalationGrant, EscalationRefusal> {
        let Some(grant) = self.grants.get_mut(&attempt.grant_id) else {
            return Err(EscalationRefusal::DigestMismatch);
        };
        if grant.escape_card.approval_missing() {
            return Err(EscalationRefusal::WrongPrincipal);
        }
        if grant.consumed {
            return Err(EscalationRefusal::Consumed);
        }
        grant.consumed = true;
        let refusal = if now >= grant.expires_at {
            EscalationRefusal::Expired
        } else if grant.principal != *principal {
            EscalationRefusal::WrongPrincipal
        } else if grant.root != attempt.root {
            EscalationRefusal::DigestMismatch
        } else {
            return Ok(grant);
        };
        #[cfg(unix)]
        {
            grant.refused = true;
        }
        Err(refusal)
    }
}
