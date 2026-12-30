#![cfg(not(test))]
#![deny(clippy::disallowed_methods)]

include!("start_modules.rs");
mod pipe;

#[global_allocator]
static GLOBAL_ALLOCATOR: aft::alloc_trace::TracingAllocator = aft::alloc_trace::TracingAllocator;

fn main() -> std::process::ExitCode {
    startup::run_process(
        Some(pipe::run),
        option_env!("AFT_BUILD_GIT_SHA"),
        option_env!("AFT_BUILD_GIT_SHA_ABSENCE_REASON"),
    )
}
