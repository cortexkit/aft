//! Shell execution, sandbox provisioning, and background task state.
// Some helpers of the tests are only used by tests that Windows leaves out.
#![cfg_attr(all(test, windows), allow(dead_code))]

#[cfg(test)]
use aft_base::test_allocations;

#[cfg(test)]
#[global_allocator]
static TEST_ALLOCATOR: test_allocations::CountingAllocator = test_allocations::CountingAllocator;

pub mod agent_child_env;
pub mod bash_background;
#[doc(hidden)]
pub mod bash_changed_files;
#[cfg(unix)]
#[doc(hidden)]
pub mod bash_db_hints;
pub mod bash_parse;
pub mod bash_permissions;
pub mod bash_rewrite;
#[doc(hidden)]
pub mod blocking_wait;
#[cfg(any(test, all(windows, feature = "built-in-windows-launcher")))]
mod built_in_launcher;
pub mod exec_remote;
#[doc(hidden)]
pub mod gh_shim_worker_broker;
#[doc(hidden)]
pub mod late_result_bus;
pub mod local_secret;
#[doc(hidden)]
pub mod output_store;
#[doc(hidden)]
pub mod pinned_config;
mod powershell_payload;
pub mod sandbox_spawn;
pub mod saved_outputs;
pub mod secret_proxy;
#[doc(hidden)]
pub mod shell_env_provider;
#[cfg(any(test, windows))]
mod store_shell;
#[cfg(any(test, windows))]
#[path = "sandbox_spawn/windows_mxc/git_safe_directory.rs"]
mod windows_git_safe_directory;
pub mod windows_shell;

#[cfg(feature = "test-support")]
#[doc(hidden)]
pub mod test_bridge;

pub use aft_base::{slog_debug, slog_error, slog_info, slog_warn};

#[cfg(all(test, unix))]
use aft_base::executable_cache;

#[cfg(test)]
use aft_base::test_gate;
#[cfg(windows)]
use aft_base::windows_command;
use aft_base::{
    agent_commands, alloc_trace, atomic_replace, bash_env, bounded_io, config, cross_volume,
    effective_path, environment, file_identity, gh_shim_paths, git_revision, give_way, harness,
    host_tool_names, list_envelope, lock_diagnostics, log_ctx, log_redact, memory, pinned_dir,
    pinned_executable, policy_path, privacy_spawn, private_storage, process_identity,
    process_spawn, project_content, protocol, shell_format, storage_path, system_temp,
    task_temp_reads, tool_call_result, windows_path,
};
#[cfg(unix)]
use aft_base::{developer_tools, posix_spawn};
#[cfg(test)]
use aft_base::{durability, test_support, walk_boundary};
#[cfg(any(test, feature = "test-support"))]
use aft_base::{logging, test_env};
use aft_compress::compress;
#[cfg(test)]
use aft_db::reader_floor;
use aft_db::root_identity;
use aft_db::{
    access_policy, db, fs_lock, path_identity, persisted_format, production_storage,
    sandbox_profile, write_ledger,
};
use aft_edit::{backup, edit, file_read_exact, format};
#[cfg(unix)]
use aft_github::gh_shim_worker_endpoints;
#[cfg(unix)]
use aft_github::worker_jail_canary;
use aft_github::{gh_shim, gh_shim_relay, gh_shim_speech};
#[cfg(test)]
use aft_index::{watcher_backend, watcher_filter};
#[cfg(all(test, unix))]
use aft_inspect::lsp;
use aft_net::secret;

use bash_background::gh_ticket as gh_shim_ticket;

pub use aft_base::{task_watch_lines, task_watches};
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod rm_guard;
