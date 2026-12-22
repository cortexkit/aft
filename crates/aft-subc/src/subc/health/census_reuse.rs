//! When a rollup measures the full memory census, and when it carries the
//! published one forward.
//!
//! Measuring renders an uncapped row for every open folder, which with
//! hundreds of folders costs as much as the rest of the rollup, and only
//! `memory.census` reads the result; the compact memory figures in the health
//! reply are measured on every rollup. So a census is measured for a read, not
//! on a timer: a read that finds the served census older than one rollup
//! interval asks for a new one, wakes the rollup and waits for it (see
//! [`fresh_memory_census`]). Only a read whose deadline passes first gets the
//! older census, with its age.

use super::*;

/// A published census a rollup carries forward instead of measuring.
pub(super) struct CarriedCensus {
    pub(super) census: Arc<Value>,
    pub(super) measured_at_ms: u64,
    pub(super) answers: u64,
}

impl HealthRollupCache {
    /// Returns the census request count read now, which a census measured by
    /// this rollup answers, and the published census if this rollup may carry
    /// it: one exists, and it answers every request counted so far.
    pub(super) fn reusable_memory_census(
        &self,
        actor_entries: &[(ProjectRootId, Arc<AppContext>)],
    ) -> (u64, Option<CarriedCensus>) {
        let requests = self.census_requests.load(Ordering::Acquire);
        let published = self.published_snapshot();
        let Some(measured_at_ms) = published.memory_census_at_ms else {
            return (requests, None);
        };
        if requests > published.memory_census_answers || published.generation == 0 {
            return (requests, None);
        }
        // A read accepts a census of up to one rollup interval without asking
        // for a new one. A census that young must therefore already show a
        // root that was bound or dropped since it was measured.
        if self.now_ms().saturating_sub(measured_at_ms) <= duration_millis_u64(HEALTH_ROLLUP_TTL)
            && !covers_exactly(&published.memory_census, actor_entries)
        {
            return (requests, None);
        }
        let carried = CarriedCensus {
            census: Arc::clone(&published.memory_census),
            measured_at_ms,
            answers: published.memory_census_answers,
        };
        (requests, Some(carried))
    }
}

fn covers_exactly(census: &Value, actor_entries: &[(ProjectRootId, Arc<AppContext>)]) -> bool {
    census
        .get("roots")
        .and_then(Value::as_object)
        .is_some_and(|rows| {
            rows.len() == actor_entries.len()
                && actor_entries
                    .iter()
                    .all(|(root, _)| rows.contains_key(&root.as_path().display().to_string()))
        })
}
