//! URL fetching, secret consent, and the secret-aware proxy.

#[cfg(test)]
#[global_allocator]
static TEST_ALLOCATOR: aft_base::test_allocations::CountingAllocator =
    aft_base::test_allocations::CountingAllocator;

pub mod local_secret;
pub mod model_server;
pub mod secret;
pub mod secret_proxy;
pub mod url_fetch;
