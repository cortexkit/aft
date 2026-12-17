//! Detailed allocator accounting is demand-driven, never a periodic health probe.

use super::*;

const MIN_REUSE_MS: u64 = 5 * 60 * 1000;

pub struct CachedAllocatorObservation {
    cached_at_ms: u64,
    reuse_ms: u64,
    observation: crate::memory::AllocatorObservation,
}

impl HealthRollupCache {
    pub fn allocator_breakdown_due(&self) -> bool {
        let Ok(cached) = self.allocator.try_lock() else {
            return true;
        };
        cached.as_ref().is_none_or(|cached| {
            self.now_ms().saturating_sub(cached.cached_at_ms) >= cached.reuse_ms
        })
    }

    pub fn allocator_observation(&self) -> crate::memory::AllocatorObservation {
        let requested = self.allocator_requested.swap(false, Ordering::AcqRel);
        let mut cached = self
            .allocator
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cached) = cached.as_ref() {
            let observation = &cached.observation;
            let elapsed_ms = self.now_ms().saturating_sub(cached.cached_at_ms);
            let age_ms = observation.age_ms.unwrap_or(0).saturating_add(elapsed_ms);
            if !requested || elapsed_ms < cached.reuse_ms {
                let mut reused = observation.clone();
                // Unsupported platforms keep a null age, not a measured zero.
                reused.age_ms = observation.age_ms.map(|_| age_ms);
                return reused;
            }
        }
        if !requested {
            // HealthCheck is also a liveness probe. Its RSS/footprint comes
            // from the kernel; allocator fields stay unavailable until an
            // explicit memory.census asks for the expensive breakdown.
            return crate::memory::AllocatorObservation::from_source(
                crate::memory::AllocatorSource::Cached,
            );
        }
        let walk_started = Instant::now();
        let observation = crate::memory::AllocatorObservation::measure();
        let walk_ms = duration_millis_u64(walk_started.elapsed());
        #[cfg(any(test, feature = "test-hooks"))]
        let walk_ms = match self.allocator_walk_ms_for_test.load(Ordering::Relaxed) {
            u64::MAX => walk_ms,
            stubbed => stubbed,
        };
        let reuse_ms = crate::memory::allocator_reuse_window_ms(MIN_REUSE_MS, walk_ms);
        // The observation already includes time spent walking the allocator.
        // Reuse starts at completion so the walk is not counted twice.
        *cached = Some(CachedAllocatorObservation {
            cached_at_ms: self.now_ms(),
            reuse_ms,
            observation: observation.clone(),
        });
        observation
    }
}
