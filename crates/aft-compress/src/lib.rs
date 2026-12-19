//! Shell output compression and the declarative filter registry.

#[cfg(test)]
mod config_tests;

#[cfg(test)]
#[global_allocator]
static TEST_ALLOCATOR: aft_base::test_allocations::CountingAllocator =
    aft_base::test_allocations::CountingAllocator;

pub mod compress;
