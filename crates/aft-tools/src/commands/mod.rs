pub mod apply_patch;
#[cfg(test)]
mod ast_meta_variable_tests;
pub mod ast_replace;
pub mod ast_scope;
pub mod ast_search;
pub mod bash;

/// Install typed rewrite targets before serving bash in a process or embedder.
pub fn register_shell_handlers() {
    policy_environment::register();
    crate::bash_rewrite::dispatch::register(crate::bash_rewrite::dispatch::RewriteDispatch {
        read: read::handle_read,
        grep: grep::handle_grep,
        glob: glob::handle_glob,
        edit_match: edit_match::handle_edit_match,
    });
}

#[doc(hidden)]
pub fn register_external_search() {
    crate::parent_search::external::register(data_search::dispatch_external_search);
}
pub mod bash_abort_inflight;
pub mod bash_artifact_owned;
pub mod bash_drain_completions;
pub mod bash_kill;
/// Scope-owned shell task cancellation, including tasks recovered from disk.
pub mod bash_kill_scope;
pub mod bash_notify;
pub mod bash_orchestrate;
pub mod bash_owned_tasks;
pub mod bash_promote;
pub mod bash_regex_match;
pub(crate) mod bash_remote_env;
pub mod bash_status;
pub mod bash_wait_detach;
pub mod bash_wake_sessions;
pub mod bash_watch;
pub mod bash_write;
pub mod batch;
#[cfg(test)]
mod cache_location_tests;
pub(crate) use crate::blocking_wait;
pub mod call_tree;
pub mod callers;
#[cfg(test)]
mod callers_runtime_tests;
pub use crate::data_layer::{callgraph_roots, callgraph_store_adapter};
pub mod checkpoint;
pub mod configure;
#[cfg(test)]
mod configure_test_env;
pub mod conflicts;
pub(crate) mod content_target;
#[cfg(test)]
mod data_surface_tests;
pub mod delete_file;
pub(crate) mod delete_open_files;
pub(crate) mod delete_tree;
#[cfg(test)]
mod edit_behavior_tests;
#[cfg(test)]
mod edit_boundary_tests;
pub mod edit_history;
pub mod edit_match;
pub mod edit_symbol;
#[cfg(test)]
mod edit_target_tests;
#[cfg(all(test, unix))]
mod edit_through_link_tests;
#[cfg(test)]
mod executor_tests;
pub mod extract_function;
#[cfg(test)]
mod feature_status_tests;
#[cfg(all(test, unix))]
mod fifo_mutation_tests;
pub(crate) mod github_comments;
pub mod glob;
mod glob_edit_scope;
#[cfg(all(
    test,
    not(all(
        feature = "wasm-grammars",
        target_os = "windows",
        target_arch = "aarch64"
    ))
))]
mod grammar_tests;
pub mod grep;
#[cfg(test)]
mod grep_text_scope_tests;
pub mod hashline;
pub mod health_digest;
#[doc(hidden)]
pub mod history_access;
pub mod impact;
pub mod inline_symbol;
pub mod inspect;
#[cfg(test)]
mod inspect_boundary_tests;
pub mod list_checkpoints;
pub mod list_filters;
pub mod lsp_diagnostics;
pub mod lsp_find_references;
pub mod lsp_goto_definition;
pub mod lsp_hover;
pub mod lsp_inspect;
pub mod lsp_navigation;
pub mod lsp_prepare_rename;
pub mod lsp_rename;
#[cfg(test)]
mod meaning_query_tests;
pub mod memory_census;
pub mod move_file;
pub mod move_symbol;
mod multi_file;
#[cfg(test)]
mod multi_file_tests;
#[cfg(test)]
mod mutation_scan_tests;
mod patch_diagnostics;
pub mod policy_environment;
#[cfg(test)]
mod read_deny_embedding_tests;
#[cfg(test)]
mod text_target_tests;
pub use crate::grep_executor::multi_path;
#[cfg(test)]
mod os_metadata_tests;
pub mod outline;
#[cfg(test)]
mod outline_fetch_tests;
#[cfg(test)]
mod outline_parser_tests;
#[cfg(test)]
mod outline_storage_tests;
pub mod outside_grant_covers;
pub mod read;
pub(crate) mod read_manifest;
pub use read_manifest::with_host_read_exclusions;
pub mod restore_checkpoint;
#[cfg(test)]
pub(crate) mod rewrite_tests;
mod rollback_outcome;
pub mod safety_purge;
#[cfg(test)]
mod search_boundary_tests;
pub mod semantic_search;
pub mod shell_scan;
pub mod state;
pub mod status;
pub mod symbol_render;
pub mod tool_call;
pub mod trace_data;
pub mod trace_to;
pub mod trace_to_symbol;
pub mod trust_filter_project;
pub mod undo;
pub mod untrust_filter_project;
pub(crate) mod url_output;
pub(crate) mod url_resolution;
pub mod write;

fn include_tests_param(req: &crate::protocol::RawRequest) -> bool {
    req.params
        .get("includeTests")
        .or_else(|| req.params.get("include_tests"))
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
}

#[cfg(test)]
#[test]
fn include_tests_param_prefers_present_camel_case_key() {
    use serde_json::json;

    for (params, expected) in [
        (json!({}), false),
        (json!({"includeTests": false}), false),
        (json!({"include_tests": true}), true),
        (json!({"include_tests": false, "includeTests": true}), true),
        (json!({"include_tests": true, "includeTests": false}), false),
        (
            json!({"include_tests": true, "includeTests": "invalid"}),
            false,
        ),
        (json!({"include_tests": true, "includeTests": null}), false),
    ] {
        let mut req = params;
        req["id"] = json!("test");
        req["command"] = json!("outline");
        let req = serde_json::from_value(req).unwrap();
        assert_eq!(include_tests_param(&req), expected, "{:?}", req.params);
    }
}

/// Optional display facts that never enter a command's response.
#[doc(hidden)]
pub enum FilePageFailure<'a> {
    WriteDirectory,
    PatchParse,
    PatchMiss {
        path: &'a std::path::Path,
        failure_index: usize,
        hunk_index: usize,
        miss: crate::patch::apply::PatchMiss<'a>,
    },
}

type FilePageFailureReporter = fn(FilePageFailure<'_>);
static FILE_PAGE_FAILURE_REPORTER: std::sync::OnceLock<FilePageFailureReporter> =
    std::sync::OnceLock::new();

#[doc(hidden)]
pub fn register_file_page_failure_reporter(report: FilePageFailureReporter) {
    let _ = FILE_PAGE_FAILURE_REPORTER.set(report);
}

fn report_file_page_failure(failure: FilePageFailure<'_>) {
    if let Some(report) = FILE_PAGE_FAILURE_REPORTER.get() {
        report(failure);
    }
}
pub mod writes_census;
pub mod zoom;

#[cfg(test)]
mod opened_floor_read_tests;
#[cfg(test)]
mod project_control_tests;
#[cfg(test)]
mod search_permission_tests;
#[cfg(test)]
mod storage_floor_tests;
#[cfg(test)]
mod store_diet_tests;

#[cfg(test)]
mod callgraph_hidden_call_tests;
#[cfg(test)]
mod callgraph_session_dynamic_tests;
#[cfg(test)]
mod callgraph_session_fence_tests;
#[cfg(test)]
mod callgraph_session_latency_bench;
#[cfg(test)]
mod callgraph_side_copies_tests;
pub(crate) mod data_callgraph;
pub(crate) mod data_search;
#[cfg(test)]
mod idle_eviction_tests;
pub mod parent_query;
#[cfg(test)]
mod parent_query_tests;
mod unscanned_task;

pub(crate) mod document;
pub mod document_author;
#[doc(hidden)]
pub mod edit_approval;
mod edit_target;
#[cfg(all(test, target_os = "linux"))]
mod main_parity_capture;
