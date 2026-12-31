#![cfg_attr(not(test), deny(clippy::disallowed_methods))]

// The same modules as start_modules.rs, written out: the scan that lists the
// log lines for `aft doctor` follows `mod` items, not `include!`.
#[cfg(feature = "test-hooks")]
mod conformance_custody_gate;
#[cfg(feature = "test-hooks")]
mod conformance_read_gate;
mod dispatch;
mod doctor;
mod offline_manifest;
mod signals;
mod startup;

#[cfg(all(test, feature = "stdin-loop"))]
mod pipe;

#[cfg(all(test, feature = "stdin-loop"))]
mod backup_bookkeeping_dispatch_tests;
#[cfg(test)]
mod cause_catalog_tests;
#[cfg(all(test, unix))]
mod judged_request_tests;
#[cfg(all(test, target_os = "linux"))]
mod network_share_matrix_tests;

/// Every heap allocation of the binary passes through the tracer, which
/// names the operation behind a large allocation or a burst of many.
#[global_allocator]
static GLOBAL_ALLOCATOR: aft::alloc_trace::TracingAllocator = aft::alloc_trace::TracingAllocator;

#[cfg(all(test, target_os = "linux"))]
#[path = "alloc_trace/linux_allocator_tests.rs"]
mod linux_allocator_tests;

// The tests read frames back through the unix loader, and only unix
// targets record frames at all.
#[cfg(all(test, unix))]
#[path = "alloc_trace/process_tests.rs"]
mod alloc_trace_process_tests;

#[cfg(test)]
#[path = "../tests/helpers/context_storage.rs"]
mod context_storage;

#[cfg(all(test, feature = "stdin-loop"))]
#[path = "../tests/helpers/executable_cache.rs"]
mod executable_cache;

#[cfg(all(test, feature = "stdin-loop"))]
mod test_env {
    use std::sync::{Mutex, MutexGuard, OnceLock};

    static PROCESS_ENV_MUTEX: OnceLock<Mutex<()>> = OnceLock::new();

    pub(crate) fn process_env_lock() -> MutexGuard<'static, ()> {
        PROCESS_ENV_MUTEX
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

fn main() -> std::process::ExitCode {
    startup::run_process(
        None,
        option_env!("AFT_BUILD_GIT_SHA"),
        option_env!("AFT_BUILD_GIT_SHA_ABSENCE_REASON"),
    )
}
