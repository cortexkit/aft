//! Public facade for the AFT libraries and entry points.

extern crate self as aft;

#[cfg_attr(not(test), deny(clippy::disallowed_methods))]
mod dispatch;
#[cfg_attr(not(test), deny(clippy::disallowed_methods))]
mod doctor;
#[cfg_attr(not(test), deny(clippy::disallowed_methods))]
mod offline_manifest;
#[cfg(feature = "stdin-loop")]
#[cfg_attr(not(test), deny(clippy::disallowed_methods))]
#[doc(hidden)]
pub mod pipe;
#[cfg_attr(not(test), deny(clippy::disallowed_methods))]
mod signals;
#[cfg_attr(not(test), deny(clippy::disallowed_methods))]
mod startup;
#[doc(hidden)]
pub use startup::run_process;

#[cfg(feature = "test-hooks")]
#[cfg_attr(not(test), deny(clippy::disallowed_methods))]
mod conformance_custody_gate;
#[cfg(feature = "test-hooks")]
#[cfg_attr(not(test), deny(clippy::disallowed_methods))]
mod conformance_read_gate;

#[cfg(test)]
mod backup_bookkeeping_dispatch_tests;
#[cfg(test)]
mod cause_catalog_tests;
#[cfg(test)]
#[path = "../tests/helpers/context_storage.rs"]
mod context_storage;
#[cfg(all(test, feature = "stdin-loop"))]
#[path = "../tests/helpers/executable_cache.rs"]
mod executable_cache;
#[cfg(all(test, unix))]
mod judged_request_tests;
#[cfg(all(test, target_os = "linux"))]
mod network_share_matrix_tests;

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

#[cfg(test)]
#[global_allocator]
static TEST_ALLOCATOR: aft_base::test_allocations::CountingAllocator =
    aft_base::test_allocations::CountingAllocator;

pub use aft_base::alert_records;
pub use aft_base::alloc_trace;
#[cfg(test)]
mod process_spawn_source_guard_tests;
pub use aft_base::atomic_replace;
pub use aft_base::cold_build_limiter;
pub use aft_base::config;
pub use aft_base::config_fix;
pub use aft_base::config_resolve;
pub use aft_base::config_sources;
pub use aft_base::developer_tools;
pub use aft_base::disk_full;
pub use aft_base::effective_path;
#[doc(hidden)]
pub use aft_base::environment;
pub use aft_base::error;
pub use aft_base::feature_config;
pub use aft_base::gh_shim_paths;
pub use aft_base::git_head;
pub use aft_base::grammar_state;
pub use aft_base::harness;
pub use aft_base::harness_partition_guard;
pub use aft_base::host_tool_names;
pub use aft_base::inspect_category;
pub use aft_base::jsonc;
pub use aft_base::jsonc_edit;
pub use aft_base::language;
#[doc(hidden)]
pub use aft_base::launch_fds;
pub use aft_base::launch_nonce;
pub use aft_base::list_envelope;
pub use aft_base::log_ctx;
pub use aft_base::log_redact;
pub use aft_base::ndjson_text;
pub use aft_base::ort_lifecycle;
pub use aft_base::pattern_compile;
pub use aft_base::pending_response;
#[doc(hidden)]
pub use aft_base::private_storage;
pub use aft_base::process_identity;
pub use aft_base::process_io;
pub use aft_base::project_walk;
pub use aft_base::protocol;
pub use aft_base::pty_render;
pub use aft_base::read_policy;
pub use aft_base::shell_format;
pub use aft_base::storage_path;
pub use aft_base::subc_config;
pub use aft_base::symbols;
pub use aft_base::task_watch_lines;
pub use aft_base::task_watches;
pub use aft_base::tool_gate;
pub use aft_base::tool_path;
pub use aft_base::windows_path;
pub use aft_base::write_counters;
pub use aft_base::{slog_debug, slog_error, slog_info, slog_warn};
pub use aft_compress::compress;
pub use aft_db::sandbox_profile;
pub use aft_engine::access_policy;
pub use aft_engine::agent_child_env;
pub use aft_engine::agent_data;
pub use aft_engine::alert_state;
pub use aft_engine::ast_grep_lang;
pub use aft_engine::backup;
pub use aft_engine::bash_background;
pub use aft_engine::bash_parse;
pub use aft_engine::bash_permissions;
pub use aft_engine::bash_rewrite;
pub use aft_engine::cache_freshness;
pub use aft_engine::cache_location;
pub use aft_engine::callgraph;
pub use aft_engine::callgraph_store;
pub use aft_engine::calls;
pub use aft_engine::checkpoint;
pub use aft_engine::config_live;
pub use aft_engine::context;
pub use aft_engine::db;
pub use aft_engine::edit;
pub use aft_engine::engram_catalog;
pub use aft_engine::exec_remote;
pub use aft_engine::executor;
pub use aft_engine::extract;
pub use aft_engine::feature_status;
pub use aft_engine::file_kind;
pub use aft_engine::format;
pub use aft_engine::fs_lock;
pub use aft_engine::gh_shim;
pub use aft_engine::gh_shim_relay;
pub use aft_engine::gh_shim_ticket;
pub use aft_engine::git_index_reader;
pub use aft_engine::github_read;
pub use aft_engine::grammar;
pub use aft_engine::grep_executor;
pub use aft_engine::hashline;
pub use aft_engine::imports;
pub use aft_engine::indent;
pub use aft_engine::inspect;
pub use aft_engine::lang_id;
pub use aft_engine::live_db_files;
pub use aft_engine::local_embed;
pub use aft_engine::local_secret;
pub use aft_engine::logging;
pub use aft_engine::lsp;
pub use aft_engine::lsp_hints;
pub use aft_engine::memory;
pub use aft_engine::memory_census;
pub use aft_engine::native_route;
pub use aft_engine::parent_search;
pub use aft_engine::parser;
pub use aft_engine::patch;
pub use aft_engine::path_identity;
pub use aft_engine::persisted_format;
pub use aft_engine::pinned_executable;
pub use aft_engine::reader_floor;
pub use aft_engine::repeat_state;
pub use aft_engine::root_cache;
pub use aft_engine::root_identity;
pub use aft_engine::runtime_drain;
pub use aft_engine::runtime_registry;
pub use aft_engine::sandbox_spawn;
pub use aft_engine::scoped_key;
pub use aft_engine::search_b2;
pub use aft_engine::search_index;
pub use aft_engine::search_state;
pub use aft_engine::semantic_admission;
pub use aft_engine::semantic_index;
pub use aft_engine::setup_plan;
pub use aft_engine::stale_storage;
pub use aft_engine::standing_roots;
pub use aft_engine::symbol_diff;
pub use aft_engine::synapse_embed;
pub use aft_engine::watcher_filter;
pub use aft_engine::windows_shell;
pub use aft_engine::write_intent;
pub use aft_engine::write_ledger;
pub use aft_github::worker_jail_canary;
pub use aft_index::list_surfaces;
pub use aft_index::ort_pin;
pub use aft_index::query_shape;
pub use aft_net::secret;
pub use aft_net::secret_proxy;
pub use aft_net::url_fetch;
pub use aft_parse::ast_grep_hints;
pub use aft_parse::callgraph_extractor;
pub use aft_parse::fuzzy_match;
pub use aft_subc::subc;
pub use aft_tools::{
    commands, data_layer, edit_registration, response_finalize, run_tool_call, subc_format,
    subc_translate, tool_output,
};
