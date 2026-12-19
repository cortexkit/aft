//! Cheap cached liveness reads wake expensive diagnostics only when needed.

use super::*;

// aft.status reads the published lifecycle census, and diagnostics.findings
// reads recorded health evidence without scheduling work. Neither has a 3 s
// refresh contract. Diagnostic alerts and the response status line use their
// own observations, not this rollup. Keep these two cache consumers supplied
// slowly; HealthCheck and memory.census wake the worker on demand.
pub const BACKGROUND_INTERVAL: Duration = Duration::from_secs(30);

const CONTENDED_RETRY: Duration = Duration::from_secs(1);
const MAX_CONTENDED_RETRIES: u8 = 3;

pub fn next_background_delay(interval: Duration, published: bool, retries: &mut u8) -> Duration {
    if !published && *retries < MAX_CONTENDED_RETRIES {
        *retries += 1;
        CONTENDED_RETRY
    } else {
        *retries = 0;
        interval
    }
}

impl HealthRollupCache {
    pub fn request_health_refresh(&self, age_ms: Option<u64>) {
        if age_ms.is_some_and(|age| age < duration_millis_u64(HEALTH_ROLLUP_TTL)) {
            return;
        }
        self.health_requested.store(true, Ordering::Release);
        if let Some(wake) = self
            .census_wake
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            // A pending bind/census wake also observes health_requested, so a
            // full one-slot channel cannot lose this read's refresh request.
            let _ = wake.try_send(RollupWake::Health);
        }
    }
}

fn advance_age(value: Option<&mut Value>, elapsed: u64) {
    if let Some(value) = value {
        if let Some(age) = value.as_u64() {
            *value = json!(age.saturating_add(elapsed));
        }
    }
}

pub fn advance_memory_ages(metrics: &mut serde_json::Map<String, Value>, elapsed: u64) {
    advance_age(
        metrics
            .get_mut("lsp")
            .and_then(|lsp| lsp.get_mut("process_probe_age_ms")),
        elapsed,
    );
    advance_age(
        metrics
            .get_mut("threads")
            .and_then(|threads| threads.get_mut("classified_age_ms")),
        elapsed,
    );
    if let Some(memory) = metrics.get_mut("memory") {
        advance_age(memory.get_mut("allocator_observation_age_ms"), elapsed);
        if let Some(roots) = memory.get_mut("roots").and_then(Value::as_object_mut) {
            for root in roots.values_mut() {
                advance_age(root.get_mut("memory_measured_age_ms"), elapsed);
            }
        }
    }
}
