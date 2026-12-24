impl crate::data_layer::checkout::RefreshCounts {
    pub fn new_for_test(refreshes: u64, guard_fallbacks: u64, precheck_fallbacks: u64) -> Self {
        Self {
            refreshes,
            guard_fallbacks,
            precheck_fallbacks,
        }
    }
}

impl crate::data_layer::checkout::Checkout {
    /// Lets the call-graph engine go, as the idle limit would.
    pub fn drop_engine_for_test(&self) {
        self.clear_engine_for_build();
    }
}

#[cfg(test)]
impl crate::data_layer::checkout::Checkout {
    /// Takes the lock that a build of this checkout needs.
    pub(crate) fn hold_build_lock_for_test(&self) -> aft_store::family::ScratchClaim {
        self.family
            .try_write()
            .unwrap()
            .unwrap()
            .claim_scratch(self.checkout)
            .unwrap()
    }
}
