use aft_base::test_support as test_helpers;
use aft_base::{
    bounded_io, config, fleet_status, harness, private_storage, process_identity, protocol,
    slog_info, subc_config, task_watches, test_support, tool_progress,
};
#[cfg(unix)]
use aft_base::{policy_path, test_gate};
use aft_engine::test_bridge::test_env;
use aft_engine::{
    access_policy, backup, bash_background, blocking_wait, context, database_open, db, executor,
    fs_lock, inspect, logging, lsp, memory, output_store, parser, pending_response, sandbox_spawn,
    semantic_admission, semantic_index, watcher_filter,
};
#[cfg(unix)]
use aft_engine::{exec_remote, gh_shim_relay, gh_shim_speech, parent_search};
use aft_tools::tools_test_support::{self, test_app, test_context};
use aft_tools::{commands, response_finalize, run_tool_call, subc_format, tool_output};

#[path = "../../../aft/tests/helpers/fake_lsp.rs"]
mod fake_lsp_test_helper;

// Match the unit-harness module paths, including exact subprocess test names.
mod subc;
