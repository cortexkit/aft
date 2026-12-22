use std::sync::{Arc, Mutex, Weak};

use crate::memory::{sum_owner_memory, MemoryEstimate};
use serde_json::{json, Value};

pub(super) mod schema_memory;

/// Before the first census, kernel I/O counters can be read independently of
/// the actor snapshot. Allocator and owner samples remain explicitly unknown.
pub(super) fn placeholder_census() -> Value {
    let process_io = crate::process_io::ProcessIoSnapshot::capture().to_value();
    let [malloc_default_zone, jemalloc] =
        crate::commands::memory_census::allocator_census_fields(None, None);
    json!({
        "roots": Value::Null,
        "owners": { "complete": false, "not_estimated": ["census_not_sampled"], "skipped": [] },
        "process": {
            "process_io": process_io.clone(),
            "malloc_default_zone": malloc_default_zone,
            "jemalloc": jemalloc,
            "unattributed_bytes": null,
            "unattributed_in_use_bytes": null,
        },
        "process_io": process_io,
    })
}

/// Adds the daemon's own owners to a rendered census and its totals.
pub(super) fn append_route_owners(census: &mut Value) {
    use crate::commands::memory_census::attribute_owner;
    attribute_owner(census, "step_order", super::step_order::retained_memory());
    attribute_owner(
        census,
        "route_order",
        super::tool_provider::route_order_memory(),
    );
    attribute_owner(census, "tool_schemas", schema_memory::retained_memory());
}

/// Includes the last live instances held by settling tasks without keeping
/// their queues alive for the census.
pub(super) struct CensusInstances<T>(Mutex<Vec<Weak<T>>>);

impl<T> CensusInstances<T> {
    pub(super) const fn new() -> Self {
        Self(Mutex::new(Vec::new()))
    }

    pub(super) fn register(&self, instance: &Arc<T>) {
        let mut instances = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        instances.retain(|weak| weak.strong_count() > 0);
        instances.push(Arc::downgrade(instance));
    }

    pub(super) fn measure(&self, estimate: impl Fn(&T) -> MemoryEstimate) -> MemoryEstimate {
        let instances = {
            let Ok(instances) = self.0.try_lock() else {
                return MemoryEstimate::busy();
            };
            instances
                .iter()
                .filter_map(Weak::upgrade)
                .collect::<Vec<_>>()
        };
        sum_owner_memory(instances.iter().map(|instance| estimate(instance)))
    }
}
