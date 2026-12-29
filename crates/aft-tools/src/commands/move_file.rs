//! Handler for the `move_file` command: rename/move a file with backup.

use std::fs;
use std::path::{Path, PathBuf};

use aft_base::held_entry::HeldEntry;
use lsp_types::FileChangeType;

use super::delete_tree::EntryVersion;
use crate::context::AppContext;
use crate::edit;
use crate::edit::case_rename::is_case_only_alias;
use crate::edit::case_rename::rename_noreplace;
use crate::edit::guarded::{remove_seen, ReplaceError};
use crate::edit::mutation::Version;
use crate::protocol::{RawRequest, Response};

/// Handle a `move_file` request.
///
/// Params:
///   - `file` (string, required) — source file path
///   - `destination` (string, required) — destination file path
///
/// Returns: `{ file, destination, moved, backup_id }`
pub fn handle_move_file(req: &RawRequest, ctx: &AppContext) -> Response {
    let op_id = crate::backup::new_op_id();
    let file = match req.params.get("file").and_then(|v| v.as_str()) {
        Some(f) => f,
        None => {
            return Response::error(
                &req.id,
                "invalid_request",
                "move_file: missing required param 'file'",
            );
        }
    };

    let destination = match req.params.get("destination").and_then(|v| v.as_str()) {
        Some(d) => d,
        None => {
            return Response::error(
                &req.id,
                "invalid_request",
                "move_file: missing required param 'destination'",
            );
        }
    };

    let src_path = match ctx.validate_write_location(&req.id, Path::new(file)) {
        Ok(path) => path,
        Err(resp) => return resp,
    };
    let dst_path = match ctx.validate_write_location(&req.id, Path::new(destination)) {
        Ok(path) => path,
        Err(resp) => return resp,
    };

    let source_metadata = match std::fs::symlink_metadata(&src_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // When the source is missing AND the destination already exists, the
            // most likely cause is that this rename was already done earlier in
            // the session (or by another process). Surfacing this distinction
            // saves the agent a round-trip to discover it via `ls` or stat.
            if std::fs::symlink_metadata(&dst_path).is_ok() {
                let hint =
                    aft_base::tool_gate::reply_hint("read", " Verify with `read` before retrying.");
                return Response::error(
                    &req.id,
                    "file_not_found",
                    format!(
                        "move_file: source file not found: {}. Destination '{}' already exists \
                         — was this file already moved earlier?{hint}",
                        file, destination
                    ),
                );
            }
            return Response::error(
                &req.id,
                "file_not_found",
                format!("move_file: source file not found: {}", file),
            );
        }
        Err(error) => {
            return Response::error(
                &req.id,
                "io_error",
                format!("move_file: failed to stat source file: {}", error),
            );
        }
    };

    if source_metadata.is_dir() {
        return Response::error(
            &req.id,
            "invalid_request",
            format!("'{}' is a folder, and this tool moves single files only. Rename a folder with `mv` in the shell. AFT can't undo that.", file),
        );
    }

    if std::fs::symlink_metadata(&dst_path).is_ok() && !is_case_only_alias(&src_path, &dst_path) {
        return Response::error(
            &req.id,
            "invalid_request",
            format!("move_file: destination already exists: {}", destination),
        );
    }

    let _mutation =
        crate::runtime_drain::record_file_mutation(ctx, [src_path.as_path(), dst_path.as_path()]);
    let seen = EntryVersion::observed(&src_path, &source_metadata);

    // Backup source before moving
    let backup_id = match edit::auto_backup(
        ctx,
        req.session(),
        src_path.as_path(),
        "move_file: pre-move backup",
        Some(&op_id),
    ) {
        Ok(id) => id,
        Err(e) => {
            return Response::error(&req.id, e.code(), e.to_string());
        }
    };

    // Without a backup of the source (too large, or in the system's temporary
    // folder), the moved file is the only copy. Undo must not remove it, so
    // the operation doesn't record its destination as created. Nor when only
    // the case of the name changes: there, both names are the same file, and
    // undo would delete it instead of restoring it.
    let case_only = is_case_only_alias(&src_path, &dst_path);
    let destination_recorded = if backup_id.is_some() && !case_only {
        ctx.backup().lock().snapshot_move_destination(
            req.session(),
            &op_id,
            &dst_path,
            &src_path,
            "move_file: destination created during move",
        )
    } else {
        crate::backup::check_mutation_storage(&dst_path).map(|()| None)
    };
    if let Err(e) = destination_recorded {
        ctx.backup()
            .lock()
            .discard_operation_entries(req.session(), &op_id);
        return Response::error(&req.id, e.code(), e.to_string());
    }

    // Create parent directories for destination
    if let Some(parent) = dst_path.parent() {
        if !parent.exists() {
            if let Err(e) = HeldEntry::create_folders_above(&dst_path) {
                ctx.backup()
                    .lock()
                    .discard_operation_entries(req.session(), &op_id);
                return Response::error(
                    &req.id,
                    "io_error",
                    format!("move_file: failed to create directories: {}", e),
                );
            }
        }
    }

    // Move the file
    edit::mutation::before_check(&src_path);
    if !seen.still_at(&src_path) {
        ctx.backup()
            .lock()
            .discard_operation_entries(req.session(), &op_id);
        let error = crate::error::AftError::FileChangedSinceRead {
            path: src_path.display().to_string(),
        };
        return Response::error(&req.id, error.code(), error.to_string());
    }
    let move_outcome = match if case_only {
        ctx.backup()
            .lock()
            .mark_case_change(req.session(), &op_id, &src_path, &dst_path);
        rename_case_only(&src_path, &dst_path)
    } else {
        move_file_on_disk(&src_path, &dst_path)
    } {
        MoveOutcome::Moved => MoveOutcome::Moved,
        MoveOutcome::CopiedSourceDeleteFailed(message) => {
            crate::slog_warn!("move_file: copied but failed to remove source: {}", message);
            MoveOutcome::CopiedSourceDeleteFailed(message)
        }
        MoveOutcome::Failed(message) => {
            ctx.backup()
                .lock()
                .discard_operation_entries(req.session(), &op_id);
            return Response::error(
                &req.id,
                "io_error",
                format!("move_file: failed to move file: {}", message),
            );
        }
    };

    crate::backup::installed::moved(&src_path, &dst_path);
    log::debug!("move_file: {} -> {}", file, destination);

    if move_outcome == MoveOutcome::Moved {
        let source_for_lsp = unresolved_existing_path(&src_path, Path::new(file));
        ctx.lsp_notify_watched_config_file(&source_for_lsp, FileChangeType::DELETED);
    }
    ctx.lsp_notify_watched_config_file(&dst_path, FileChangeType::CREATED);

    let mut result = move_success_result(file, destination, move_outcome);

    if let Some(ref id) = backup_id {
        result["backup_id"] = serde_json::json!(id);
    }
    edit::attach_backup_skipped_reason(&mut result, ctx, req.session(), &op_id, None);

    Response::success(&req.id, result)
}

/// Stands in for the system's reason why the source wasn't deleted.
const SOURCE_CHANGED: &str =
    "it changed during the move, so it was kept; the destination may hold an older version";

#[derive(Debug, PartialEq, Eq)]
enum MoveOutcome {
    Moved,
    CopiedSourceDeleteFailed(String),
    Failed(String),
}

fn move_file_on_disk(src_path: &Path, dst_path: &Path) -> MoveOutcome {
    match rename_noreplace(src_path, dst_path) {
        Ok(()) => MoveOutcome::Moved,
        Err(rename_error) => {
            if let Err(error) = crate::edit::remote_links::check_path(src_path) {
                return MoveOutcome::Failed(error.to_string());
            }
            let source_is_symlink = fs::symlink_metadata(src_path)
                .is_ok_and(|metadata| metadata.file_type().is_symlink());
            if source_is_symlink {
                return move_symlink_after_rename_failure(src_path, dst_path, &rename_error);
            }

            copy_regular_file_noreplace(src_path, dst_path)
        }
    }
}

/// Install a completed copy without exposing partial bytes or replacing a
/// destination created after preflight. Staging stays on its filesystem.
fn copy_regular_file_noreplace(source: &Path, destination: &Path) -> MoveOutcome {
    let copied_version = Version::without_content(source);
    let copied = (|| {
        let (source, destination) = (HeldEntry::of(source)?, HeldEntry::of(destination)?);
        let staging = destination.sibling(format!(".aft-move-{}", crate::backup::new_op_id()));
        staging.create_folder(Some(0o700))?;
        let installed = staging.child("file").and_then(|staged| {
            let installed = source
                .copy_to(&staged)
                .and_then(|()| crate::edit::remote_links::check_entry(&staged))
                .and_then(|()| staged.rename_new(&destination));
            if installed.is_err() {
                let _ = staged.remove_file();
            }
            installed
        });
        let _ = staging.remove_folder();
        installed
    })();
    match copied {
        Ok(()) => remove_source_after_fallback(source, &copied_version),
        Err(error) => MoveOutcome::Failed(error.to_string()),
    }
}

fn move_symlink_after_rename_failure(
    src_path: &Path,
    dst_path: &Path,
    rename_error: &std::io::Error,
) -> MoveOutcome {
    let moved_version = Version::without_content(src_path);
    let Ok((source, target)) = HeldEntry::of(src_path).and_then(|source| {
        let target = source.read_link()?;
        Ok((source, target))
    }) else {
        return MoveOutcome::Failed(rename_error.to_string());
    };

    // Copying a symlink would follow it and silently turn the destination
    // into a regular file. Recreate the link itself, preserving its target text:
    // a relative target stays relative and can legitimately dangle after a move.
    let folder = target_is_folder(&source, &target);
    match HeldEntry::of(dst_path).and_then(|entry| entry.create_link(&target, folder)) {
        Ok(()) => remove_source_after_fallback(src_path, &moved_version),
        Err(error) => MoveOutcome::Failed(error.to_string()),
    }
}

/// Remove the source of a finished copy if it is still the version that was
/// copied. Copying takes time, and an editor can save the file meanwhile: that
/// text is then only at the source.
fn remove_source_after_fallback(src_path: &Path, copied: &Version) -> MoveOutcome {
    match remove_seen(src_path, copied) {
        Ok(()) => MoveOutcome::Moved,
        Err(ReplaceError::Changed(_)) => {
            MoveOutcome::CopiedSourceDeleteFailed(SOURCE_CHANGED.to_string())
        }
        Err(ReplaceError::Failed(error)) => {
            MoveOutcome::CopiedSourceDeleteFailed(error.to_string())
        }
    }
}

/// Only Windows has separate links for folders. Dangling targets cannot reveal
/// their type; file links are the safest default and match this command's
/// file-only contract.
fn target_is_folder(source: &HeldEntry, target: &Path) -> bool {
    cfg!(windows)
        && source.compared_location().parent().is_some_and(|folder| {
            fs::metadata(folder.join(target)).is_ok_and(|metadata| metadata.is_dir())
        })
}

fn unresolved_existing_path(resolved_path: &Path, requested_path: &Path) -> PathBuf {
    if requested_path.is_absolute() {
        requested_path.to_path_buf()
    } else {
        resolved_path.to_path_buf()
    }
}

fn move_success_result(
    file: &str,
    destination: &str,
    move_outcome: MoveOutcome,
) -> serde_json::Value {
    let mut result = serde_json::json!({
        "file": file,
        "destination": destination,
        "moved": true,
    });

    if let MoveOutcome::CopiedSourceDeleteFailed(message) = move_outcome {
        result["complete"] = serde_json::json!(false);
        result["source_delete_failed"] = serde_json::json!(true);
        result["warning"] = serde_json::json!(format!(
            "destination was written, but source file could not be deleted after copy: {message}. Both paths now exist; retry deleting the source or accept the duplicate."
        ));
    }

    result
}

#[cfg(test)]
mod tests {
    use super::{move_success_result, MoveOutcome};

    #[cfg(unix)]
    use super::move_symlink_after_rename_failure;
    #[cfg(unix)]
    use std::io::{Error, ErrorKind};
    #[cfg(unix)]
    use std::path::Path;

    #[test]
    fn move_refuses_named_folder_with_shell_guidance() {
        use super::*;

        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let source = root.join("named-folder");
        fs::create_dir(&source).unwrap();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root.clone()),
                storage_dir: Some(root.join("storage")),
                ..Default::default()
            },
        );
        let req = serde_json::from_value(serde_json::json!({
            "id": "move", "command": "move_file", "file": "named-folder", "destination": "renamed",
        }))
        .unwrap();
        let result = handle_move_file(&req, &ctx);
        assert!(!result.success, "{result:?}");
        assert_eq!(result.data["code"], "invalid_request");
        assert_eq!(result.data["message"], "'named-folder' is a folder, and this tool moves single files only. Rename a folder with `mv` in the shell. AFT can't undo that.");
        assert!(source.is_dir());
        assert!(!root.join("renamed").exists());
    }

    #[test]
    fn move_preserves_a_save_after_backup() {
        use super::*;
        use aft_engine::test_bridge::search_misc::BackupStoreTestExt as _;
        use std::sync::Arc;

        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root.clone()),
                storage_dir: Some(root.join("storage")),
                ..Default::default()
            },
        );
        ctx.backup().lock().permit_temp_path_snapshots_for_test();
        let source = root.join("source.txt");
        let destination = root.join("destination.txt");
        fs::write(&source, "before").unwrap();
        let saved = source.clone();
        edit::mutation::set_before_check(
            &source,
            Some(Arc::new(move || {
                fs::write(&saved, "a later save").unwrap();
            })),
        );
        let req = serde_json::from_value(serde_json::json!({
            "id": "move", "command": "move_file", "file": source, "destination": destination,
        }))
        .unwrap();
        let result = handle_move_file(&req, &ctx);
        edit::mutation::set_before_check(&source, None);
        assert!(!result.success, "{result:?}");
        assert_eq!(result.data["code"], "file_changed_since_read");
        assert_eq!(fs::read_to_string(&source).unwrap(), "a later save");
        assert!(!destination.exists());
        assert!(ctx
            .backup()
            .lock()
            .restore_last_operation(crate::protocol::DEFAULT_SESSION_ID)
            .is_err());
    }

    #[test]
    fn copied_but_source_delete_failed_shape_marks_partial_success() {
        let result = move_success_result(
            "src.txt",
            "dst.txt",
            MoveOutcome::CopiedSourceDeleteFailed("permission denied".to_string()),
        );

        assert_eq!(result["moved"], true);
        assert_eq!(result["complete"], false);
        assert_eq!(result["source_delete_failed"], true);
        assert!(result["warning"]
            .as_str()
            .is_some_and(|warning| warning.contains("Both paths now exist")));
    }

    #[cfg(unix)]
    #[test]
    fn symlink_fallback_preserves_relative_target_text() {
        let temp = tempfile::tempdir().expect("tempdir");
        let source_dir = temp.path().join("source");
        let destination_dir = temp.path().join("destination");
        std::fs::create_dir_all(&source_dir).expect("source directory");
        std::fs::create_dir_all(&destination_dir).expect("destination directory");
        std::fs::write(source_dir.join("target.txt"), "target contents\n").expect("target file");
        let source = source_dir.join("link.txt");
        let destination = destination_dir.join("link.txt");
        let target = Path::new("target.txt");
        std::os::unix::fs::symlink(target, &source).expect("source symlink");

        let outcome = move_symlink_after_rename_failure(
            &source,
            &destination,
            &Error::from(ErrorKind::CrossesDevices),
        );

        assert_eq!(outcome, MoveOutcome::Moved);
        assert!(std::fs::symlink_metadata(&source).is_err());
        assert!(std::fs::symlink_metadata(&destination)
            .expect("destination metadata")
            .file_type()
            .is_symlink());
        assert_eq!(
            std::fs::read_link(&destination).expect("link target"),
            target
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlink_fallback_moves_dangling_link() {
        let temp = tempfile::tempdir().expect("tempdir");
        let source = temp.path().join("source-link");
        let destination = temp.path().join("destination-link");
        let target = Path::new("missing/target.txt");
        std::os::unix::fs::symlink(target, &source).expect("dangling source symlink");

        let outcome = move_symlink_after_rename_failure(
            &source,
            &destination,
            &Error::from(ErrorKind::CrossesDevices),
        );

        assert_eq!(outcome, MoveOutcome::Moved);
        assert!(std::fs::symlink_metadata(&source).is_err());
        assert!(std::fs::symlink_metadata(&destination)
            .expect("destination metadata")
            .file_type()
            .is_symlink());
        assert_eq!(
            std::fs::read_link(&destination).expect("link target"),
            target
        );
    }

    #[cfg(unix)]
    #[test]
    fn cross_device_symlink_fallback_preserves_existing_destination() {
        let temp = tempfile::tempdir().expect("tempdir");
        let source = temp.path().join("source-link");
        let destination = temp.path().join("destination-link");
        let target = Path::new("target.txt");
        std::os::unix::fs::symlink(target, &source).expect("source symlink");
        std::fs::write(&destination, "stale destination\n").expect("existing destination");

        let outcome = move_symlink_after_rename_failure(
            &source,
            &destination,
            &Error::from(ErrorKind::CrossesDevices),
        );

        assert!(matches!(outcome, MoveOutcome::Failed(_)));
        assert_eq!(
            std::fs::read_to_string(&destination).unwrap(),
            "stale destination\n"
        );
        assert_eq!(std::fs::read_link(&source).unwrap(), target);
    }
}

#[cfg(test)]
mod audit_regressions {
    #[test]
    fn copy_fallback_never_overwrites_destination() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.txt");
        let destination = dir.path().join("destination.txt");
        std::fs::write(&source, "source").unwrap();
        std::fs::write(&destination, "external").unwrap();
        assert!(matches!(
            super::copy_regular_file_noreplace(&source, &destination),
            super::MoveOutcome::Failed(_)
        ));
        assert_eq!(std::fs::read_to_string(&destination).unwrap(), "external");
        assert_eq!(std::fs::read_to_string(&source).unwrap(), "source");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
        std::fs::remove_file(&destination).unwrap();
        assert_eq!(
            super::copy_regular_file_noreplace(&source, &destination),
            super::MoveOutcome::Moved
        );
        assert_eq!(std::fs::read_to_string(&destination).unwrap(), "source");
        assert!(!source.exists());
    }

    /// Has an editor save `source`, by putting a new file in its place, right
    /// before the move would delete it.
    fn save_before_removal<T>(source: &std::path::Path, run: impl FnOnce() -> T) -> T {
        let saved = source.to_path_buf();
        crate::edit::mutation::set_before_check(
            source,
            Some(std::sync::Arc::new(move || {
                let new = saved.with_extension("new");
                std::fs::write(&new, "saved during the move").unwrap();
                std::fs::rename(&new, &saved).unwrap();
            })),
        );
        let result = run();
        crate::edit::mutation::set_before_check(source, None);
        result
    }

    #[test]
    fn copy_fallback_keeps_a_source_saved_during_the_copy() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.txt");
        let destination = dir.path().join("destination.txt");
        std::fs::write(&source, "source").unwrap();
        let outcome = save_before_removal(&source, || {
            super::copy_regular_file_noreplace(&source, &destination)
        });
        assert_eq!(
            outcome,
            super::MoveOutcome::CopiedSourceDeleteFailed(super::SOURCE_CHANGED.into())
        );
        assert_eq!(
            std::fs::read_to_string(&source).unwrap(),
            "saved during the move"
        );
        assert_eq!(std::fs::read_to_string(&destination).unwrap(), "source");
    }

    /// An editor that saves by replacing the name puts a file where the link was.
    #[cfg(unix)]
    #[test]
    fn copy_fallback_keeps_a_file_that_replaced_the_link() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("link.txt");
        let destination = dir.path().join("moved.txt");
        std::fs::write(dir.path().join("target.txt"), "target").unwrap();
        std::os::unix::fs::symlink("target.txt", &source).unwrap();
        // The hook is found through the link, by the target's path.
        let saved = source.clone();
        crate::edit::mutation::set_before_check(
            &source,
            Some(std::sync::Arc::new(move || {
                std::fs::remove_file(&saved).unwrap();
                std::fs::write(&saved, "saved during the move").unwrap();
            })),
        );
        let outcome = super::move_symlink_after_rename_failure(
            &source,
            &destination,
            &std::io::Error::from(std::io::ErrorKind::CrossesDevices),
        );
        crate::edit::mutation::set_before_check(&dir.path().join("target.txt"), None);
        assert_eq!(
            outcome,
            super::MoveOutcome::CopiedSourceDeleteFailed(super::SOURCE_CHANGED.into())
        );
        assert_eq!(
            std::fs::read_to_string(&source).unwrap(),
            "saved during the move"
        );
    }

    #[test]
    fn move_install_never_overwrites_late_destination() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.txt");
        let destination = dir.path().join("destination.txt");
        std::fs::write(&source, "source").unwrap();
        // Model a creator installing the destination after handler preflight.
        std::fs::write(&destination, "external").unwrap();
        assert!(matches!(
            super::move_file_on_disk(&source, &destination),
            super::MoveOutcome::Failed(_)
        ));
        assert_eq!(std::fs::read_to_string(&destination).unwrap(), "external");
        assert_eq!(std::fs::read_to_string(source).unwrap(), "source");
    }

    #[test]
    fn case_only_rename_preserves_contents() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("Foo.txt");
        let destination = dir.path().join("foo.txt");
        std::fs::write(&source, "contents").unwrap();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(dir.path().to_path_buf()),
                ..Default::default()
            },
        );
        let req = serde_json::from_value(serde_json::json!({"id":"case-rename", "command":"move_file", "file":source, "destination":destination})).unwrap();
        let response = serde_json::to_value(super::handle_move_file(&req, &ctx)).unwrap();
        assert_eq!(response["success"], true, "{response}");
        assert_eq!(std::fs::read_to_string(&destination).unwrap(), "contents");
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert!(names.contains(&std::ffi::OsString::from("foo.txt")));
        assert!(!names.contains(&std::ffi::OsString::from("Foo.txt")));
    }
}

fn rename_case_only(source: &Path, destination: &Path) -> MoveOutcome {
    match crate::edit::case_rename::rename(source, destination) {
        Ok(()) => MoveOutcome::Moved,
        Err(error) => MoveOutcome::Failed(error.to_string()),
    }
}

#[cfg(all(test, unix))]
#[test]
fn remote_rename_refuses_a_multiply_linked_entry() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    let alias = dir.path().join("alias");
    let destination = dir.path().join("destination");
    fs::write(&source, b"original").unwrap();
    fs::hard_link(&source, &alias).unwrap();
    let result = crate::context::confinement::with_remote_mutation(true, || {
        rename_noreplace(&alias, &destination)
    });
    assert_eq!(
        result.unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );
    assert_eq!(fs::read(&source).unwrap(), b"original");
    assert_eq!(fs::read(&alias).unwrap(), b"original");
    assert!(!destination.exists());
}
