#[cfg(not(feature = "test-hooks"))]
compile_error!("the integration test suite requires --features test-hooks");

#[path = "../helpers/context_storage.rs"]
mod context_storage;
mod context_storage_test;
#[path = "../helpers/subc_fake.rs"]
mod subc_fake;

#[path = "../helpers/mod.rs"]
mod test_helpers;

#[cfg(all(feature = "test-hooks", feature = "wasm-grammars"))]
mod grammar_loader_test;
mod helpers;
#[cfg(feature = "wasm-grammars")]
mod systemverilog_outline_test;

mod aft_pipe_release_test;
mod aft_search_contract_test;
mod apply_patch_leaf_test;
mod ast_commands_test;
mod backups_dual_write_test;
mod bash_background_persistence_test;
mod bash_background_test;
mod bash_compress_extras_test;
mod bash_compress_test;
mod bash_db_hints_test;
mod bash_drain_completions_test;
mod bash_exit_status_test;
mod bash_foreground_background_architecture_test;
mod bash_orchestrate_test;
mod bash_permissions_test;
mod bash_pty_test;
mod bash_reply_timing_contract_test;
mod bash_rewrite_differential_test;
mod bash_rewrite_test;
mod bash_structured_output_test;
mod bash_tasks_dual_write_test;
mod bash_tasks_retention_test;
mod bash_test;
mod bash_token_count_test;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod bash_unsafe_kill_lookup_test;
mod bash_watch_test;
#[cfg(windows)]
mod bash_windows_test;
mod cache_root_doctor_test;
mod callgraph_restart_reuse_test;
mod callgraph_test;
mod checkpoint_metadata_test;
mod clean_local_model_test;
mod cli_help_test;
mod cli_ort_exit_test;
mod commands_test;
mod compress_cli_commands_test;
mod compress_filters_test;
mod compress_output_shape_test;
mod compression_events_test;
mod config_parity_test;
mod configure_test;
mod conflicts_discovery_test;
mod cortexkit_agent_workspace_test;
mod cortexkit_data_policy_test;
mod crash_diagnostics;
mod created_file_syntax_test;
mod cuda_test;
mod db_migration_race_test;
mod db_read_fallback_test;
#[cfg(target_os = "macos")]
mod privacy_spawn_test;
mod remote_shell_test;
// Stands in shell scripts for Apple's developer-tools launcher.
#[cfg(unix)]
mod developer_tools_git_test;
#[cfg(debug_assertions)]
mod doctor_conformance;
mod document_tools_test;
// Syscall census of store durability; uses dyld interposition, so macOS only.
#[cfg(target_os = "macos")]
mod durability_census_test;
// The durable-restart matrix SIGKILLs a child publisher at each failpoint; the
// kill primitive and the parked-child protocol are POSIX-only.
#[cfg(unix)]
mod edit_append_test;
mod edit_line_endings_test;
mod edit_match_test;
mod edit_registration_test;
mod edit_test;
mod effective_path_cache_test;
mod error_path_test;
#[cfg(unix)]
mod executable_replacement_test;
mod executable_warm_test;
mod exported_boost_test;
mod extract_function_test;
mod extract_tokens_test;
#[cfg(unix)]
mod format_outside_root_test;
mod format_test;
mod fs_lock_audit_test;
mod github_comment_write;
mod github_read_cache_attachment;
mod github_read_persistence;
mod github_read_render_transport;
mod github_read_restriction_responsiveness;
mod github_read_routing;
mod grep_glob_multi_path_test;
mod grep_glob_test;
mod harness_semantic_default_test;
mod honest_failures_test;
mod inline_symbol_test;
mod inspect_command_test;
mod inspect_cycles_binary_test;
mod inspect_dead_code_test;
mod inspect_duplicates_test;
mod inspect_engine_test;
mod inspect_metrics_test;
mod inspect_oxc_engine_test;
mod inspect_tier2_reuse_test;
mod inspect_todos_test;
mod inspect_tsconfig_membership_test;
mod inspect_unused_exports_test;
mod is_semantic_indexed_extension_test;
// Edits that used to leave Python with an IndentationError while reporting success
// (issue #824).
mod issue_824_edit_indentation_test;
mod issue_827_repro_test;
#[cfg(target_os = "linux")]
mod landlock_storage_test;
mod lexical_score_test;
#[cfg(target_os = "linux")]
mod linux_allocator_mode_test;
#[cfg(feature = "test-hooks")]
mod local_history_boundary_test;
#[cfg(unix)]
mod local_secret_ssh_agent_test;
mod locks_test;
mod log_ctx_test;
mod login_files_test;
mod lsp_commands_test;
mod lsp_diagnostics_test;
mod lsp_document_test;
mod lsp_hints_test;
mod lsp_inspect_test;
mod lsp_manager_test;
mod lsp_rename_test;
#[cfg(target_os = "macos")]
mod mac_app_pictures_test;
mod markdown_test;
mod metal_test;
mod move_file_test;
mod move_symbol_test;
mod nix_test;
mod objc_test;
mod outline_files_mode_test;
mod outline_languages_test;
mod outline_zoom_test;
mod parser_audit_fixes_test;
mod parser_test;
mod pascal_test;
mod powershell_refusal_test;
mod preview_diff_test;
mod profile_memory_test;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod program_door_test;
mod protocol_test;
mod quarto_test;
mod query_shape_test;
mod r_test;
mod read_deny_tools_test;
mod read_freshness_test;
mod relative_path_root_test;
mod repeat_breaker_test;
mod request_watcher_pending_test;
mod revision_reads_test;
mod rollback_safety_test;
mod safety_test;
mod sandbox_native_test;
mod score_floor_drop_test;
mod search_index_warm_restart_test;
mod security_test;
mod semantic_migration_test;
mod shared_db_call_ledger_test;
mod shared_db_contention_test;
mod shared_index_scope_test;
mod shell_env_provider_test;
mod shipped_aft_broker_test;
mod stage_card_floor_test;
mod stale_storage_test;
mod standalone_search_deferred_test;
mod state_commands_test;
mod status_bar_text_test;
mod status_compression_test;
mod status_disk_scope_test;
mod status_memory_test;
mod subc_bridge_test;
#[cfg(unix)]
mod subc_detach_test;
mod subc_display_test;
mod subc_format_test;
#[cfg(unix)]
mod subc_launch_nonce_test;
mod subc_plumbing_drift_test;
#[cfg(target_os = "linux")]
mod subc_registration_real_test;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod subc_registration_test;
#[cfg(target_os = "linux")]
mod subc_settings_real_test;
mod subc_storm_test;
mod subc_translate_test;
mod symbol_cache_persist_test;
mod toml_test;
mod tool_call_parity_test;
mod tool_call_preview_test;
mod tool_disabled_test;
mod tool_output_cap_test;
mod trace_to_symbol_test;
#[cfg(unix)]
mod typescript_native_lsp_test;
mod undo_path_lifecycle_test;
mod upgrade_undo_test;
mod url_fetch_test;
mod vue_test;
#[cfg(windows)]
mod windows_mxc;
mod worker_session_test;
