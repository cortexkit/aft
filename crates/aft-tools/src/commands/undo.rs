use crate::checkpoint::external_change_checkpoint_name;
use crate::context::AppContext;
use crate::error::AftError;
use crate::protocol::{RawRequest, Response};
use std::path::{Path, PathBuf};

#[cfg(test)]
#[path = "undo_interrupted_tests.rs"]
mod interrupted_tests;

#[cfg(test)]
#[path = "undo_concurrent_save_tests.rs"]
mod concurrent_save_tests;

#[cfg(test)]
#[path = "undo_checkpoint_limit_tests.rs"]
mod checkpoint_limit_tests;

#[cfg(test)]
mod audit_regressions {
    use super::*;

    #[test]
    fn edit_review_opus_9_undo_preview_probes_without_backup_mutex() {
        use aft_engine::test_bridge::search_misc::BackupStoreTestExt as _;

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file.txt");
        std::fs::write(&file, b"original").unwrap();
        let ctx = std::sync::Arc::new(crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config::default(),
        ));
        ctx.backup()
            .lock()
            .set_storage_dir(dir.path().join("backup"));
        let req: RawRequest = serde_json::from_value(serde_json::json!({
            "id": "preview-lock", "command": "undo_preview", "file": file,
        }))
        .unwrap();
        {
            let mut backup = ctx.backup().lock();
            backup.permit_temp_path_snapshots_for_test();
            backup.snapshot(req.session(), &file, "original").unwrap();
            assert_eq!(backup.try_history(req.session(), &file).unwrap().len(), 1);
        }
        let checked = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let _hook = install_authorization_hook_for_test(&req.id, {
            let ctx = ctx.clone();
            let checked = checked.clone();
            std::sync::Arc::new(move || {
                assert!(ctx.backup().try_lock().is_some());
                checked.store(true, std::sync::atomic::Ordering::Relaxed);
            })
        });
        let response = handle_undo_preview(&req, &ctx);
        assert!(response.success, "{response:?}");
        assert!(checked.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[test]
    fn undo_filepath_alias_restores_only_requested_file() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first.txt");
        let second = dir.path().join("second.txt");
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config::default(),
        );
        let request: RawRequest = serde_json::from_value(
            serde_json::json!({"id": "alias-undo", "command": "undo", "filePath": first}),
        )
        .unwrap();
        for path in [&first, &second] {
            std::fs::write(path, "before").unwrap();
            ctx.backup()
                .lock()
                .snapshot_with_op(request.session(), path, "before", Some("two-files"))
                .unwrap();
            std::fs::write(path, "after").unwrap();
        }
        ctx.backup().lock().record_post_mutation_states();
        let response = handle_undo(&request, &ctx);
        assert!(response.success, "{:?}", response.data);
        assert_eq!(std::fs::read_to_string(first).unwrap(), "before");
        assert_eq!(std::fs::read_to_string(second).unwrap(), "after");
    }

    #[test]
    fn undo_reports_an_external_rename_and_refuses_to_recreate_its_folder() {
        use aft_engine::test_bridge::search_misc::BackupStoreTestExt as _;
        use serde_json::json;

        for by_file in [false, true] {
            for rename_folder in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let root = dir.path().canonicalize().unwrap();
                let folder = root.join("old");
                let file = folder.join("file.txt");
                std::fs::create_dir(&folder).unwrap();
                std::fs::write(&file, "before").unwrap();
                let ctx = crate::test_context(
                    Box::new(crate::parser::TreeSitterProvider::new()),
                    crate::config::Config {
                        project_root: Some(root.clone()),
                        ..Default::default()
                    },
                );
                let mut params = json!({"id": "undo-missing", "command": "undo"});
                if by_file {
                    params["file"] = json!(file);
                }
                let request: RawRequest = serde_json::from_value(params).unwrap();
                {
                    let mut backup = ctx.backup().lock();
                    backup.permit_temp_path_snapshots_for_test();
                    backup
                        .snapshot_with_op(request.session(), &file, "before", Some("edit"))
                        .unwrap();
                    std::fs::write(&file, "after").unwrap();
                    backup.record_post_mutation_states();
                }

                let renamed = if rename_folder {
                    let renamed_folder = root.join("new");
                    std::fs::rename(&folder, &renamed_folder).unwrap();
                    renamed_folder.join("file.txt")
                } else {
                    let renamed_file = folder.join("renamed.txt");
                    std::fs::rename(&file, &renamed_file).unwrap();
                    renamed_file
                };

                let undo = handle_undo(&request, &ctx);
                assert_eq!(std::fs::read_to_string(&renamed).unwrap(), "after");
                if rename_folder {
                    assert!(!undo.success, "{undo:?}");
                    assert!(!folder.exists());
                    assert_eq!(undo.data["message"], format!(
                        "Undo stopped: {} and its folder are gone, so the file was probably moved or renamed. Nothing was changed.",
                        file.display()
                    ));
                    assert_eq!(
                        ctx.backup()
                            .lock()
                            .try_history(request.session(), &file)
                            .unwrap()
                            .len(),
                        1
                    );
                } else {
                    assert!(undo.success, "{undo:?}");
                    assert_eq!(std::fs::read_to_string(&file).unwrap(), "before");
                    let warning = format!(
                        "{} didn't exist any more; undo created it again. If it was renamed, the renamed file still has the newer content.",
                        file.display()
                    );
                    if by_file {
                        assert_eq!(undo.data["warning"], warning);
                    } else {
                        assert_eq!(undo.data["warnings"], json!([warning]));
                    }
                }
            }
        }
    }

    fn with_switched_undo_namespace(run: impl FnOnce(&AppContext, &Path, &Path)) {
        use aft_engine::test_bridge::search_misc::BackupStoreTestExt as _;

        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(project.path().to_owned()),
                ..Default::default()
            },
        );
        {
            let mut store = ctx.backup().lock();
            store.set_storage_dir_for_harness(
                storage.path().to_owned(),
                crate::harness::Harness::Pi,
            );
            store.permit_temp_path_snapshots_for_test();
        }
        run(
            &ctx,
            &project.path().join("edit.txt"),
            &project.path().join("other.txt"),
        );
    }

    fn record_skip(ctx: &AppContext, file: &Path) {
        ctx.backup().lock().record_skipped_without_snapshot(
            "same-session",
            file,
            "skipped-op",
            crate::backup::BackupSkippedReason::Disabled,
        );
    }

    fn save_edit(ctx: &AppContext, file: &Path) {
        std::fs::write(file, "before").unwrap();
        let mut store = ctx.backup().lock();
        assert!(store
            .snapshot_with_op("same-session", file, "before", Some("recorded-op"))
            .unwrap()
            .is_some());
        std::fs::write(file, "after").unwrap();
        store.record_post_mutation_states();
    }

    fn undo_request(command: &str, file: Option<&Path>) -> RawRequest {
        serde_json::from_value(serde_json::json!({
            "id": command, "command": command, "session_id": "same-session", "file": file,
        }))
        .unwrap()
    }

    #[test]
    fn undo_preview_reports_the_skip_after_another_namespace_writes() {
        use crate::backup::namespace::with_request_harness;

        for per_file in [false, true] {
            with_switched_undo_namespace(|ctx, file, _| {
                with_request_harness("pi", || {
                    save_edit(ctx, file);
                    record_skip(ctx, file);
                    std::fs::write(file, "unbacked change").unwrap();
                });
                with_request_harness("opencode", || save_edit(ctx, file));
                with_request_harness("pi", || {
                    let preview = handle_undo_preview(
                        &undo_request("undo_preview", per_file.then_some(file)),
                        ctx,
                    );
                    assert_eq!(preview.data["undo_unavailable"], true, "{preview:?}");
                    assert_eq!(preview.data["backup_skipped_reason"], "disabled");
                    let undo = handle_undo(&undo_request("undo", per_file.then_some(file)), ctx);
                    assert!(!undo.success, "{undo:?}");
                    assert_eq!(undo.data["backup_skipped_reason"], "disabled");
                    assert_eq!(std::fs::read_to_string(file).unwrap(), "after");
                });
            });
        }
    }

    #[test]
    fn undo_preview_and_undo_choose_newer_disk_history_over_a_skip() {
        use crate::backup::namespace::with_request_harness;

        for per_file in [false, true] {
            with_switched_undo_namespace(|ctx, file, other| {
                with_request_harness("pi", || {
                    record_skip(ctx, file);
                    save_edit(ctx, file);
                });
                with_request_harness("opencode", || save_edit(ctx, other));
                with_request_harness("pi", || {
                    let preview = handle_undo_preview(
                        &undo_request("undo_preview", per_file.then_some(file)),
                        ctx,
                    );
                    let undo = handle_undo(&undo_request("undo", per_file.then_some(file)), ctx);
                    assert!(preview.success && undo.success, "{preview:?}; {undo:?}");
                    assert_eq!(
                        preview.data["paths"],
                        serde_json::json!([std::fs::canonicalize(file).unwrap()])
                    );
                    assert_eq!(std::fs::read_to_string(file).unwrap(), "before");
                    assert_eq!(std::fs::read_to_string(other).unwrap(), "after");
                });
            });
        }
    }
}

/// Save `paths` as one session-scoped checkpoint. Every file must make it
/// in; a partial checkpoint would let undo overwrite the file left out.
/// `evicted` gets the names of the older checkpoints that went for it.
fn save_external_change(
    ctx: &AppContext,
    session: &str,
    paths: &[PathBuf],
    evicted: &mut Vec<String>,
) -> Result<String, AftError> {
    let name = external_change_checkpoint_name(paths);
    let info = ctx
        .checkpoint()
        .lock()
        .create_before_undo(session, &name, paths.to_vec())?;
    evicted.extend(info.evicted);
    if let Some((path, error)) = info.skipped.first() {
        return Err(AftError::IoError {
            path: path.display().to_string(),
            message: format!(
                "undo refused: the file changed outside AFT and could not be saved to a \
                 checkpoint before the restore: {error}"
            ),
        });
    }
    Ok(name)
}

/// Why there is nothing to restore for an edit that an older version made
/// through a link: it saved the link instead of the text.
const ONLY_A_LINK: &str = "link_only";
const ONLY_A_LINK_SAVED: &str =
    "an older version of AFT made it through a link and saved only the link, not the text";

/// Check the location whose newest undo step the caller means with `named`,
/// which was checked already. An edit through a link is saved for the file the
/// link leads to, so undoing it writes there.
fn step_location(ctx: &AppContext, req: &RawRequest, named: PathBuf) -> Result<PathBuf, Response> {
    let step = ctx
        .backup()
        .lock()
        .newest_step_path(req.session(), &named)
        .map_err(|error| Response::error(&req.id, error.code(), error.to_string()))?;
    if step == named {
        return Ok(named);
    }
    ctx.validate_write_location(&req.id, &step)
}

/// How many times an operation undo re-plans after the operation changed
/// while its authorization was pending, before refusing.
const MAX_UNDO_PLAN_ATTEMPTS: usize = 3;

/// Authorize stored backup keys that an operation undo will write or remove.
///
/// Stored keys are just as untrusted as explicit tool arguments: authority
/// may have changed since the snapshot was taken. The restore works on the
/// stored keys themselves, so each must already be the absolute location the
/// validator checks; a relative one would be checked at the project root but
/// written relative to the daemon's working directory.
fn authorize_stored_keys(
    ctx: &AppContext,
    req_id: &str,
    paths: &[PathBuf],
) -> Result<(), Response> {
    #[cfg(test)]
    authorization_hook_for_test(req_id);
    for path in paths {
        if !path.is_absolute() {
            return Err(Response::error(
                req_id,
                "invalid_backup_key",
                format!(
                    "undo: stored backup path '{}' is not absolute; nothing was restored",
                    path.display()
                ),
            ));
        }
        ctx.validate_write_location(req_id, path)?;
    }
    Ok(())
}

/// A test hook run at the start of each authorization pass of the request
/// with this id, used to block an authorization or to change the backups
/// while one is pending.
#[cfg(test)]
type AuthorizationHook = std::sync::Arc<dyn Fn() + Send + Sync>;

#[cfg(test)]
static AUTHORIZATION_HOOKS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, AuthorizationHook>>,
> = std::sync::LazyLock::new(Default::default);

/// Install `hook` for the request with this id until the returned guard is
/// dropped.
#[cfg(test)]
pub(crate) fn install_authorization_hook_for_test(
    req_id: &str,
    hook: AuthorizationHook,
) -> impl Drop {
    struct Remove(String);
    impl Drop for Remove {
        fn drop(&mut self) {
            AUTHORIZATION_HOOKS.lock().unwrap().remove(&self.0);
        }
    }
    AUTHORIZATION_HOOKS
        .lock()
        .unwrap()
        .insert(req_id.to_string(), hook);
    Remove(req_id.to_string())
}

#[cfg(test)]
pub(super) fn authorization_hook_for_test(req_id: &str) {
    // Released before the hook runs: a hook that blocks must not stop other
    // requests from looking up their own.
    let hook = AUTHORIZATION_HOOKS.lock().unwrap().get(req_id).cloned();
    if let Some(hook) = hook {
        hook();
    }
}

/// Handle the `undo` command: restore the latest operation, or one file when requested.
///
/// Params: `file` (string, optional) — path to a single file to undo.
/// Returns: `{ path, backup_id }` on success, or `no_undo_history` error. When
/// the file had changed outside AFT, its content is first saved as a
/// checkpoint, named in `external_change_checkpoint` and in `warning`. If an
/// older checkpoint went for it, `evicted` names that one, also when the undo
/// then failed.
///
/// Authorization can run bounded filesystem probes or return a request for user
/// approval. Keep those probes outside the backup store and stack locks so
/// other edits and undos do not queue behind them. An operation undo plans under the locks,
/// releases them, authorizes the plan, then restores only if the plan is
/// still current, planning again (a bounded number of times) if not.
pub fn handle_undo(req: &RawRequest, ctx: &AppContext) -> Response {
    super::history_access::with_access(req, ctx, "undo", || {
        let mut evicted = Vec::new();
        let mut response = undo(req, ctx, &mut evicted);
        if !evicted.is_empty() {
            response.data["evicted"] = serde_json::json!(evicted);
        }
        response
    })
}

fn undo(req: &RawRequest, ctx: &AppContext, evicted: &mut Vec<String>) -> Response {
    use super::edit_approval::{self, UndoSelection};
    let session = req.session();
    let mut save = |paths: &[PathBuf]| save_external_change(ctx, session, paths, evicted);
    let (approval, shown) = edit_approval::approved_undo().map_or_else(
        || (None, Default::default()),
        |(selection, shown)| (Some(selection), shown),
    );
    let saved_matches =
        |path: &Path, entry: &crate::backup::BackupEntry| shown.saved_matches(path, entry);

    let Some(file) = req
        .params
        .get("file")
        .or_else(|| req.params.get("filePath"))
        .and_then(|v| v.as_str())
    else {
        if let Some(response) = skipped_undo(req, &mut ctx.backup().lock(), None, approval.as_ref())
        {
            return response;
        }
        let mut without_text = Vec::new();
        for _ in 0..MAX_UNDO_PLAN_ATTEMPTS {
            let plan = {
                let mut backup = ctx.backup().lock();
                let plan = backup.plan_last_operation(session);
                if let Some(UndoSelection::Backups(expected)) = &approval {
                    match &plan {
                        Ok(plan) if expected.matches_plan(plan) => {}
                        Ok(_) | Err(crate::error::AftError::NoUndoHistory { .. }) => {
                            return edit_approval::stale(&req.id);
                        }
                        Err(_) => {}
                    }
                    plan.map(Some)
                } else {
                    plan.and_then(|plan| backup.drop_link_steps(session, plan, &mut without_text))
                }
            };
            let plan = match plan {
                Ok(Some(plan)) => plan,
                Ok(None) => return backup_skipped_response(req, ONLY_A_LINK),
                Err(e) => return Response::error(&req.id, e.code(), e.to_string()),
            };
            if let Err(response) = authorize_stored_keys(ctx, &req.id, &plan.touched) {
                return response;
            }
            crate::concurrent_change::add_write_paths(plan.touched.iter().map(PathBuf::as_path));
            let _mutation = crate::runtime_drain::record_file_mutation(
                ctx,
                plan.touched.iter().map(|path| path.as_path()),
            );
            let restored = {
                let mut backup = ctx.backup().lock();
                if approval.is_some() {
                    backup.restore_approved_operation(
                        session,
                        &plan,
                        &mut without_text,
                        &mut save,
                        shown.live.clone(),
                        &saved_matches,
                    )
                } else {
                    backup.restore_planned_operation(session, &plan, &mut save)
                }
            };
            match restored {
                // The operation changed while it was being authorized: that
                // decision was about something else, so plan and ask again.
                // After a step without text was dropped, though, a new plan
                // could be for an earlier operation.
                Ok(None) if without_text.is_empty() && approval.is_some() => {
                    return edit_approval::stale(&req.id)
                }
                Ok(None) if without_text.is_empty() => continue,
                Ok(None) => return backup_skipped_response(req, ONLY_A_LINK),
                Ok(Some(mut operation)) => {
                    operation.warnings.extend(without_text.iter().map(|path| {
                        format!(
                            "{}: undo unavailable for this change: {ONLY_A_LINK_SAVED}",
                            path.display()
                        )
                    }));
                    return operation_response(req, operation);
                }
                Err(crate::error::AftError::FileChangedSinceRead { .. }) if approval.is_some() => {
                    return edit_approval::stale(&req.id);
                }
                Err(e) => return Response::error(&req.id, e.code(), e.to_string()),
            }
        }
        return Response::error_with_data(
            &req.id,
            "undo_plan_changed",
            format!(
                "undo: the latest operation kept changing while its permission was being checked ({MAX_UNDO_PLAN_ATTEMPTS} attempts); nothing was restored. Retry the undo."
            ),
            serde_json::json!({"retryable": true}),
        );
    };

    // Resolve relative paths against the bound project root BEFORE validation so
    // the backup key matches the path the mutating tool recorded. A relative path
    // passed straight to `canonicalize_key` would be joined against the daemon's
    // cwd, missing the stack and reporting a false `no_undo_history`.
    let input = ctx.resolve_relative_path(Path::new(file));
    let resolved = match ctx
        .validate_write_location(&req.id, &input)
        .and_then(|path| step_location(ctx, req, path))
    {
        Ok(path) => crate::backup::keys::path_on_disk(&path),
        Err(resp) => return resp,
    };

    let mut backup = ctx.backup().lock();
    if let Some(response) = skipped_undo(
        req,
        &mut backup,
        Some(resolved.as_path()),
        approval.as_ref(),
    ) {
        return response;
    }
    if approval.is_none() {
        match backup.drop_link_step(session, &resolved) {
            Ok(false) => {}
            Ok(true) => return backup_skipped_response(req, ONLY_A_LINK),
            Err(e) => return Response::error(&req.id, e.code(), e.to_string()),
        }
    }

    let _mutation = crate::runtime_drain::record_file_mutation(ctx, [resolved.as_path()]);
    let restored = if let Some(UndoSelection::Backups(expected)) = approval {
        use crate::backup::ApprovedFileUndo;
        match backup.restore_approved_file(
            session,
            &resolved,
            &expected,
            &mut save,
            shown.live.clone(),
            &saved_matches,
        ) {
            Ok(ApprovedFileUndo::Stale) => return edit_approval::stale(&req.id),
            Ok(ApprovedFileUndo::OnlyLink) => return backup_skipped_response(req, ONLY_A_LINK),
            Ok(ApprovedFileUndo::Restored(restored)) => Ok(*restored),
            Err(crate::error::AftError::FileChangedSinceRead { .. }) => {
                return edit_approval::stale(&req.id)
            }
            Err(error) => Err(error),
        }
    } else {
        backup.restore_latest_detailed(session, &resolved, &mut save)
    };
    match restored {
        Ok(restored) => {
            let mut result = serde_json::json!({
                "path": file,
                "backup_id": restored.entry.backup_id,
            });
            if let Some(w) = restored.warning {
                result["warning"] = serde_json::Value::String(w);
            }
            if let Some(checkpoint) = restored.external_change_checkpoint {
                result["external_change_checkpoint"] = serde_json::Value::String(checkpoint);
            }
            Response::success(&req.id, result)
        }
        Err(e) => Response::error(&req.id, e.code(), e.to_string()),
    }
}

fn skipped_undo(
    req: &RawRequest,
    backup: &mut crate::backup::BackupStore,
    path: Option<&Path>,
    approval: Option<&super::edit_approval::UndoSelection>,
) -> Option<Response> {
    use super::edit_approval::{self, UndoSelection};
    let session = req.session();
    let reason = match approval {
        None => backup.take_latest_skipped_reason_for_undo(session, path)?,
        Some(UndoSelection::Skipped(approved)) => {
            let Some(reason) =
                backup.take_skipped_undo_if(session, path, |current| current == *approved)
            else {
                return Some(edit_approval::stale(&req.id));
            };
            reason
        }
        Some(UndoSelection::Backups(_)) => {
            backup.preview_skipped_undo(session, path)?;
            return Some(edit_approval::stale(&req.id));
        }
    };
    Some(backup_skipped_response(req, reason.as_str()))
}

fn operation_response(req: &RawRequest, operation: crate::backup::RestoredOperation) -> Response {
    let mut result = serde_json::json!({
        "operation": true,
        "op_id": operation.op_id,
        "restored_count": operation.restored.len(),
        "restored": operation.restored.into_iter().map(|file| {
            let mut restored = serde_json::json!({
                "path": file.path.display().to_string(),
                "backup_id": file.backup_id,
            });
            if let Some(checkpoint) = file.external_change_checkpoint {
                restored["external_change_checkpoint"] =
                    serde_json::Value::String(checkpoint);
            }
            restored
        }).collect::<Vec<_>>(),
        "warnings": operation.warnings,
    });
    if let Some(checkpoint) = operation.external_change_checkpoint {
        result["external_change_checkpoint"] = serde_json::Value::String(checkpoint);
    }
    Response::success(&req.id, result)
}

fn backup_skipped_response(req: &RawRequest, reason: &str) -> Response {
    Response::error_with_data(
        &req.id,
        "no_undo_history",
        if reason == ONLY_A_LINK {
            format!("undo is unavailable for this change: {ONLY_A_LINK_SAVED}")
        } else {
            format!(
                "undo is unavailable for this change because its backup snapshot was skipped ({reason})"
            )
        },
        serde_json::json!({ "backup_skipped_reason": reason }),
    )
}

fn undo_unavailable_preview(req: &RawRequest, paths: &[PathBuf], reason: &str) -> Response {
    Response::success(
        &req.id,
        serde_json::json!({
            "paths": paths.iter().map(|path| path.display().to_string()).collect::<Vec<_>>(),
            "count": paths.len(),
            "backup_skipped_reason": reason,
            "undo_unavailable": true,
        }),
    )
}

/// Handle the `undo_preview` command: return paths the next undo would touch without restoring.
///
/// Params: `file`/`filePath` (string, optional) — when provided, previews that per-file stack;
/// otherwise previews the most recent operation in the session.
/// Returns: `{ paths, count }` on success, or `no_undo_history` error.
pub fn handle_undo_preview(req: &RawRequest, ctx: &AppContext) -> Response {
    super::history_access::with_access(req, ctx, "undo_preview", || undo_preview(req, ctx))
}

fn undo_preview(req: &RawRequest, ctx: &AppContext) -> Response {
    let path = match req
        .params
        .get("file")
        .or_else(|| req.params.get("filePath"))
        .and_then(|v| v.as_str())
    {
        Some(file) => {
            let input = ctx.resolve_relative_path(Path::new(file));
            #[cfg(test)]
            authorization_hook_for_test(&req.id);
            match ctx
                .validate_write_location(&req.id, &input)
                .and_then(|path| step_location(ctx, req, path))
            {
                Ok(path) => Some(path),
                Err(response) => return response,
            }
        }
        None => None,
    };

    let backup = ctx.backup().lock();
    use super::edit_approval::{self, Baseline, UndoSelection};
    if let Some((id, reason)) = backup.preview_skipped_undo(req.session(), path.as_deref()) {
        edit_approval::record_history(Baseline::Undo(
            path.iter().cloned().collect(),
            UndoSelection::Skipped(id),
            Default::default(),
        ));
        return undo_unavailable_preview(req, path.as_slice(), reason.as_str());
    }

    let preview = path
        .as_deref()
        .map(|path| {
            backup
                .preview_latest_head(req.session(), path)
                .map_err(|error| Response::error(&req.id, error.code(), error.to_string()))
        })
        .unwrap_or_else(|| {
            backup
                .preview_last_operation_heads(req.session())
                .map_err(|error| Response::error(&req.id, error.code(), error.to_string()))
        });
    let selection = match preview {
        Ok(selection) => selection,
        Err(response) => return response,
    };
    let paths: Vec<_> = selection.files.iter().map(|(key, _)| key.clone()).collect();
    let only_links = paths.iter().all(|path| {
        backup
            .newest_step_is_only_a_link(req.session(), path)
            .unwrap_or(false)
    });
    drop(backup);

    let mut response = if only_links {
        undo_unavailable_preview(req, &paths, ONLY_A_LINK)
    } else {
        Response::success(
            &req.id,
            serde_json::json!({
                "paths": paths.iter().map(|path| path.display().to_string()).collect::<Vec<_>>(),
                "count": paths.len(),
            }),
        )
    };
    if edit_approval::previewing() {
        let shown = if only_links {
            Default::default()
        } else {
            if let Err(refusal) = authorize_stored_keys(ctx, &req.id, &paths) {
                return refusal;
            }
            edit_approval::history::undo(req, ctx, &selection, &mut response.data)
        };
        edit_approval::record_history(Baseline::Undo(
            paths,
            UndoSelection::Backups(selection),
            shown,
        ));
    }
    response
}
