use std::time::{Duration, Instant};

use parking_lot::Mutex;

use super::{record_measured_relief, AllocatorPressureRelief, CheckoutReliefSource};

const MIN_INTERVAL: Duration = Duration::from_secs(30);
static WINDOWS: ReliefWindows = ReliefWindows::new();

struct ReliefWindows {
    fallback: Mutex<Window>,
    teardown: Mutex<Window>,
}

struct Window {
    last_request: Option<Instant>,
    running: bool,
}

impl ReliefWindows {
    const fn new() -> Self {
        Self {
            fallback: Mutex::new(Window {
                last_request: None,
                running: false,
            }),
            teardown: Mutex::new(Window {
                last_request: None,
                running: false,
            }),
        }
    }

    fn reserve(
        &self,
        source: CheckoutReliefSource,
        now: Instant,
    ) -> Option<(&'static str, InFlight<'_>)> {
        let (source, window) = match source {
            CheckoutReliefSource::RefreshFallback => ("refresh_fallback", &self.fallback),
            CheckoutReliefSource::CheckoutTeardown => ("checkout_teardown", &self.teardown),
        };
        let mut state = window.lock();
        if state.running
            || state
                .last_request
                .is_some_and(|last| now.saturating_duration_since(last) < MIN_INTERVAL)
        {
            return None;
        }
        state.last_request = Some(now);
        state.running = true;
        Some((source, InFlight(window)))
    }
}

struct InFlight<'a>(&'a Mutex<Window>);

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.lock().running = false;
    }
}

/// Request at most one allocator relief pass per source per 30 seconds. The
/// caller has already released its artifacts; it never waits on the allocator.
pub fn request_checkout_allocator_relief(source: CheckoutReliefSource) {
    let Some((source, in_flight)) = WINDOWS.reserve(source, Instant::now()) else {
        return;
    };
    let result = std::thread::Builder::new()
        .name("aft-checkout-relief".into())
        .spawn(move || {
            let _in_flight = in_flight;
            let relief = relieve();
            record_measured_relief(source, &relief);
            log::info!(
                "checkout allocator relief: source={source} allocator_accounting_bytes={} rss_bytes_before={:?} rss_bytes_after={:?} phys_footprint_bytes_before={:?} phys_footprint_bytes_after={:?}",
                relief.allocator_accounting_bytes,
                relief.rss_before_bytes,
                relief.rss_after_bytes,
                relief.phys_footprint_before_bytes,
                relief.phys_footprint_after_bytes,
            );
        });
    if let Err(error) = result {
        log::warn!("could not start checkout allocator relief: source={source}: {error}");
    }
}

#[cfg(target_os = "linux")]
fn relieve() -> AllocatorPressureRelief {
    super::relieve_allocator_pressure()
}

#[cfg(target_os = "macos")]
fn relieve() -> AllocatorPressureRelief {
    // Measure process residency without a malloc-zone statistics walk.
    let before = super::ResidentReading::read();
    let reported = super::mac_pressure_relief_bytes();
    let after = super::ResidentReading::read();
    let stats =
        super::AllocatorMemorySnapshot::not_estimated("checkout_relief_skips_allocator_statistics");
    AllocatorPressureRelief::from_observations(
        reported,
        super::RELIEF_ACCOUNTING_SOURCE_MACOS,
        before,
        after,
        stats.clone(),
        stats,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkout_relief_coalesces_each_source_and_preserves_its_label() {
        let windows = ReliefWindows::new();
        let now = Instant::now();
        for (source, label) in [
            (CheckoutReliefSource::CheckoutTeardown, "checkout_teardown"),
            (CheckoutReliefSource::RefreshFallback, "refresh_fallback"),
        ] {
            let (initial_label, in_flight) = windows.reserve(source, now).unwrap();
            assert_eq!(initial_label, label);
            assert!(windows.reserve(source, now + MIN_INTERVAL).is_none());
            drop(in_flight);
            let before_boundary = now + MIN_INTERVAL - Duration::from_millis(1);
            assert!(windows.reserve(source, before_boundary).is_none());
            let (next_label, _in_flight) = windows.reserve(source, now + MIN_INTERVAL).unwrap();
            assert_eq!(next_label, label);
        }
    }
}
