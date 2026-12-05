//! URL fetching, secret consent, and the secret proxy.

#![allow(
    clippy::collapsible_if,
    clippy::collapsible_match,
    clippy::double_ended_iterator_last,
    clippy::int_plus_one,
    clippy::large_enum_variant,
    clippy::len_without_is_empty,
    clippy::let_and_return,
    clippy::manual_contains,
    clippy::manual_pattern_char_comparison,
    clippy::manual_repeat_n,
    clippy::manual_strip,
    clippy::manual_unwrap_or_default,
    clippy::map_clone,
    clippy::iter_kv_map,
    clippy::needless_borrow,
    clippy::needless_borrows_for_generic_args,
    clippy::needless_range_loop,
    clippy::new_without_default,
    clippy::obfuscated_if_else,
    clippy::ptr_arg,
    clippy::question_mark,
    clippy::same_item_push,
    clippy::should_implement_trait,
    clippy::single_match,
    clippy::too_many_arguments,
    clippy::type_complexity,
    clippy::unnecessary_sort_by,
    clippy::unnecessary_cast,
    clippy::unnecessary_lazy_evaluations,
    clippy::unnecessary_map_or
)]

// Test-only helpers stay private in production and are shared with other crates' tests.
macro_rules! test_support_visibility {
    ($(#[$attribute:meta])* $visibility:vis $keyword:ident $($item:tt)*) => {
        #[cfg(any(test, feature = "test-support"))]
        $(#[$attribute])*
        pub $keyword $($item)*

        #[cfg(not(any(test, feature = "test-support")))]
        $(#[$attribute])*
        $visibility $keyword $($item)*
    };
}

#[cfg(test)]
#[global_allocator]
static TEST_ALLOCATOR: aft_base::test_allocations::CountingAllocator =
    aft_base::test_allocations::CountingAllocator;

// Keep existing log filters working after the modules move out of aft-base.
macro_rules! slog_info_at {
    ($target:literal, $($arg:tt)*) => {
        if aft_base::logging::slog_info_enabled($target) {
            aft_base::logging::emit_slog_info(
                $target,
                aft_base::log_ctx::format_session_message(format_args!($($arg)*)),
            )
        }
    };
}

macro_rules! slog_warn_at {
    ($target:literal, $($arg:tt)*) => {
        if aft_base::logging::slog_warn_enabled($target) {
            aft_base::logging::emit_slog_warn(
                $target,
                aft_base::log_ctx::format_session_message(format_args!($($arg)*)),
            )
        }
    };
}

pub mod secret;
pub mod secret_proxy;
pub mod url_fetch;
