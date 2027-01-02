use crate::checkpoint::{
    checkpoint_durability, CHECKPOINT_HYDRATED_NOTICE, CHECKPOINT_RESTART_NOTICE,
};
use crate::context::AppContext;
use crate::error::AftError;
use crate::protocol::{RawRequest, Response};
use std::path::PathBuf;

/// Handle the `restore_checkpoint` command: restore files from a named checkpoint.
///
/// Params: `name` (string, required), plus optional `file`/`files` restore scope.
/// Returns: `{ name, file_count, changed_count, paths, unchanged, created_at,
/// storage_path, durability }` on success, plus `pre_restore_checkpoint` when
/// a checkpoint keeps the overwritten content. `paths` lists every file written;
/// `unchanged` lists those that already matched the checkpoint, and
/// `changed_count` counts the rest. Naming a link also restores the file it led
/// to, if the checkpoint holds that file. A restore is all or nothing: if any file
/// cannot be written, the others are rolled back and the command fails naming it.
/// If the requested checkpoint is missing, mention possible loss during a restart
/// only when loading persisted checkpoints found none for this session.
pub fn handle_restore_checkpoint(req: &RawRequest, ctx: &AppContext) -> Response {
    super::history_access::with_access(req, ctx, "restore_checkpoint", || {
        match handle_restore_checkpoint_impl(req, ctx) {
            Ok(resp) | Err(resp) => resp,
        }
    })
}

fn handle_restore_checkpoint_impl(
    req: &RawRequest,
    ctx: &AppContext,
) -> Result<Response, Response> {
    let name = match req.params.get("name").and_then(|v| v.as_str()) {
        Some(n) => n,
        None => {
            return Ok(Response::error(
                &req.id,
                "invalid_request",
                "restore_checkpoint: missing required param 'name'",
            ));
        }
    };

    let requested_paths = requested_restore_paths(req, ctx)?;
    let approval = super::edit_approval::approved_restore();
    let checkpoint_paths = {
        let mut checkpoint_store = ctx.checkpoint().lock();
        checkpoint_store
            .file_paths(req.session(), name)
            .map_err(|error| {
                if approval.is_some() && matches!(error, AftError::CheckpointNotFound { .. }) {
                    return super::edit_approval::stale(&req.id);
                }
                checkpoint_not_found_response(
                    &req.id,
                    error,
                    checkpoint_store.session_is_empty(req.session()),
                )
            })?
    };
    let restore_paths = if let Some(requested_paths) = requested_paths {
        for path in &requested_paths {
            if !checkpoint_paths.contains(path) {
                if approval.is_some() {
                    return Err(super::edit_approval::stale(&req.id));
                }
                return Ok(Response::error(
                    &req.id,
                    "invalid_request",
                    format!(
                        "restore_checkpoint: requested path '{}' is not in checkpoint '{name}'",
                        path.display()
                    ),
                ));
            }
        }
        with_link_targets(req, ctx, name, requested_paths).map_err(|error| {
            if approval.is_some() && error.data["code"] == "checkpoint_not_found" {
                super::edit_approval::stale(&req.id)
            } else {
                error
            }
        })?
    } else {
        validate_restore_paths(&req.id, ctx, &checkpoint_paths)?
    };
    crate::concurrent_change::add_write_paths(restore_paths.iter().map(PathBuf::as_path));
    let restored_path_strings = restore_paths
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>();

    let _mutation = crate::runtime_drain::record_file_mutation(
        ctx,
        restore_paths.iter().map(|path| path.as_path()),
    );
    let restored = {
        let mut checkpoint = ctx.checkpoint().lock();
        if let Some((mut expected_paths, expected, shown)) = approval {
            let mut current = restore_paths.clone();
            expected_paths.sort();
            current.sort();
            if current != expected_paths {
                return Err(super::edit_approval::stale(&req.id));
            }
            match checkpoint.restore_validated_if_current(
                req.session(),
                name,
                &restore_paths,
                &expected,
                &|| shown.check_live(),
            ) {
                Ok(Some(info)) => Ok(info),
                Ok(None) | Err(AftError::FileChangedSinceRead { .. }) => {
                    return Err(super::edit_approval::stale(&req.id));
                }
                Err(error) => Err(error),
            }
        } else {
            checkpoint.restore_validated(req.session(), name, &restore_paths)
        }
    };
    match restored {
        Ok(info) => {
            let storage_path = info
                .storage_path
                .as_deref()
                .map(|path| path.display().to_string())
                .unwrap_or_default();
            let unchanged = info
                .unchanged
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>();
            let mut data = serde_json::json!({
                "name": info.name,
                "file_count": restore_paths.len(),
                "changed_count": restore_paths.len().saturating_sub(unchanged.len()),
                "paths": restored_path_strings,
                "unchanged": unchanged,
                "created_at": info.created_at,
                "storage_path": storage_path,
                "durability": checkpoint_durability(std::path::Path::new(&storage_path)),
            });
            if let Some(name) = info.pre_restore_checkpoint {
                data["pre_restore_checkpoint"] = name.into();
            }
            Ok(Response::success(&req.id, data))
        }
        Err(e) => Ok(Response::error(&req.id, e.code(), e.to_string())),
    }
}

pub(crate) fn requested_restore_paths(
    req: &RawRequest,
    ctx: &AppContext,
) -> Result<Option<Vec<PathBuf>>, Response> {
    let mut inputs = Vec::new();
    if let Some(file) = req.params.get("file") {
        let file = file
            .as_str()
            .filter(|path| !path.is_empty())
            .ok_or_else(|| {
                Response::error(
                    &req.id,
                    "invalid_request",
                    "restore_checkpoint: 'file' must be a non-empty string",
                )
            })?;
        inputs.push(PathBuf::from(file));
    }
    if let Some(files) = req.params.get("files") {
        let files = files.as_array().ok_or_else(|| {
            Response::error(
                &req.id,
                "invalid_request",
                "restore_checkpoint: 'files' must be an array of non-empty strings",
            )
        })?;
        for file in files {
            let file = file
                .as_str()
                .filter(|path| !path.is_empty())
                .ok_or_else(|| {
                    Response::error(
                        &req.id,
                        "invalid_request",
                        "restore_checkpoint: 'files' must be an array of non-empty strings",
                    )
                })?;
            inputs.push(PathBuf::from(file));
        }
    }

    if inputs.is_empty() {
        return Ok(None);
    }

    let mut validated = Vec::with_capacity(inputs.len());
    for path in inputs {
        let input = ctx.resolve_relative_path(&path);
        let path = ctx.validate_write_location(&req.id, &input)?;
        if !validated.contains(&path) {
            validated.push(path);
        }
    }
    Ok(Some(validated))
}

/// `requested`, and the files that the links among them led to when the
/// checkpoint `name` was made. Each added file is checked like a named one.
pub(crate) fn with_link_targets(
    req: &RawRequest,
    ctx: &AppContext,
    name: &str,
    mut requested: Vec<PathBuf>,
) -> Result<Vec<PathBuf>, Response> {
    // The checks below can take long, so they run without the store's lock.
    let targets = ctx
        .checkpoint()
        .lock()
        .saved_link_targets(req.session(), name, &requested)
        .map_err(|error| Response::error(&req.id, error.code(), error.to_string()))?;
    for target in targets {
        if !requested.contains(&target) {
            ctx.validate_write_location(&req.id, &target)?;
            requested.push(target);
        }
    }
    Ok(requested)
}

fn checkpoint_not_found_response(
    request_id: &str,
    error: AftError,
    session_is_empty: bool,
) -> Response {
    match error {
        AftError::CheckpointNotFound { name } => {
            let notice = if session_is_empty {
                CHECKPOINT_RESTART_NOTICE
            } else {
                CHECKPOINT_HYDRATED_NOTICE
            };
            Response::error(
                request_id,
                "checkpoint_not_found",
                format!("checkpoint not found: {name}; {notice}"),
            )
        }
        other => Response::error(request_id, other.code(), other.to_string()),
    }
}

fn validate_restore_paths(
    req_id: &str,
    ctx: &AppContext,
    file_paths: &[std::path::PathBuf],
) -> Result<Vec<std::path::PathBuf>, Response> {
    #[cfg(test)]
    super::undo::authorization_hook_for_test(req_id);
    for path in file_paths {
        // The restore writes to the stored keys themselves, so each must be
        // the absolute location the validator checks. A relative key would be
        // checked at the project root but written relative to the daemon's cwd.
        if !path.is_absolute() {
            return Err(Response::error(
                req_id,
                "invalid_checkpoint_key",
                format!(
                    "restore_checkpoint: stored checkpoint path '{}' is not absolute; nothing was restored",
                    path.display()
                ),
            ));
        }
        ctx.validate_write_location(req_id, path)?;
    }

    // Authorization must not replace the checkpoint key with a symlink target.
    // The restore writer removes a final-component symlink before materializing
    // the snapshot, so the stored location is both the lookup and write target.
    Ok(file_paths.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_review_opus_9_checkpoint_restore_probes_without_checkpoint_mutex() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("original.txt");
        let ctx = std::sync::Arc::new(crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config::default(),
        ));
        let req: RawRequest = serde_json::from_value(serde_json::json!({
            "id": "restore-lock", "command": "restore_checkpoint", "name": "before",
        }))
        .unwrap();
        std::fs::write(&path, b"before").unwrap();
        {
            let mut store = ctx.checkpoint().lock();
            store.set_storage_dir_for_harness(
                root.path().join("checkpoints"),
                crate::harness::Harness::Opencode,
            );
            store
                .create_for_files(req.session(), "before", vec![path.clone()])
                .unwrap();
        }
        std::fs::write(&path, b"after").unwrap();
        let checked = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let _hook = super::super::undo::install_authorization_hook_for_test(&req.id, {
            let ctx = ctx.clone();
            let checked = checked.clone();
            std::sync::Arc::new(move || {
                assert!(ctx.checkpoint().try_lock().is_some());
                checked.store(true, std::sync::atomic::Ordering::Relaxed);
            })
        });
        let response = handle_restore_checkpoint(&req, &ctx);
        assert!(response.success, "{response:?}");
        assert!(checked.load(std::sync::atomic::Ordering::Relaxed));
        assert_eq!(std::fs::read(path).unwrap(), b"before");
    }

    #[test]
    fn restore_checkpoint_preserves_content_that_undo_would_skip() {
        use crate::backup::BackupSkippedReason;

        let Some(root) = crate::upper_test_context::isolated_test_fixture(
            concat!(
                module_path!(),
                "::restore_checkpoint_preserves_content_that_undo_would_skip"
            ),
            |_, command| {
                command.env_remove("AFT_TEST_ALLOW_TEMP_BACKUPS");
            },
        ) else {
            return;
        };
        for reason in [
            BackupSkippedReason::TempPath,
            BackupSkippedReason::Disabled,
            BackupSkippedReason::TooLarge,
        ] {
            let file = root.join(format!("{}.txt", reason.as_str()));
            let ctx = crate::test_context(
                Box::new(crate::parser::TreeSitterProvider::new()),
                crate::config::Config::default(),
            );
            {
                let mut backup = ctx.backup().lock();
                backup.set_temp_path_policy_for_tests(reason == BackupSkippedReason::TempPath);
                let mut policy = backup.policy();
                match reason {
                    BackupSkippedReason::TempPath => {}
                    // A size limit of zero skips every backup, but Local history stays on.
                    BackupSkippedReason::Disabled => policy.max_file_size = Some(0),
                    BackupSkippedReason::TooLarge => policy.max_file_size = Some(3),
                }
                backup.set_policy(policy);
                assert_eq!(
                    backup.whole_tree_skip_reason(&root),
                    (reason != BackupSkippedReason::TooLarge).then_some(reason)
                );
            }
            let restore = |name| {
                let req = serde_json::from_value(serde_json::json!({
                    "id": "restore-skipped-undo", "command": "restore_checkpoint", "name": name,
                }))
                .unwrap();
                handle_restore_checkpoint(&req, &ctx)
            };
            std::fs::write(&file, b"old").unwrap();
            let create = serde_json::from_value(serde_json::json!({
                "id": "keep-old", "command": "checkpoint", "name": "before", "files": [file],
            }))
            .unwrap();
            let created = super::super::checkpoint::handle_checkpoint(&create, &ctx);
            assert!(created.success, "{reason:?}: {created:?}");
            std::fs::write(&file, b"newer").unwrap();
            let restored = restore("before");
            assert!(restored.success, "{reason:?}: {restored:?}");
            assert_eq!(std::fs::read(&file).unwrap(), b"old");
            let saved = restored.data["pre_restore_checkpoint"].as_str().unwrap();
            let recovered = restore(saved);
            assert!(recovered.success, "{reason:?}: {recovered:?}");
            assert_eq!(std::fs::read(&file).unwrap(), b"newer");
        }
    }
}
