#![cfg_attr(not(test), deny(clippy::disallowed_methods))]

#[global_allocator]
static GLOBAL_ALLOCATOR: aft::alloc_trace::TracingAllocator = aft::alloc_trace::TracingAllocator;

fn main() -> std::process::ExitCode {
    aft::run_process(
        Some(aft::pipe::run),
        option_env!("AFT_BUILD_GIT_SHA"),
        option_env!("AFT_BUILD_GIT_SHA_ABSENCE_REASON"),
    )
}
