//! Handler for the `write` command: full file write with auto-backup.

use std::path::Path;

use aft_base::held_entry::HeldEntry;
use lsp_types::FileChangeType;

use crate::context::{edit_diagnostics::PostWriteFile, AppContext};
use crate::edit;
use crate::protocol::{RawRequest, Response};

use super::content_target::{dangling_symlink_error, language_link, validate_content_path};

/// Handle a `write` request.
///
/// Params:
///   - `file` (string, required) — target file path
///   - `content` (string, required) — content to write
///   - `create_dirs` (bool, optional, default true) — create parent dirs if missing
///
/// Returns: `{ file, created, syntax_valid?, backup_id? }`
pub fn handle_write(req: &RawRequest, ctx: &AppContext) -> Response {
    let op_id = crate::backup::new_op_id();
    let file = match req.params.get("file").and_then(|v| v.as_str()) {
        Some(f) => f,
        None => {
            return Response::error(
                &req.id,
                "invalid_request",
                "write: missing required param 'file'",
            );
        }
    };

    let content = match req.params.get("content").and_then(|v| v.as_str()) {
        Some(c) => c,
        None => {
            return Response::error(
                &req.id,
                "invalid_request",
                "write: missing required param 'content'",
            );
        }
    };

    if super::github_comments::is_github_resource_path(file) {
        return super::github_comments::handle_comment_write(req, ctx, file, content);
    }

    let create_dirs = req
        .params
        .get("create_dirs")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);

    let path = match validate_content_path(ctx, &req.id, Path::new(file)) {
        Ok(path) => path,
        Err(resp)
            if resp.data["code"] == "path_outside_root"
                && ctx.is_restricted_dangling_write_target(&req.id, Path::new(file)) =>
        {
            return dangling_symlink_error(&req.id, Path::new(file));
        }
        Err(resp) => return resp,
    };
    let link = language_link(ctx, Path::new(file), &path);
    let metadata = path.metadata();
    let existed = metadata.is_ok();
    if !existed {
        if let Err(error) = super::edit_target::check_new_target(&path) {
            return Response::from_error(&req.id, &error);
        }
    } else if metadata.as_ref().is_ok_and(|info| info.is_file()) {
        if let Err(error) = super::edit_target::check_plain_path(&path) {
            return Response::from_error(&req.id, &error);
        }
    }

    // Capture pre-write content when the file exists so we can detect no-op
    // writes (file content byte-identical to original) and emit honest
    // `no_op: true` for UIs. Used by diff metadata too when requested.
    // See GitHub #45.
    let (original_bytes, observation) = if existed {
        match edit::read_edit_bytes(path.as_path()) {
            Ok((content, observation)) => (content, observation),
            Err(error) => {
                if metadata.as_ref().is_ok_and(|info| info.is_dir()) {
                    super::report_file_page_failure(super::FilePageFailure::WriteDirectory);
                }
                crate::slog_warn!(
                    "write: failed to read existing file before diff for {}: {}",
                    file,
                    error
                );
                return Response::error(&req.id, "io_error", error.to_string());
            }
        }
    } else {
        (
            std::sync::Arc::<[u8]>::from([]),
            edit::EditObservation::missing(path.as_path()),
        )
    };
    if let Err(error) = super::edit_target::check_plain_operation(&path, &original_bytes) {
        return Response::from_error(&req.id, &error);
    }
    if let Err(error) = edit::text_target::require_text(path.as_path(), &original_bytes) {
        return Response::from_error(&req.id, &error);
    }
    let original = std::str::from_utf8(&original_bytes).ok();

    if let Err(response) = super::edit_approval::observe(&req.id, &path, &observation) {
        return response;
    }
    super::edit_approval::remember_targets([(Path::new(file), path.as_path())]);

    if edit::wants_preview(&req.params) {
        let mut result = serde_json::json!({
            "file": file,
            "created": !existed,
            "formatted": false,
        });
        if existed && original_bytes.as_ref() == content.as_bytes() {
            result["no_op"] = serde_json::json!(true);
        }
        if let Some(original) = original {
            super::edit_approval::attach_preview_diff(
                &mut result,
                &req.params,
                file,
                original,
                content,
            );
        }
        return Response::success(&req.id, result);
    }

    if existed && original_bytes.as_ref() == content.as_bytes() {
        return edit::no_change_response(&req.id);
    }

    let mut mutation = crate::runtime_drain::record_leaf_file_mutation(ctx, [path.as_path()]);

    // Auto-backup existing files before overwriting. For create-only writes,
    // record a tombstone so operation undo removes the created file.
    let backup_id = if existed {
        let backup = crate::backup::with_expected_content(content.as_bytes(), || {
            edit::auto_backup_observed(
                ctx,
                req.session(),
                path.as_path(),
                "write: pre-write backup",
                Some(&op_id),
                &observation,
            )
        });
        match backup {
            Ok(id) => id,
            Err(e) => {
                return Response::from_error(&req.id, &e);
            }
        }
    } else {
        let backup = crate::backup::with_expected_content(content.as_bytes(), || {
            ctx.backup().lock().snapshot_op_tombstone(
                req.session(),
                &op_id,
                path.as_path(),
                "write: file created by write",
            )
        });
        match backup {
            Ok(id) => id,
            Err(e) => return Response::error(&req.id, e.code(), e.to_string()),
        }
    };

    // Create parent directories if requested
    if create_dirs {
        if let Some(parent) = path.parent() {
            if !parent.exists() {
                if let Err(e) = HeldEntry::create_folders_above(path.as_path()) {
                    if !existed {
                        ctx.backup()
                            .lock()
                            .discard_operation_entries(req.session(), &op_id);
                    }
                    return Response::error(
                        &req.id,
                        "invalid_request",
                        format!("write: failed to create directories: {}", e),
                    );
                }
            }
        }
    }

    // Write, format, and validate via shared pipeline
    let tool_policy = &crate::sandbox_spawn::ToolLaunchPolicy::for_request(ctx);
    let written = edit::write_format_validate_bytes_observed(
        tool_policy,
        path.as_path(),
        content,
        edit::WriteConfig::for_target(&ctx.config()).with_language_of(link.as_deref()),
        &req.params,
        original,
        &observation,
    );
    let mut write_result = match written {
        Ok(r) => r,
        Err(e) => {
            ctx.backup()
                .lock()
                .discard_operation_entries(req.session(), &op_id);
            return Response::from_error(&req.id, &e);
        }
    };

    mutation.writes_finished();
    if write_result.rolled_back {
        // A write takes one snapshot of this path. Do not spend rollback's
        // cleanup allowance discovering unrelated stacks in the session.
        if let Err(error) = ctx
            .backup()
            .lock()
            .try_discard_latest_operation_entry_for_path(req.session(), &op_id, path.as_path())
        {
            return Response::error_with_data(
                &req.id,
                error.code(),
                format!(
                    "write: file was rolled back, but undo cleanup failed; its backup may still be in undo history: {error}"
                ),
                serde_json::json!({
                    "file": file,
                    "rolled_back": true,
                    "undo_cleanup_failed": true,
                    "backup_id": backup_id,
                }),
            );
        }
    }

    if let Some(final_content) = write_result.final_content(path.as_path()) {
        let config_change_type = if existed {
            FileChangeType::CHANGED
        } else {
            FileChangeType::CREATED
        };
        ctx.lsp_notify_watched_config_file(path.as_path(), config_change_type);
        write_result.lsp_outcome = ctx.lsp_post_write(
            PostWriteFile::new(&path, link.as_deref(), Path::new(file)),
            final_content,
            &req.params,
        );
    }

    log::debug!("write: {}", file);

    let mut result = serde_json::json!({
        "file": file,
        "created": !existed,
        "formatted": write_result.formatted,
    });

    if let Some(valid) = write_result.syntax_valid {
        result["syntax_valid"] = serde_json::json!(valid);
    }
    write_result.append_rollback_skipped_to(&mut result);
    if !existed {
        write_result.append_created_syntax_error_to(&mut result);
    } else if let Some(reason) = write_result.syntax_skipped_reason {
        result["syntax_skipped_reason"] = serde_json::json!(reason);
    }

    if let Some(ref reason) = write_result.format_skipped_reason {
        result["format_skipped_reason"] = serde_json::json!(reason);
    }

    if write_result.validate_requested {
        result["validation_errors"] = serde_json::json!(write_result.validation_errors);
    }
    if let Some(ref reason) = write_result.validate_skipped_reason {
        result["validate_skipped_reason"] = serde_json::json!(reason);
    }

    if let Some(ref id) = backup_id {
        result["backup_id"] = serde_json::json!(id);
    }
    edit::attach_backup_skipped_reason(
        &mut result,
        ctx,
        req.session(),
        &op_id,
        Some(path.as_path()),
    );

    write_result.append_lsp_diagnostics_to(&mut result);
    write_result.append_reformatted_excerpt_to(&mut result);

    // Read final on-disk content once for no_op detection + diff metadata.
    // Honest reporting: when the file existed AND the post-write content is
    // byte-identical to `original`, surface `no_op: true` so UIs can render
    // "wrote, but no net change" instead of a bare "File updated". See
    // GitHub #45.
    let rolled_back = write_result.rolled_back;
    let rollback_skipped = write_result.rollback_skipped_reason().is_some();
    let deleted = write_result.deleted_before_format();
    let unreadable = write_result.text_if_unreadable(content);
    let observed_content = write_result.final_content(path.as_path());
    let final_content = observed_content.unwrap_or(unreadable);
    if existed
        && !rollback_skipped
        && !deleted
        && original_bytes.as_ref() == final_content.as_bytes()
    {
        result["no_op"] = serde_json::json!(true);
    }

    if !rolled_back {
        crate::edit::report_file(
            &ctx.resolve_relative_path(Path::new(file)).to_string_lossy(),
            None,
            if existed { original } else { Some("") },
            observed_content,
            if existed { "modified" } else { "created" },
        );
    }
    if let Some(original) = original {
        edit::render_edit_diff(&mut result, &req.params, file, original, final_content);
    }
    Response::success(&req.id, result)
}

#[cfg(test)]
mod audit_regressions {
    use super::*;

    #[test]
    fn syntax_rollback_keeps_a_later_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollback.ts");
        let invalid = "const value = {;\n";
        let later = "const value = 2;\n";
        std::fs::write(&path, "const value = 1;\n").unwrap();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(dir.path().to_path_buf()),
                storage_dir: Some(dir.path().join("state")),
                format_on_edit: false,
                ..Default::default()
            },
        );
        let failed = serde_json::from_value(serde_json::json!({
            "id": "invalid", "command": "write", "file": path, "content": invalid,
        }))
        .unwrap();
        let hook_path = path.clone();
        let response =
            aft_engine::test_bridge::search_misc::edit::with_before_syntax_rollback_for_test(
                move || {
                    assert_eq!(std::fs::read_to_string(&hook_path).unwrap(), invalid);
                    std::fs::write(&hook_path, later).unwrap();
                },
                || handle_write(&failed, &ctx),
            );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), later);
        assert!(response.success, "{response:?}");
        assert_eq!(response.data["syntax_valid"], false);
        assert_eq!(response.data["rolled_back"], false);
        assert_eq!(response.data["rollback_skipped_reason"], "file_changed");
    }

    #[test]
    fn write_reports_one_validated_path_and_no_rolled_back_change() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("example.ts");
        std::fs::write(&path, "const value = 0;\n").unwrap();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root.clone()),
                storage_dir: Some(root.join("state")),
                format_on_edit: false,
                ..Default::default()
            },
        );
        let reports = |content: &str| {
            let req = serde_json::from_value(serde_json::json!({
                "id": "display", "command": "write", "file": "example.ts", "content": content,
            }))
            .unwrap();
            let (reply, files) =
                aft_engine::test_bridge::search_misc::edit::capture_reported_files_for_test(|| {
                    handle_write(&req, &ctx)
                });
            assert!(reply.success, "{reply:?}");
            assert!(reply.data["metadata"]["diff"].is_string(), "{reply:?}");
            files
        };
        let successful = reports("const value = 1;\n");
        let rolled_back = reports("const value = {;\n");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "const value = 1;\n"
        );
        assert_eq!(
            (successful, rolled_back),
            (
                vec![(path.to_string_lossy().into_owned(), "modified")],
                vec![]
            )
        );
    }

    #[test]
    fn backup_cancelled_rollback_restores_prior_success() {
        cancelled_rollback(RollbackCleanupSetup::Normal);
    }

    #[test]
    fn backup_cancelled_rollback_does_not_need_session_discovery() {
        cancelled_rollback(RollbackCleanupSetup::NoSessionDiscovery);
    }

    #[test]
    fn backup_cancelled_rollback_reports_cleanup_failure() {
        cancelled_rollback(RollbackCleanupSetup::DiskWriteFailure);
    }

    #[derive(Clone, Copy)]
    enum RollbackCleanupSetup {
        Normal,
        NoSessionDiscovery,
        DiskWriteFailure,
    }

    fn cancelled_rollback(setup: RollbackCleanupSetup) {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        for released in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("cancelled.ts");
            let original = "const value = 0;\n";
            let successful = "const value = 1;\n";
            std::fs::write(&path, original).unwrap();
            let ctx = Arc::new(crate::test_context(
                Box::new(crate::parser::TreeSitterProvider::new()),
                crate::config::Config {
                    format_on_edit: false,
                    ..Default::default()
                },
            ));
            ctx.backup()
                .lock()
                .set_storage_dir(dir.path().join("storage"));
            let first: RawRequest = serde_json::from_value(serde_json::json!({
                "id": "successful", "command": "write", "file": path, "content": successful,
            }))
            .unwrap();
            let first_response = handle_write(&first, &ctx);
            assert!(first_response.success, "{first_response:?}");
            let successful_backup_id = first_response.data["backup_id"].as_str().unwrap();
            ctx.backup().lock().record_post_mutation_states();
            if released {
                ctx.backup().lock().release_after_next_snapshot_for_tests();
            }
            let failed: RawRequest = serde_json::from_value(serde_json::json!({
                "id": "cancelled", "command": "write", "file": path, "content": "const value = {;\n", "validate": "full",
            })).unwrap();
            let cancellation = crate::executor::JobCancellation::new();
            let guard = crate::executor::install_job_cancellation(cancellation.clone());
            let observed = Arc::new(AtomicBool::new(false));
            let hook_observed = Arc::clone(&observed);
            let hook_ctx = Arc::clone(&ctx);
            let hook_path = path.clone();
            let response = edit::with_full_validation_start_hook(
                Box::new(move || {
                    // Cancel at the real post-write checker boundary, after syntax
                    // rollback restored the file but before backup discard runs.
                    assert_eq!(std::fs::read_to_string(&hook_path).unwrap(), successful);
                    assert_eq!(
                        hook_ctx.backup().lock().resident_entry_count(),
                        if released { 0 } else { 2 }
                    );
                    match setup {
                        RollbackCleanupSetup::Normal => {}
                        RollbackCleanupSetup::NoSessionDiscovery => {
                            // Rollback knows the one path written. An unavailable
                            // session-wide scan must not leave its backup in undo.
                            hook_ctx
                                .backup()
                                .lock()
                                .set_discovery_entry_limit_for_tests(0);
                        }
                        RollbackCleanupSetup::DiskWriteFailure => {
                            hook_ctx.backup().lock().fail_next_disk_write_for_tests()
                        }
                    }
                    cancellation.request_cancel();
                    assert!(crate::executor::current_job_cancelled());
                    hook_observed.store(true, Ordering::Relaxed);
                }),
                || handle_write(&failed, &ctx),
            );
            assert!(
                observed.load(Ordering::Relaxed),
                "post-write checker hook did not run"
            );
            assert!(
                crate::executor::current_job_cancelled(),
                "cleanup must not clear the caller's cancellation"
            );
            drop(guard);
            if matches!(setup, RollbackCleanupSetup::DiskWriteFailure) {
                assert!(!response.success, "{response:?}");
                assert_eq!(response.data["rolled_back"], true, "{response:?}");
                assert_eq!(response.data["undo_cleanup_failed"], true, "{response:?}");
                assert!(response.data["message"]
                    .as_str()
                    .unwrap()
                    .contains("injected backup disk write failure"));
                assert_eq!(std::fs::read_to_string(&path).unwrap(), successful);
                continue;
            }
            assert!(response.success, "{response:?}");
            assert_eq!(response.data["rolled_back"], true, "{response:?}");
            ctx.backup()
                .lock()
                .set_discovery_entry_limit_for_tests(usize::MAX);
            ctx.backup().lock().record_post_mutation_states();
            let restored = ctx
                .backup()
                .lock()
                .restore_last_operation(first.session())
                .unwrap();
            assert_eq!(restored.restored.len(), 1);
            assert_eq!(
                restored.restored[0].backup_id, successful_backup_id,
                "undo must select the successful write's backup, released={released}"
            );
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                original,
                "cancelled rollback must not leave its failed edit in undo"
            );
        }
    }

    #[test]
    fn backup_discard_after_session_release_keeps_previous_successful_undo() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollback.ts");
        let original = "const value = 0;\n";
        let successful = "const value = 1;\n";
        std::fs::write(&path, original).unwrap();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                format_on_edit: false,
                ..Default::default()
            },
        );
        ctx.backup()
            .lock()
            .set_storage_dir(dir.path().join("storage"));
        let request: RawRequest = serde_json::from_value(serde_json::json!({
            "id": "successful", "command": "write", "file": path, "content": successful,
        }))
        .unwrap();
        let response = handle_write(&request, &ctx);
        assert!(response.success, "{response:?}");
        ctx.backup().lock().record_post_mutation_states();
        ctx.backup().lock().release_after_next_snapshot_for_tests();

        let failed: RawRequest = serde_json::from_value(serde_json::json!({
            "id": "failed", "command": "write", "file": path, "content": "const value = {;\n",
        }))
        .unwrap();
        let response = handle_write(&failed, &ctx);
        assert!(response.success, "{response:?}");
        assert_eq!(response.data["rolled_back"], true, "{response:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), successful);
        ctx.backup().lock().record_post_mutation_states();
        ctx.backup()
            .lock()
            .restore_last_operation(request.session())
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            original,
            "undo must reverse the successful edit, not pop the rolled-back write"
        );
    }

    #[test]
    fn text_write_reuses_observed_backup_and_restores_exact_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("text.txt");
        let original = "caf\u{e9}\r\n".as_bytes();
        std::fs::write(&path, original).unwrap();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                format_on_edit: false,
                ..Default::default()
            },
        );
        aft_engine::test_bridge::search_misc::backup::reset_capture_read_count(&path);
        let request: RawRequest = serde_json::from_value(serde_json::json!({"id": "text-undo", "command": "write", "file": path, "content": "after"})).unwrap();
        let response = handle_write(&request, &ctx);
        assert!(response.success, "{response:?}");
        assert_eq!(std::fs::read(&path).unwrap(), b"after");
        // The backup reuses the bytes captured at read time on every platform.
        // Before reuse, the version check proves the file is unchanged: by stat
        // identity on Unix, and on Windows, where that token is unavailable, by
        // comparing the file's full bytes, which is not a capture read.
        assert_eq!(
            aft_engine::test_bridge::search_misc::backup::capture_read_count(&path),
            1
        );
        let mut store = ctx.backup().lock();
        let history = store.try_history(request.session(), &path).unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].content_bytes().unwrap().as_ref(), original);
        store.record_post_mutation_states();
        store.restore_last_operation(request.session()).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), original);
    }

    #[test]
    fn text_target_tests_refuse_truncating_binary_to_empty_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("binary.txt");
        std::fs::write(&path, [0xff, 0xfe]).unwrap();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                format_on_edit: false,
                ..Default::default()
            },
        );
        let request = serde_json::from_value(serde_json::json!({"id": "binary-write", "command": "write", "file": path, "content": ""})).unwrap();
        let response = handle_write(&request, &ctx);
        assert!(!response.success, "{:?}", response.data);
        assert_eq!(response.data["code"], "not_a_text_file");
        assert_eq!(std::fs::read(&path).unwrap(), [0xff, 0xfe]);
        assert!(response.data.get("diff").is_none());
    }
}
