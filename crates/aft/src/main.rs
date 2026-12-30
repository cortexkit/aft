#![cfg_attr(not(test), deny(clippy::disallowed_methods))]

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

fn main() -> std::process::ExitCode {
    aft::run_process(
        None,
        option_env!("AFT_BUILD_GIT_SHA"),
        option_env!("AFT_BUILD_GIT_SHA_ABSENCE_REASON"),
    )
}
