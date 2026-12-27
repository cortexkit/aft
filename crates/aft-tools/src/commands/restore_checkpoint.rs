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
    match handle_restore_checkpoint_impl(req, ctx) {
        Ok(resp) | Err(resp) => resp,
    }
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
    let checkpoint_paths = {
        let mut checkpoint_store = ctx.checkpoint().lock();
        checkpoint_store
            .file_paths(req.session(), name)
            .map_err(|error| {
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
        with_link_targets(req, ctx, name, requested_paths)?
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
        // Undo takes the backup lock before the checkpoint lock as well.
        let backup = ctx.backup().lock();
        ctx.checkpoint()
            .lock()
            .restore_validated(req.session(), name, &restore_paths, &backup)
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
        use aft_engine::test_bridge::search_misc::BackupStoreTestExt as _;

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
        ctx.backup().lock().permit_temp_path_snapshots_for_test();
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
    fn restore_refuses_overwriting_a_file_past_the_undo_size_limit() {
        use aft_engine::test_bridge::search_misc::BackupStoreTestExt as _;

        let root = tempfile::tempdir().unwrap();
        let first = root.path().join("a.txt");
        let second = root.path().join("b.txt");
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config::default(),
        );
        let req: RawRequest = serde_json::from_value(serde_json::json!({
            "id": "restore-over-limit", "command": "restore_checkpoint", "name": "before",
        }))
        .unwrap();
        {
            let mut backup = ctx.backup().lock();
            backup.permit_temp_path_snapshots_for_test();
            let mut policy = backup.policy();
            policy.max_file_size = Some(5);
            backup.set_policy(policy);
        }
        for path in [&first, &second] {
            std::fs::write(path, b"old").unwrap();
        }
        ctx.checkpoint()
            .lock()
            .create_for_files(req.session(), "before", vec![first.clone(), second.clone()])
            .unwrap();
        std::fs::write(&first, b"new").unwrap();
        std::fs::write(&second, b"too large").unwrap();

        let response = handle_restore_checkpoint(&req, &ctx);
        assert!(!response.success, "{response:?}");
        assert_eq!(response.data["code"], "invalid_request");
        assert!(response.data["message"]
            .as_str()
            .unwrap()
            .contains("too_large"));
        assert_eq!(std::fs::read(&first).unwrap(), b"new");
        assert_eq!(std::fs::read(&second).unwrap(), b"too large");
        assert_eq!(
            ctx.checkpoint().lock().list(req.session()).unwrap().len(),
            1
        );
    }
}
