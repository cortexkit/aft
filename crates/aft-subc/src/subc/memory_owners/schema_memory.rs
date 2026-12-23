//! What the tool catalogs and their compiled argument validators hold.
//!
//! The JSON Schema library does not say how large a compiled schema is, so
//! each one is measured once, as the bytes its construction left allocated.
//! They are built once and kept for the life of the process.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use crate::alloc_trace::Meter;
use crate::memory::MemoryEstimate;

static SCHEMAS: SchemaMemory = SchemaMemory::new();

struct SchemaMemory {
    bytes: AtomicU64,
    built: AtomicU64,
    unmeasured: AtomicU64,
}

/// Build something that is kept for the life of the process and count it.
pub(crate) fn measured<T>(build: impl FnOnce() -> T) -> T {
    SCHEMAS.measured(build)
}

pub(crate) fn retained_memory() -> MemoryEstimate {
    SCHEMAS.memory()
}

impl SchemaMemory {
    const fn new() -> Self {
        Self {
            bytes: AtomicU64::new(0),
            built: AtomicU64::new(0),
            unmeasured: AtomicU64::new(0),
        }
    }

    fn measured<T>(&self, build: impl FnOnce() -> T) -> T {
        let meter = Meter::take();
        let entered = meter.as_ref().map(Meter::enter);
        let built = build();
        self.built.fetch_add(1, Relaxed);
        match &meter {
            Some(meter) => self.bytes.fetch_add(meter.bytes(), Relaxed),
            None => self.unmeasured.fetch_add(1, Relaxed),
        };
        drop(entered);
        built
    }

    fn memory(&self) -> MemoryEstimate {
        let built = self.built.load(Relaxed);
        let unmeasured = self.unmeasured.load(Relaxed);
        let memory = if built > 0 && built == unmeasured {
            MemoryEstimate::not_estimated()
        } else {
            MemoryEstimate::partial(self.bytes.load(Relaxed))
        };
        let memory = memory
            .count_u64("built", built)
            .count_u64("unmeasured", unmeasured)
            .gap("schema_snapshots_and_other_catalogs");
        if unmeasured > 0 {
            memory.gap("allocations_without_a_meter")
        } else {
            memory
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_census_measures_kept_schemas_or_says_it_could_not() {
        let schemas = SchemaMemory::new();
        assert_eq!(schemas.memory().estimated_bytes, Some(0));
        let kept = schemas.measured(|| {
            drop(vec![0u8; 4 << 20]);
            vec![1u8; 2 << 20]
        });
        let memory = schemas.memory();
        assert_eq!(memory.counts["built"], 1);
        match memory.estimated_bytes {
            // Only what the construction kept, not what it used on the way.
            Some(bytes) => assert!((kept.len() as u64..3 << 20).contains(&bytes), "{bytes}"),
            // This test binary's allocator reports to no meter.
            None => assert_eq!(memory.counts["unmeasured"], 1),
        }
    }
}
