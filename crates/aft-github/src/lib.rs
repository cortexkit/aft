//! GitHub read and shim implementations shared by the engine and shell.

#[cfg(test)]
use aft_base::test_allocations;

#[cfg(test)]
#[global_allocator]
static TEST_ALLOCATOR: test_allocations::CountingAllocator = test_allocations::CountingAllocator;

pub mod gh_shim;
pub mod gh_shim_relay;
#[doc(hidden)]
pub mod gh_shim_speech;
pub mod gh_shim_ticket;
#[doc(hidden)]
pub mod gh_shim_worker_broker;
#[cfg(unix)]
#[doc(hidden)]
pub mod gh_shim_worker_endpoints;
pub mod github_read;
pub mod worker_jail_canary;

use aft_base::{
    config, developer_tools, effective_path, environment, file_identity, gh_shim_paths, jsonc,
    list_envelope, logging, native_stat, ndjson_text, pending_response, pinned_executable,
    platform_tls, private_storage, process_identity, process_spawn, protocol, slog_info, slog_warn,
    storage_path, subc_config, walk_boundary,
};
use aft_db::{access_policy, db, fs_lock, path_identity, reader_floor};
use aft_edit::format;

#[cfg(all(test, unix))]
use aft_base::executable_cache;
#[cfg(test)]
use aft_base::test_env;
#[cfg(test)]
use aft_base::{subc_fake, test_support};

#[path = "cache_location.rs"]
mod cache_location;
