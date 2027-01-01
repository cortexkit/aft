//! Handler for the `delete_file` command: remove file(s) or directory with backup.

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use lsp_types::FileChangeType;
use serde_json::Value;

use crate::commands::delete_open_files::OpenFileCheck;
use crate::commands::delete_tree::{
    delete_recorded_tree, plan_file_backups, walk_tree, BudgetExceeded, BudgetLimit, CollectError,
    FileBackup, NodeKind, RecursiveDeleteBackupBudget, TreeEntry, TreeManifest, UnsupportedKind,
};
use crate::context::AppContext;
use crate::edit;
use crate::protocol::{RawRequest, Response};

mod approval;
pub use approval::{preview_personal_delete, DeleteApproval};

#[cfg(test)]
#[path = "delete_file_backed_tests.rs"]
mod backed_tests;

#[cfg(test)]
#[derive(Default, Debug)]
struct DeleteOperations {
    entries: usize,
    notifications: usize,
    unlinks: usize,
    snapshots: usize,
}

#[cfg(test)]
thread_local! {
    static DELETE_OPERATIONS: std::cell::RefCell<DeleteOperations> = Default::default();
    static CAPTURE_CLOCK: std::cell::RefCell<Option<Box<dyn FnMut() -> std::time::Instant>>> = Default::default();
}

#[cfg(test)]
pub(crate) fn count_unlink_for_test() {
    DELETE_OPERATIONS.with(|ops| ops.borrow_mut().unlinks += 1);
}

#[cfg(any(test, feature = "test-support"))]
type DeleteGate = (
    std::sync::mpsc::SyncSender<()>,
    std::sync::mpsc::Receiver<()>,
);
#[cfg(any(test, feature = "test-support"))]
static DELETE_GATES: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, DeleteGate>>,
> = std::sync::LazyLock::new(Default::default);

#[cfg(any(test, feature = "test-support"))]
pub fn install_delete_gate_for_test(
    path: &Path,
) -> (
    std::sync::mpsc::Receiver<()>,
    std::sync::mpsc::SyncSender<()>,
) {
    let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    DELETE_GATES
        .lock()
        .unwrap()
        .insert(path.to_path_buf(), (started_tx, release_rx));
    (started_rx, release_tx)
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) fn delete_gate_for_test(path: &Path) {
    let gate = DELETE_GATES.lock().unwrap().remove(path);
    if let Some((started, release)) = gate {
        let _ = started.send(());
        let _ = release.recv_timeout(std::time::Duration::from_secs(30));
    }
}

#[cfg(test)]
mod incident_tests {
    use super::*;

    fn context(root: &Path) -> AppContext {
        let mut config = crate::config::Config::default();
        config.project_root = Some(root.to_path_buf());
        // Keep fixtures unbacked independently of the integration-only temp override.
        config.backup.enabled = Some(false);
        let ctx = crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config);
        ctx.backup().lock().set_policy(crate::backup::BackupPolicy {
            enabled: false,
            ..Default::default()
        });
        ctx
    }

    #[test]
    fn large_temp_delete_has_linear_operations() {
        let project = tempfile::tempdir().unwrap();
        let tree = tempfile::tempdir().unwrap();
        let files = 30_000;
        for i in 0..files {
            let dir = tree.path().join(format!("d{}", i / 300));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(format!("f{i}")), b"fixture").unwrap();
        }
        let ctx = context(project.path());
        let req: RawRequest = serde_json::from_value(serde_json::json!({
            "id": "large-delete", "command": "delete_file",
            "file": tree.path(), "recursive": true
        }))
        .unwrap();
        DELETE_OPERATIONS.with(|ops| *ops.borrow_mut() = DeleteOperations::default());
        let started = std::time::Instant::now();
        let response = handle_delete_file(&req, &ctx);
        let elapsed = started.elapsed();
        assert!(response.success, "{:?}", response.data);
        assert_eq!(response.data["files_deleted"], files);
        DELETE_OPERATIONS.with(|ops| {
            let ops = ops.borrow();
            eprintln!(
                "large temp delete: {} entries, {:.3}s, {:.0} entries/s; {ops:?}",
                files + 101,
                elapsed.as_secs_f64(),
                (files + 101) as f64 / elapsed.as_secs_f64()
            );
            assert_eq!(
                ops.entries,
                files + 100,
                "preflight must visit each descendant once"
            );
            assert_eq!(
                ops.notifications, 0,
                "outside-root entries must not trigger per-file LSP work"
            );
            assert_eq!(
                ops.unlinks,
                files + 101,
                "one unlink per recorded entry, with no second enumeration"
            );
        });
    }

    fn delete_request(path: &Path) -> RawRequest {
        serde_json::from_value(serde_json::json!({
            "id": "incident-delete", "command": "delete_file",
            "file": path, "recursive": true
        }))
        .unwrap()
    }

    #[test]
    fn deferred_delete_records_skip_in_the_issuing_history_namespace() {
        use crate::backup::namespace::{
            with_request_harness, Access, AgentHistory, HeadRoute, Namespace,
        };
        use crate::harness::Harness;
        use crate::response_finalize::DispatchOutcome;
        use std::{
            sync::Arc,
            time::{Duration, Instant},
        };

        for head in [false, true] {
            let project = tempfile::tempdir().unwrap();
            let external = tempfile::tempdir().unwrap();
            let storage = project.path().join("storage");
            std::fs::create_dir(&storage).unwrap();
            let ctx = Arc::new(context(project.path()));
            ctx.update_config(|config| config.backup.enabled = Some(true));
            {
                let mut backup = ctx.backup().lock();
                backup.set_storage_dir_for_harness(storage.clone(), Harness::Opencode);
                // A size limit of zero skips the backup, but keeps history on,
                // so the skip is still noted.
                backup.set_policy(crate::backup::BackupPolicy {
                    max_file_size: Some(0),
                    ..Default::default()
                });
            }
            let path = external.path().join("file");
            std::fs::write(&path, "outside").unwrap();
            let req = serde_json::from_value(serde_json::json!({"id":"deferred-skip", "command":"delete_file", "session_id":"native", "file":path})).unwrap();
            let db = crate::db::DbMutex::new(crate::db::open(&storage.join("aft.db")).unwrap());
            let route = HeadRoute {
                native: Namespace::native(&Harness::Pi, "native"),
                agent: "head",
                owner: "owner".into(),
                scope_ref: "s",
                epoch: 1,
            };
            let run = || {
                let DispatchOutcome::Deferred(mut pending) =
                    handle_delete_deferred_with_restriction(&req, ctx.clone(), false)
                else {
                    panic!("expected a detached delete");
                };
                let deadline = Instant::now() + Duration::from_secs(10);
                let response = loop {
                    if let Some(response) = (pending.poll)(&ctx) {
                        break response;
                    }
                    assert!(Instant::now() < deadline, "detached delete did not finish");
                    std::thread::sleep(Duration::from_millis(5));
                };
                assert!(response.success, "{:?}", response.data);
                let backup = ctx.backup().lock();
                backup.try_history("native", &path).unwrap();
                assert_eq!(
                    backup.latest_skipped_reason_for_undo("native", None),
                    Some(crate::backup::BackupSkippedReason::Disabled)
                );
            };
            if head {
                let lease = AgentHistory::enter(&storage, &db, &route, Access::Write).unwrap();
                lease.run(&route.native, false, run);
            } else {
                with_request_harness("pi", run);
            }
        }
    }

    fn bind_beside_delete(inside: bool) {
        use crate::context::Executor;
        use crate::executor::Lane;
        use crate::path_identity::ProjectRootId;
        use crate::response_finalize::DispatchOutcome;
        use std::sync::Arc;
        use std::time::Duration;
        let project = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        let tree = if inside {
            project.path().join("tree")
        } else {
            external.path().join("tree")
        };
        std::fs::create_dir(&tree).unwrap();
        std::fs::write(tree.join("leaf"), b"fixture").unwrap();
        let tree = std::fs::canonicalize(tree).unwrap();
        let ctx = Arc::new(context(project.path()));
        let root = ProjectRootId::from_path(project.path()).unwrap();
        let executor = Executor::new();
        executor.register_actor(root.clone(), Arc::clone(&ctx));
        let (started, release) = install_delete_gate_for_test(&tree);
        let (pending_tx, pending_rx) = std::sync::mpsc::sync_channel(1);
        let delete_ctx = Arc::clone(&ctx);
        let req = delete_request(&tree);
        let delete = executor.submit(
            root.clone(),
            Lane::Mutating,
            "subc-delete-incident".into(),
            Box::new(move |_| {
                match handle_delete_deferred_with_restriction(&req, delete_ctx, false) {
                    DispatchOutcome::Immediate(response) => response,
                    DispatchOutcome::Deferred(pending) => {
                        pending_tx.send(pending).unwrap();
                        Response::success(&req.id, serde_json::json!({"response_deferred": true}))
                    }
                }
            }),
        );
        started
            .recv_timeout(Duration::from_secs(30))
            .expect("real delete reached removal");
        let bind = executor.submit(
            root,
            Lane::Mutating,
            "subc-bind-beside-delete".into(),
            Box::new(|_| Response::success("bind", serde_json::json!({"bound": true}))),
        );
        let early = bind.recv_timeout(if inside {
            Duration::from_millis(300)
        } else {
            Duration::from_secs(30)
        });
        // Release before asserting so a red control never strands the worker.
        release.send(()).unwrap();
        if inside {
            assert!(
                early.is_err(),
                "inside-root delete must keep the writer barrier"
            );
            assert!(bind.recv_timeout(Duration::from_secs(30)).unwrap().success);
        } else {
            assert!(
                early
                    .expect("outside-root delete must not hold the bind barrier")
                    .success
            );
            let mut pending = pending_rx
                .recv_timeout(Duration::from_secs(30))
                .expect("external delete deferred");
            // Blocking here is only a test rendezvous: the gate has been released.
            assert!(
                delete
                    .recv_timeout(Duration::from_secs(30))
                    .unwrap()
                    .success
            );
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            loop {
                if let Some(response) = (pending.poll)(&ctx) {
                    assert!(response.success, "{:?}", response.data);
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "detached delete did not finish"
                );
                std::thread::yield_now();
            }
        }
        assert!(!tree.exists());
    }

    #[test]
    fn bind_beside_outside_root_delete_proceeds() {
        bind_beside_delete(false);
    }

    #[test]
    fn bind_beside_inside_root_delete_waits() {
        bind_beside_delete(true);
    }

    #[test]
    fn cancelled_delete_stops_between_entries_and_reports_remaining() {
        let project = tempfile::tempdir().unwrap();
        let tree = tempfile::tempdir().unwrap();
        for i in 0..200 {
            std::fs::write(tree.path().join(format!("f{i}")), b"fixture").unwrap();
        }
        let ctx = context(project.path());
        let token = crate::executor::JobCancellation::new();
        let _guard = crate::executor::install_job_cancellation(token.clone());
        crate::commands::delete_tree::DELETE_OBSERVER.with(|observer| {
            *observer.borrow_mut() = Some(Box::new(move |deleted| {
                if deleted == 7 {
                    token.request_cancel();
                }
            }));
        });
        let response = handle_delete_file(&delete_request(tree.path()), &ctx);
        crate::commands::delete_tree::DELETE_OBSERVER
            .with(|observer| *observer.borrow_mut() = None);
        assert!(!response.success, "cancel must interrupt deletion");
        assert_eq!(response.data["code"], "request_cancelled");
        assert_eq!(
            response.data["files_deleted"], 7,
            "no more unlinks after Cancel checkpoint"
        );
        assert_eq!(response.data["directories_deleted"], 0);
        assert_eq!(response.data["remaining_entries"], 194); // 193 files and the root
        assert_eq!(std::fs::read_dir(tree.path()).unwrap().count(), 193);
        assert_eq!(
            response.data["remaining_root"],
            tree.path().display().to_string()
        );
        assert_eq!(response.data["complete"], false);
    }

    #[test]
    fn pinned_unlink_refuses_a_path_that_names_no_entry() {
        let project = tempfile::tempdir().unwrap();
        let ctx = context(project.path());
        let req = delete_request(Path::new(".."));
        let path = Path::new("..");
        let seen = super::super::delete_tree::EntryVersion::observed(
            path,
            &std::fs::symlink_metadata(path).unwrap(),
        );
        match unlink_pinned(&req, &ctx, path, &mut OpenFileCheck::default(), &seen) {
            Err(UnlinkError::Refused(response)) => {
                assert_eq!(
                    response.data["code"], "invalid_request",
                    "{:?}",
                    response.data
                )
            }
            Err(UnlinkError::Io(error)) => panic!("expected a refusal, got {error}"),
            Ok(()) => panic!("expected a refusal, nothing should be removed"),
        }
    }

    #[test]
    fn external_delete_admission_rejects_ancestors_mixed_batches_and_parent_links() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let outside = parent.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        let ctx = context(&root);
        assert!(external_unbacked_request(&delete_request(&outside), &ctx).is_some());
        assert!(external_unbacked_request(&delete_request(parent.path()), &ctx).is_none());
        let mut batch = delete_request(&outside);
        batch.params["files"] = serde_json::json!([outside, root]);
        assert!(external_unbacked_request(&batch, &ctx).is_none());
        #[cfg(unix)]
        {
            let link = parent.path().join("link");
            std::os::unix::fs::symlink(&root, &link).unwrap();
            std::fs::write(root.join("leaf"), b"fixture").unwrap();
            assert!(external_unbacked_request(&delete_request(&link.join("leaf")), &ctx).is_none());
        }
    }
}

/// Handle a `delete_file` request.
///
/// Params:
///   - `file` (string) — single file/dir path
///   - `files` (string[]) — multiple paths (file or dir mixed); takes precedence over `file`
///   - `recursive` (bool, optional, default false) — required to delete a
///     directory. Refuses dir deletion when false to prevent accidental wipes
///     when an agent passes a directory path expecting file semantics.
///
/// All deletes inside a single tool call share one operation id, so a single
/// `aft_safety undo` (without filePath) restores everything atomically.
///
/// A recursive delete whose undo backup would copy more than
/// `RECURSIVE_DELETE_BACKUP_MAX_FILES` files or
/// `RECURSIVE_DELETE_BACKUP_MAX_BYTES` bytes (a budget shared by the whole
/// call) is refused with `recursive_delete_backup_too_large` before anything
/// is deleted.
///
/// # What a delete authorizes
///
/// AFT authorizes objects, not pathnames at the instant of unlink. Each
/// target is authorized at its real location, then bound to the object found
/// there: on Unix through a held parent directory whose device and inode are
/// rechecked (and, for a tree, every entry's recorded device and inode); on
/// Windows through a handle to the entry itself. The delete then acts only on
/// that object. Deleting the authorized object is acceptable even if it was
/// renamed after the last check, because no operating system offers
/// race-free pathname containment at unlink time. Deleting an object that was
/// never authorized is not: anything that is no longer the authorized object
/// is refused (`path_changed`), and a partly deleted tree reports what
/// remains.
///
/// Returns single-file: `{ file, deleted, backup_id? }`
/// Returns directory:   `{ file, deleted, is_directory, files_deleted, backup_ids }`
/// Returns batch:       `{ complete, deleted: [...], skipped_files: [...] }`
pub fn handle_delete_file(req: &RawRequest, ctx: &AppContext) -> Response {
    handle_delete_file_with_skip(req, ctx, None)
}

fn handle_delete_file_with_skip(
    req: &RawRequest,
    ctx: &AppContext,
    forced_skip: Option<crate::backup::BackupSkippedReason>,
) -> Response {
    let op_id = crate::backup::new_op_id();
    let recursive = req
        .params
        .get("recursive")
        .and_then(crate::subc_translate::model_boolean)
        .unwrap_or(false);
    let mut budget = budget_for_request(ctx);
    let mut open_files = OpenFileCheck::default();
    if let Err(stale) = approval::check_all(req, ctx, recursive, forced_skip) {
        return stale;
    }

    let parsed_files = match req.params.get("files") {
        Some(Value::String(raw)) => match serde_json::from_str::<Vec<String>>(raw) {
            Ok(files) => Some(serde_json::json!(files)),
            Err(_) => {
                return Response::error(
                    &req.id,
                    "invalid_request",
                    "delete_file: 'files' must be an array of paths",
                )
            }
        },
        _ => None,
    };
    // Batch mode: `files: [...]`
    if let Some(files) = parsed_files
        .as_ref()
        .or_else(|| req.params.get("files"))
        .and_then(Value::as_array)
    {
        // Authorization failures abort the entire batch before backup or unlink.
        // In particular, asks must stay top-level so hosts can approve and retry.
        let mut decisions = files
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .map(|file| ctx.authorize_delete_location(&req.id, Path::new(file)))
            })
            .collect::<Vec<_>>();
        if let Some(index) = decisions
            .iter()
            .position(|decision| matches!(decision, Some(Err(_))))
        {
            return decisions[index]
                .take()
                .expect("refused target has a decision")
                .unwrap_err();
        }
        for (value, decision) in files.iter().zip(&decisions) {
            if let (Some(file), Some(Ok((_, identity)))) = (value.as_str(), decision) {
                open_files.add(file, identity);
            }
        }
        let mut deleted = Vec::new();
        let mut skipped = Vec::new();
        for (index, (value, decision)) in files.iter().zip(decisions).enumerate() {
            let Some(file) = value.as_str() else {
                skipped.push(serde_json::json!({"file": value, "reason": "not a string"}));
                continue;
            };
            let result = match decision.expect("string target has a decision") {
                Ok(_) => delete_one_or_dir(
                    req,
                    ctx,
                    file,
                    recursive,
                    &op_id,
                    &mut budget,
                    forced_skip,
                    &mut open_files,
                ),
                Err(response) => Err(DeleteError::Refused(response)),
            };
            match result {
                Ok(result) => deleted.push(result),
                // A member that fails authorization when it is checked again
                // right before its delete (the filesystem or its approval
                // changed after the batch was admitted) stops the batch. The
                // refusal stays the top-level response, so a host can still
                // answer an ask and retry, and it reports what was already
                // deleted and what was never attempted.
                Err(DeleteError::Refused(mut resp)) => {
                    // A change during the batch cannot undo an earlier unlink.
                    // Report the partial result rather than reasking for the batch.
                    if !deleted.is_empty() && resp.data["code"] == super::edit_approval::STALE_APPROVAL {
                        resp.data["code"] = serde_json::json!("path_changed");
                    }
                    if let Some(data) = resp.data.as_object_mut() {
                        // The check for open files can refuse a later member.
                        let refused = data
                            .entry("refused_file")
                            .or_insert_with(|| serde_json::json!(file))
                            .clone();
                        let not_attempted: Vec<&Value> = files
                            .iter()
                            .skip(index)
                            .filter(|member| **member != refused)
                            .collect();
                        data.insert("complete".into(), Value::Bool(false));
                        data.insert("deleted".into(), serde_json::json!(deleted));
                        data.insert("skipped_files".into(), serde_json::json!(skipped));
                        data.insert("not_attempted".into(), serde_json::json!(not_attempted));
                    }
                    return resp;
                }
                Err(DeleteError::Failed(resp)) => skipped.push(serde_json::json!({
                    "file": file,
                    "reason": batch_reason(
                        resp.data.get("message").and_then(|v| v.as_str()).unwrap_or("delete failed"),
                    ),
                    "details": resp.data,
                })),
            }
            crate::tool_progress::report();
        }
        if deleted.is_empty() && !skipped.is_empty() {
            let message = format!(
                "delete failed for all {} file(s):\n{}",
                skipped.len(),
                skipped
                    .iter()
                    .map(|entry| {
                        let file = entry
                            .get("file")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                            .or_else(|| entry.get("file").map(Value::to_string))
                            .unwrap_or_default();
                        let reason = entry
                            .get("reason")
                            .and_then(Value::as_str)
                            .unwrap_or("delete failed");
                        format!("  {file}: {reason}")
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            );
            return Response::error_with_data(
                req.id.clone(),
                "delete_failed",
                message,
                serde_json::json!({
                    "complete": false,
                    "all_failed": true,
                    "deleted": deleted,
                    "skipped_files": skipped,
                }),
            );
        }
        let mut result = serde_json::json!({
            "complete": skipped.is_empty(),
            "deleted": deleted,
            "skipped_files": skipped,
        });
        edit::attach_backup_skipped_reason(&mut result, ctx, req.session(), &op_id, None);
        return Response::success(&req.id, result);
    }

    // Single-target mode: `file: "..."`
    let file = match req.params.get("file").and_then(|v| v.as_str()) {
        Some(f) => f,
        None => {
            return Response::error(
                &req.id,
                "invalid_request",
                "delete_file: missing required param 'file' or 'files'",
            );
        }
    };

    match delete_one_or_dir(
        req,
        ctx,
        file,
        recursive,
        &op_id,
        &mut budget,
        forced_skip,
        &mut open_files,
    ) {
        Ok(result) => Response::success(&req.id, result),
        Err(DeleteError::Refused(resp) | DeleteError::Failed(resp)) => resp,
    }
}

/// Why one delete target was not deleted. Batch mode treats the two
/// differently: a failure is listed in `skipped_files` and the batch goes on,
/// a refusal stops the batch and becomes its top-level response.
enum DeleteError {
    /// Authorization refused the target (an ask, a floor, a root boundary), or
    /// the directory holding it was no longer the one that was authorized.
    Refused(Response),
    /// Any other reason the target was not deleted (cancellation, a missing
    /// file, an I/O error); it can happen before or after authorization.
    Failed(Response),
}

impl From<Response> for DeleteError {
    fn from(response: Response) -> Self {
        DeleteError::Failed(response)
    }
}

/// A failed target's reason for its `skipped_files` entry. The failure
/// message is written for single-file mode, so it starts with the command
/// name and names the path. Batch output already prints the path before the
/// reason, so both are dropped here: the reason for a missing file reads
/// "file not found", not the path twice. Only the first quoted path is
/// removed; a path that itself contains a quote leaves the message as it was
/// up to that point, which is still readable.
fn batch_reason(message: &str) -> String {
    let message = message.strip_prefix("delete_file: ").unwrap_or(message);
    if message.starts_with("file not found: ") {
        return "file not found".to_string();
    }
    let Some(open) = message.find('\'') else {
        return message.to_string();
    };
    let Some(len) = message[open + 1..].find('\'') else {
        return message.to_string();
    };
    let before = message[..open].trim_end();
    let after = message[open + len + 2..].trim_start();
    match (before.is_empty(), after.starts_with([':', '.'])) {
        (true, _) => after.to_string(),
        (false, true) => format!("{before}{after}"),
        (false, false) => format!("{before} {after}"),
    }
}

/// Delete a single path (file or directory). Returns the per-target result
/// payload on success (shape varies for file vs directory), or why it was not
/// deleted: a refusal, or a ready-made failure `Response` for the caller to
/// either propagate (single mode) or aggregate into `skipped_files` (batch
/// mode).
fn delete_one_or_dir(
    req: &RawRequest,
    ctx: &AppContext,
    file: &str,
    recursive: bool,
    op_id: &str,
    budget: &mut RecursiveDeleteBackupBudget,
    forced_skip: Option<crate::backup::BackupSkippedReason>,
    open_files: &mut OpenFileCheck,
) -> Result<serde_json::Value, DeleteError> {
    if crate::executor::current_job_cancelled() {
        return Err(Response::error_with_data(
            req.id.clone(),
            "request_cancelled",
            "delete_file: request cancelled before deleting this target",
            serde_json::json!({"file": file, "complete": false, "files_deleted": 0, "remaining_root": file}),
        )
        .into());
    }
    let (path, identity) = match ctx.authorize_delete_location(&req.id, Path::new(file)) {
        Ok(paths) => paths,
        Err(resp) => return Err(DeleteError::Refused(resp)),
    };

    // Inspect the entry itself, never what a symlink points at: a link must be
    // treated as a link even when its target is a directory or is missing.
    let metadata = match std::fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            approval::check_target(req, &path, &identity, None)?;
            return Err(Response::error(
                &req.id,
                "file_not_found",
                format!("delete_file: file not found: {}", file),
            )
            .into());
        }
        Err(e) => {
            return Err(Response::error(
                &req.id,
                "io_error",
                format!("delete_file: failed to inspect '{}': {}", file, e),
            )
            .into());
        }
    };
    let is_symlink = metadata.file_type().is_symlink();
    let is_dir = metadata.is_dir();
    let seen = super::edit_approval::approved_delete()
        .is_some()
        .then(|| super::delete_tree::EntryVersion::observed(&path, &metadata));
    approval::check_target(req, &path, &identity, seen.as_ref())?;
    let _mutation = crate::runtime_drain::record_file_mutation(ctx, [path.as_path()]);
    let no_backup = forced_skip.or_else(|| no_backup_reason(ctx, &path, is_dir));
    if no_backup.is_some() {
        crate::backup::check_mutation_storage(&path)
            .map_err(|error| Response::error(&req.id, error.code(), error.to_string()))?;
    }

    if is_symlink && no_backup.is_none() {
        let unsupported = crate::commands::delete_tree::symlink_support(&path).map_err(|e| {
            Response::error(
                &req.id,
                "io_error",
                format!("delete_file: failed to read symlink '{}': {}", file, e),
            )
        })?;
        if let Some(kind) = unsupported {
            log_refusal("invalid_request", &path, &[(kind, 1)]);
            return Err(Response::error(
                &req.id,
                "invalid_request",
                format!(
                    "delete_file: refusing to delete symlink '{}': {}",
                    file,
                    unsupported_symlink_reason(kind)
                ),
            )
            .into());
        }
    }

    if is_dir {
        if !recursive {
            return Err(Response::error(
                &req.id,
                "invalid_request",
                format!(
                    "delete_file: '{}' is a directory. Pass recursive: true to delete it with all contents.",
                    file
                ),
            ).into());
        }
        return delete_directory(
            req,
            ctx,
            (&path, &identity),
            file,
            op_id,
            budget,
            no_backup,
            open_files,
        );
    }

    let seen = seen.unwrap_or_else(|| super::delete_tree::EntryVersion::observed(&path, &metadata));
    if let Some(reason) = no_backup {
        // Nothing here would be backed up, so there is no undo whose shape a
        // symlink, hard link, or special file could break: delete the entry
        // itself (never a link's target) and report why undo is unavailable.
        return delete_entry_without_backup(
            req, ctx, &path, file, op_id, reason, open_files, &seen,
        );
    }

    let mut warnings = Vec::new();
    let backup_id = if is_symlink {
        // The symlink itself is backed up (its target text), never the file
        // it points at.
        edit::auto_backup(
            ctx,
            req.session(),
            &path,
            "delete_file: pre-delete backup",
            Some(op_id),
        )
    } else if metadata.is_file() {
        if file_link_count(&metadata) > 1 {
            // Because the other hard links are outside this delete, undo
            // restores this file as an independent copy that no longer shares
            // changes with those links.
            warnings.push(detached_hard_link_warning(file));
            ctx.backup().lock().snapshot_detached_hard_link_with_op(
                req.session(),
                &path,
                "delete_file: pre-delete backup",
                op_id,
            )
        } else {
            edit::auto_backup(
                ctx,
                req.session(),
                &path,
                "delete_file: pre-delete backup",
                Some(op_id),
            )
        }
    } else {
        match crate::commands::delete_tree::special_file_kind(&metadata.file_type()) {
            None => {
                warnings.push(socket_warning(file));
                Ok(None)
            }
            Some(kind) => {
                log_refusal("unsupported_directory_contents", &path, &[(kind, 1)]);
                return Err(Response::error(
                    &req.id,
                    "unsupported_directory_contents",
                    format!(
                        "delete_file: refusing to delete '{}': {}",
                        file,
                        unsupported_kind_reason(kind)
                    ),
                )
                .into());
            }
        }
    }
    .map_err(|e| Response::error(&req.id, e.code(), e.to_string()))?;

    // The entry itself is unlinked, never a symlink's target. On Unix that
    // happens relative to the directory that was authorized for it; on other
    // platforms it is removed by path after authorization.
    if let Err(error) = unlink_pinned(req, ctx, &path, open_files, &seen) {
        // A failed remove leaves this file unchanged. Discard its snapshot so
        // the failed request does not become a phantom undo operation.
        ctx.backup()
            .lock()
            .discard_latest_operation_entry_for_path(req.session(), op_id, &path);
        return Err(error.into_delete_error(req));
    }

    ctx.lsp_notify_watched_config_file(path.as_path(), FileChangeType::DELETED);

    log::debug!("delete_file: {}", file);

    let mut result = serde_json::json!({
        "file": file,
        "deleted": true,
    });
    if let Some(ref id) = backup_id {
        result["backup_id"] = serde_json::json!(id);
    }
    if !warnings.is_empty() {
        result["warnings"] = serde_json::json!(warnings);
    }
    edit::attach_backup_skipped_reason(
        &mut result,
        ctx,
        req.session(),
        op_id,
        Some(path.as_path()),
    );
    Ok(result)
}

/// An external, unbacked delete needs no project epoch write gate: it cannot
/// change this root's files, indexes, config or undo snapshots. Validate and
/// resolve all locations under the admitted config before releasing the gate.
/// Ancestors of the root and mixed batches remain writers, as do external
/// backed-up deletes (their undo state still belongs to the actor).
/// Prepare a deletion with the transport's permission restriction.
pub fn handle_delete_deferred_with_restriction(
    req: &RawRequest,
    ctx: std::sync::Arc<AppContext>,
    force_restrict: bool,
) -> crate::response_finalize::DispatchOutcome {
    use crate::response_finalize::{DispatchOutcome, PendingResponse};
    let writer = crate::concurrent_change::new_writer(req, &ctx);
    let external = || external_unbacked_request(req, &ctx);
    // Keep the approved locations and their version checks with the delete,
    // rather than rewriting the paths and sending them to a worker.
    let Some((request, reason)) = super::edit_approval::approved_delete()
        .is_none()
        .then(external)
        .flatten()
    else {
        let _writer = crate::concurrent_change::WriteScope::enter(writer);
        // The daemon calls this directly, without the command dispatcher that
        // finishes every other mutation's undo steps.
        let _finish = crate::run_tool_call::FinishUndoSteps(&ctx);
        return DispatchOutcome::Immediate(handle_delete_file(req, &ctx));
    };
    let config = ctx.config();
    let grant_scope = crate::access_policy::current_scope();
    let ask_route = crate::access_policy::capture_ask_route();
    let io_budget = crate::bounded_io::current();
    let cancellation = crate::executor::current_job_cancellation()
        .unwrap_or_else(crate::executor::JobCancellation::new);
    let worker_cancellation = cancellation.clone();
    let (tx, rx) = crate::response_finalize::pending_response_channel();
    let reply_names = crate::host_tool_names::ReplyToolNames::current();
    let reply_availability = crate::tool_gate::ReplyToolAvailability::current();
    let history = crate::backup::namespace::RequestNamespace::capture();
    let admission = ctx.admit_local_history(config.harness.as_ref());
    // The worker thread keeps what this call may use. Only the list of
    // protected paths that a search left out stays behind: the code that puts
    // it into a reply has already run by then.
    let fence = crate::context::confinement::capture().without_floor_disclosure();
    let settings_notes = aft_base::settings_notes::share();
    std::thread::spawn(move || {
        crate::backup::boundary::with_history_admission(admission, || {
            let _settings_notes = settings_notes.install();
            let _names = reply_names.enter();
            let _availability = reply_availability.as_ref().map(|tools| tools.enter());
            let writer = crate::concurrent_change::WriteScope::enter(writer);
            let _io = crate::bounded_io::enter(io_budget);
            let _ask_route = ask_route.install();
            let _grant_scope = crate::access_policy::scope_guard(grant_scope);
            let _config_pin = ctx.pin_config_to(config);
            let _cancellation = crate::executor::install_job_cancellation(worker_cancellation);
            let _restrict = force_restrict.then(|| ctx.force_restrict_guard(&request.id));
            // Preserve the admitted no-backup decision even if a concurrent bind
            // changes the policy; this continuation must never acquire snapshots.
            let response = crate::backup::namespace::RequestNamespace::run(history, || {
                crate::context::confinement::inherit(fence, || {
                    handle_delete_file_with_skip(&request, &ctx, Some(reason))
                })
            });
            let response = crate::bounded_io::finish_response(response);
            drop(writer);
            let _ = tx.send(response);
        })
    });
    let request_id = req.id.clone();
    DispatchOutcome::Deferred(
        PendingResponse::from_receiver(
            req.id.clone(),
            req.session().to_string(),
            "delete".to_string(),
            rx,
            move |_, response| match response {
                Ok(response) => Some(response),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(Response::error(
                    &request_id,
                    "internal_error",
                    "The deferred delete stopped without returning a result.",
                )),
                Err(std::sync::mpsc::TryRecvError::Empty) => None,
            },
        )
        .with_cancellation(cancellation),
    )
}

fn outside_project_root(ctx: &AppContext, path: &Path) -> bool {
    let config = ctx.config();
    let Some(root) = config
        .project_root
        .as_ref()
        .and_then(|root| std::fs::canonicalize(root).ok())
    else {
        return false;
    };
    // Resolve ancestors, not the final symlink: that link is unlinked, never
    // followed. Fail closed if identity cannot be established.
    let Some(path) = resolved_delete_location(path) else {
        return false;
    };
    !path.starts_with(&root) && !root.starts_with(&path)
}

fn resolved_delete_location(path: &Path) -> Option<PathBuf> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    Some(std::fs::canonicalize(parent).ok()?.join(path.file_name()?))
}

fn external_unbacked_request(
    req: &RawRequest,
    ctx: &AppContext,
) -> Option<(RawRequest, crate::backup::BackupSkippedReason)> {
    let files: Vec<String> = match req.params.get("files") {
        Some(Value::String(raw)) => serde_json::from_str(raw).ok()?,
        Some(value) => serde_json::from_value(value.clone()).ok()?,
        None => vec![req.params.get("file")?.as_str()?.to_owned()],
    };
    if files.is_empty() {
        return None;
    }
    let mut resolved = Vec::new();
    let mut reason = None;
    for file in files {
        let path = ctx
            .authorize_delete_location(&req.id, Path::new(&file))
            .ok()?
            .0;
        let path = resolved_delete_location(&path)?;
        if !outside_project_root(ctx, &path) {
            return None;
        }
        let metadata = std::fs::symlink_metadata(&path).ok()?;
        let skip = no_backup_reason(ctx, &path, metadata.is_dir())?;
        if reason.is_some_and(|reason| reason != skip) {
            return None;
        }
        reason = Some(skip);
        resolved.push(path);
    }
    let mut params = req.params.clone();
    if req.params.get("files").is_some() {
        params["files"] = serde_json::json!(resolved);
    } else {
        params["file"] = serde_json::json!(resolved[0]);
    }
    Some((
        RawRequest {
            id: req.id.clone(),
            command: req.command.clone(),
            lsp_hints: req.lsp_hints.clone(),
            session_id: req.session_id.clone(),
            params,
        },
        reason?,
    ))
}

/// Why nothing at `path` would be backed up, if that holds for the whole
/// entry. A directory is judged by itself; any other entry by the directory
/// that holds it, because judging a symlink by its own path would resolve the
/// link and judge wherever it points instead.
fn no_backup_reason(
    ctx: &AppContext,
    path: &Path,
    is_dir: bool,
) -> Option<crate::backup::BackupSkippedReason> {
    let container = if is_dir {
        path
    } else {
        path.parent().unwrap_or(path)
    };
    ctx.backup().lock().whole_tree_skip_reason(container)
}

/// Delete one non-directory entry that would not be backed up anyway.
fn delete_entry_without_backup(
    req: &RawRequest,
    ctx: &AppContext,
    path: &Path,
    file: &str,
    op_id: &str,
    reason: crate::backup::BackupSkippedReason,
    open_files: &mut OpenFileCheck,
    seen: &super::delete_tree::EntryVersion,
) -> Result<serde_json::Value, DeleteError> {
    // The entry itself is unlinked, never a symlink's target. On Unix that
    // happens relative to the directory that was authorized for it; on other
    // platforms it is removed by path after authorization.
    unlink_pinned(req, ctx, path, open_files, seen)
        .map_err(|error| error.into_delete_error(req))?;
    ctx.backup()
        .lock()
        .record_skipped_without_snapshot(req.session(), path, op_id, reason);
    if !outside_project_root(ctx, path) {
        ctx.lsp_notify_watched_config_file(path, FileChangeType::DELETED);
    }
    let mut result = serde_json::json!({
        "file": file,
        "deleted": true,
    });
    edit::attach_backup_skipped_reason(&mut result, ctx, req.session(), op_id, Some(path));
    Ok(result)
}

/// Why [`unlink_pinned`] did not remove an entry.
enum UnlinkError {
    /// The directory holding the entry is no longer where it was authorized,
    /// or its actual location is not authorized. Nothing was removed.
    Refused(Response),
    /// The unlink itself failed.
    Io(std::io::Error),
}

impl UnlinkError {
    fn into_delete_error(self, req: &RawRequest) -> DeleteError {
        match self {
            UnlinkError::Refused(response) => DeleteError::Refused(response),
            UnlinkError::Io(error) => DeleteError::Failed(Response::error(
                &req.id,
                "io_error",
                format!("delete_file: failed to delete: {error}"),
            )),
        }
    }
}

/// Points inside [`unlink_pinned`] where a test can change the filesystem.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UnlinkStage {
    /// After the caller's authorization, before the parent directory (Unix)
    /// or the entry itself (Windows) is opened.
    BeforePin,
    /// After the parent directory was opened (Unix), before it is located.
    #[cfg(unix)]
    Pinned,
    /// After the opened directory or entry was located, before that location
    /// is authorized.
    BeforeAuthorize,
    /// After that location is authorized, before the open directory or entry
    /// is checked against it again.
    AfterAuthorize,
    /// After every check, right before the entry is removed.
    BeforeUnlink,
}

#[cfg(test)]
type UnlinkSeam = Box<dyn FnMut(UnlinkStage)>;

#[cfg(test)]
thread_local! {
    static UNLINK_SEAM: std::cell::RefCell<Option<UnlinkSeam>> =
        const { std::cell::RefCell::new(None) };
}

/// Run `seam` at each [`UnlinkStage`] of this thread's single-entry deletes
/// until the returned guard is dropped.
#[cfg(test)]
#[cfg_attr(not(any(unix, windows)), allow(dead_code))]
pub(crate) fn install_unlink_seam_for_test(seam: UnlinkSeam) -> impl Drop {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            UNLINK_SEAM.with(|current| {
                current.borrow_mut().take();
            });
        }
    }
    UNLINK_SEAM.with(|current| *current.borrow_mut() = Some(seam));
    Reset
}

#[cfg(test)]
pub(crate) fn unlink_seam(stage: UnlinkStage) {
    UNLINK_SEAM.with(|current| {
        if let Some(seam) = current.borrow_mut().as_mut() {
            seam(stage);
        }
    });
}

/// A path that ends in `..` or is a filesystem root names no single entry
/// inside a directory, so there is nothing a pinned unlink can bind to.
#[cfg(any(unix, windows))]
fn no_entry_name(req: &RawRequest, path: &Path) -> UnlinkError {
    UnlinkError::Refused(Response::error(
        &req.id,
        "invalid_request",
        format!(
            "delete_file: '{}' does not name an entry inside a directory",
            path.display()
        ),
    ))
}

#[cfg(any(unix, windows))]
fn location_unknown(req: &RawRequest) -> UnlinkError {
    UnlinkError::Refused(Response::error(
        &req.id,
        "path_changed",
        aft_base::opened_floor::LOCATION_UNKNOWN,
    ))
}

/// The device and inode of `name` in the open `directory`, without following a
/// symlink. `None` when there is no such entry.
#[cfg(unix)]
fn entry_identity(directory: &std::fs::File, name: &std::ffi::CStr) -> Option<(u64, u64)> {
    use std::os::fd::AsRawFd;
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: an open directory, a NUL-terminated name and a writable result.
    let status = unsafe {
        libc::fstatat(
            directory.as_raw_fd(),
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    // SAFETY: a successful fstatat initialized the structure.
    (status == 0)
        .then(|| unsafe { stat.assume_init() })
        .map(|stat| (stat.st_dev as u64, stat.st_ino as u64))
}

/// Remove one non-directory entry (a file, symlink or socket; a symlink itself,
/// never its target) at an authorized `path`.
///
/// A plain `remove_file(path)` walks the whole path again, so if a directory
/// on it were swapped (for example renamed away and replaced by a symlink to
/// somewhere else) after authorization, the unlink would land in a different
/// directory. Instead the parent directory is opened and held, its actual
/// location is authorized for this entry, the held directory is checked to
/// still be the one the policy judged, and the entry is unlinked relative to
/// that open directory. Swaps after that check cannot move the unlink.
#[cfg(unix)]
fn unlink_pinned(
    req: &RawRequest,
    ctx: &AppContext,
    path: &Path,
    open_files: &mut OpenFileCheck,
    seen: &super::delete_tree::EntryVersion,
) -> Result<(), UnlinkError> {
    use aft_base::call_places::{held_folder, plain};
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;
    let Some(name) = path.file_name() else {
        return Err(no_entry_name(req, path));
    };
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    #[cfg(test)]
    unlink_seam(UnlinkStage::BeforePin);
    let directory = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(parent)
        .map_err(UnlinkError::Io)?;
    let changed = || {
        UnlinkError::Refused(Response::error(
            &req.id,
            "path_changed",
            format!(
                "delete_file: the directory holding '{}' changed while it was being deleted; nothing was deleted",
                path.display()
            ),
        ))
    };
    #[cfg(test)]
    unlink_seam(UnlinkStage::Pinned);
    // Ask the open directory itself where it is. Resolving the parent path
    // again would ask whatever stands there now, and a folder that keeps
    // changing places with a link could give the right answer each time.
    let located = held_folder(&directory, parent).map_err(|_| location_unknown(req))?;
    #[cfg(test)]
    unlink_seam(UnlinkStage::BeforeAuthorize);
    // Authorize the entry at that location. The policy resolves the path
    // again, so a swap after the check above could make it judge a different
    // directory than the one held open.
    let (_, judged) = ctx
        .authorize_delete_location(&req.id, &located.join(name))
        .map_err(UnlinkError::Refused)?;
    #[cfg(test)]
    unlink_seam(UnlinkStage::AfterAuthorize);
    // So check again: the directory the policy judged must be the located
    // one, and the directory held open must still be there. Only then is the
    // open directory known to be an authorized location.
    if judged.parent().map(plain).as_ref() != Some(&located)
        || held_folder(&directory, parent).ok().as_ref() != Some(&located)
    {
        return Err(changed());
    }
    #[cfg(test)]
    unlink_seam(UnlinkStage::BeforeUnlink);
    let name = std::ffi::CString::new(name.as_bytes()).map_err(|error| {
        UnlinkError::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, error))
    })?;
    open_files
        .check_entry(req, ctx, path, &judged, || {
            entry_identity(&directory, &name)
        })
        .map_err(UnlinkError::Refused)?;
    crate::edit::remote_links::check_at(directory.as_raw_fd(), &name, path)
        .map_err(UnlinkError::Io)?;
    let watched = aft_base::settings_notes::watch(path);
    let current = super::delete_tree::stat_entry(&directory, &name).map_err(UnlinkError::Io)?;
    if !seen.matches(&current, None) {
        return Err(entry_changed(req, path));
    }
    // SAFETY: `directory` is an open descriptor for the whole call and `name`
    // is a NUL-terminated single path component.
    if unsafe { libc::unlinkat(directory.as_raw_fd(), name.as_ptr(), 0) } != 0 {
        return Err(UnlinkError::Io(std::io::Error::last_os_error()));
    }
    if let Some(watched) = watched {
        watched.removed();
    }
    Ok(())
}

/// Remove one non-directory entry at an authorized `path` through a handle to
/// the entry itself, so no later path walk can redirect the delete.
///
/// The entry is opened without following a final symlink or junction
/// (`FILE_FLAG_OPEN_REPARSE_POINT`), with `DELETE` access. Where the open
/// entry really is comes from `GetFinalPathNameByHandleW`. That location is
/// authorized, the handle is checked to still sit at the location the policy
/// judged, and the delete is set on the handle with
/// `SetFileInformationByHandle` (POSIX semantics where the volume supports
/// them, otherwise delete-on-close). A mismatch refuses with `path_changed`.
#[cfg(windows)]
fn unlink_pinned(
    req: &RawRequest,
    ctx: &AppContext,
    path: &Path,
    open_files: &mut OpenFileCheck,
    seen: &super::delete_tree::EntryVersion,
) -> Result<(), UnlinkError> {
    use crate::commands::delete_tree::win::{dispose, location, open_entry};
    let changed = || entry_changed(req, path);
    if path.file_name().is_none() {
        return Err(no_entry_name(req, path));
    }
    #[cfg(test)]
    unlink_seam(UnlinkStage::BeforePin);
    let entry = open_entry(path).map_err(UnlinkError::Io)?;
    // A single-entry delete never removes a directory; one that appeared at
    // this path since the caller looked is a different entry. A junction or
    // directory symlink is a link entry, not a directory, and is removed
    // itself.
    if entry.metadata().map_err(UnlinkError::Io)?.is_dir() {
        return Err(changed());
    }
    let located = location(&entry, path).map_err(|_| location_unknown(req))?;
    #[cfg(test)]
    unlink_seam(UnlinkStage::BeforeAuthorize);
    let (_, judged) = ctx
        .authorize_delete_location(&req.id, &located)
        .map_err(UnlinkError::Refused)?;
    #[cfg(test)]
    unlink_seam(UnlinkStage::AfterAuthorize);
    // The handle must still be at the location the policy judged.
    if crate::path_identity::normalize_path(&judged) != located
        || location(&entry, path).ok().as_deref() != Some(located.as_path())
    {
        return Err(changed());
    }
    #[cfg(test)]
    unlink_seam(UnlinkStage::BeforeUnlink);
    open_files
        .check_entry(req, ctx, path, &judged, || None)
        .map_err(UnlinkError::Refused)?;
    crate::edit::remote_links::check_open(&entry, path).map_err(UnlinkError::Io)?;
    let watched = aft_base::settings_notes::watch(path);
    if !seen.matches(&entry) {
        return Err(changed());
    }
    dispose(&entry).map_err(UnlinkError::Io)?;
    drop(entry);
    if let Some(watched) = watched {
        watched.removed();
    }
    Ok(())
}

#[cfg(any(unix, windows))]
fn entry_changed(req: &RawRequest, path: &Path) -> UnlinkError {
    UnlinkError::Refused(Response::error(
        &req.id,
        "path_changed",
        format!(
            "delete_file: '{}' changed while it was being deleted; nothing was deleted",
            path.display()
        ),
    ))
}

/// Targets that are neither Unix nor Windows have no way to delete through a
/// handle bound to the authorized entry, so a single-entry delete is refused
/// rather than done by path.
#[cfg(not(any(unix, windows)))]
fn unlink_pinned(
    req: &RawRequest,
    _ctx: &AppContext,
    path: &Path,
    _open_files: &mut OpenFileCheck,
    _seen: &super::delete_tree::EntryVersion,
) -> Result<(), UnlinkError> {
    Err(UnlinkError::Refused(Response::error(
        &req.id,
        "delete_unsupported",
        format!(
            "delete_file: '{}' cannot be deleted safely on this platform",
            path.display()
        ),
    )))
}

#[cfg(unix)]
fn file_link_count(metadata: &std::fs::Metadata) -> u64 {
    metadata.nlink()
}

#[cfg(not(unix))]
fn file_link_count(_metadata: &std::fs::Metadata) -> u64 {
    1
}

fn detached_hard_link_warning(path: &str) -> String {
    format!(
        "{path}: this file was hard-linked to paths outside this delete; undo restores its content as an independent copy that no longer shares data with them"
    )
}

fn socket_warning(path: &str) -> String {
    format!(
        "{path}: socket deleted and not restorable by undo (a socket holds no data, and one recreated by undo would have no process listening on it)"
    )
}

/// Recursively delete a directory after backing up every entry inside.
///
/// The tree is walked once into a manifest, without following symlinks or
/// entering another filesystem. Every entry is backed up under the same
/// `op_id`, so a single `aft_safety undo` restores the whole tree: directories
/// (including empty ones, with their modes), file contents, hard links
/// (relinked), and symlinks (their exact target text, never the target).
/// Sockets are deleted with a warning that undo does not restore them. Mount
/// points, FIFOs, device nodes and symlinks undo cannot recreate exactly are
/// refused before anything is backed up or deleted.
fn delete_directory(
    req: &RawRequest,
    ctx: &AppContext,
    (path, identity): (&Path, &Path),
    original: &str,
    op_id: &str,
    budget: &mut RecursiveDeleteBackupBudget,
    no_backup: Option<crate::backup::BackupSkippedReason>,
    open_files: &mut OpenFileCheck,
) -> Result<serde_json::Value, DeleteError> {
    // A vanished mounted child can make std::fs::ReadDir::drop panic after
    // closedir returns ENXIO, aborting the daemon. Capture the root device
    // before walking so the walk never crosses it.
    let boundary = crate::walk_boundary::DeviceBoundary::for_root(path).map_err(|e| {
        Response::error(
            &req.id,
            "io_error",
            format!(
                "delete_file: failed to establish filesystem boundary for '{}': {}",
                original, e
            ),
        )
    })?;
    let policy = ctx.access_policy(&req.id)?;
    // The walk keeps the caller's spelling for backups and replies. Judge each
    // child under the authorized root so a symlinked parent or `..` cannot
    // hide that the child is in CortexKit data.
    let entry_denial = |entry: &Path| {
        if no_backup.is_some() {
            if let Err(error) = crate::backup::check_mutation_storage(entry) {
                return Some(error.to_string());
            }
        }
        let child = entry
            .strip_prefix(path)
            .expect("entry belongs to the walk root");
        policy.cortexkit_tree_entry_denial(&identity.join(child))
    };
    if let Some(reason) = no_backup {
        return delete_directory_without_backups(
            req,
            ctx,
            (path, identity),
            original,
            op_id,
            &boundary,
            reason,
            &entry_denial,
            open_files,
        );
    }

    let manifest = match walk_tree(path, &boundary, budget, &entry_denial) {
        Ok(manifest) => manifest,
        Err(CollectError::DeniedFloor(message)) => {
            return Err(Response::error(&req.id, "denied_floor", message).into());
        }
        Err(CollectError::OverBudget(exceeded)) => {
            return Err(over_budget_response(req, original, exceeded, budget).into());
        }
        Err(CollectError::Io(e)) => {
            return Err(Response::error(
                &req.id,
                if e.kind() == std::io::ErrorKind::Interrupted {
                    "request_cancelled"
                } else {
                    "io_error"
                },
                format!(
                    "delete_file: failed to walk directory '{}': {}",
                    original, e
                ),
            )
            .into());
        }
    };
    if !manifest.unsupported.is_empty() {
        log_refusal(
            "unsupported_directory_contents",
            path,
            &manifest.unsupported_counts(),
        );
        return Err(Response::error(
            &req.id,
            "unsupported_directory_contents",
            unsupported_contents_message(&manifest),
        )
        .into());
    }

    approval::check_tree(req, path, &manifest)?;
    track_deleted_tree_files(&manifest, path, identity);
    let file_plan = plan_file_backups(&manifest);
    let mut warnings = Vec::new();
    let mut backup_ids: Vec<String> = Vec::new();
    let mut backed_up_paths: Vec<PathBuf> = Vec::new();
    let description = "delete_file: pre-delete backup (directory contents)";
    let backup_syncs = crate::durability::SyncGroup::new();
    // Entries are backed up in walk order: each directory before its
    // contents, and each hard link after the path whose content it shares.
    for entry in &manifest.entries {
        if let Err(error) = crate::bounded_io::check_request_deadline(path, capture_now()) {
            discard_delete_backups(ctx, req.session(), op_id, &backed_up_paths);
            return Err(Response::error(
                &req.id,
                crate::bounded_io::timeout_code(&error),
                error.to_string(),
            )
            .into());
        }
        if crate::executor::current_job_cancelled() {
            discard_delete_backups(ctx, req.session(), op_id, &backed_up_paths);
            return Err(Response::error_with_data(
                req.id.clone(),
                "request_cancelled",
                "delete_file: request cancelled during backup; nothing deleted",
                serde_json::json!({"complete": false, "files_deleted": 0, "remaining_root": original}),
            ).into());
        }
        let entry_path = entry.path.as_path();
        #[cfg(test)]
        DELETE_OPERATIONS.with(|ops| ops.borrow_mut().snapshots += 1);
        let display = entry_path.display().to_string();
        let snapshot = match entry.kind {
            NodeKind::Directory => ctx.backup().lock().snapshot_directory_with_op(
                req.session(),
                entry_path,
                description,
                op_id,
            ),
            NodeKind::Symlink => {
                edit::auto_backup(ctx, req.session(), entry_path, description, Some(op_id))
            }
            NodeKind::Socket => {
                warnings.push(socket_warning(&display));
                Ok(None)
            }
            NodeKind::Unbacked => unreachable!("backup manifests never contain unbacked leaves"),
            NodeKind::File { .. } => match file_plan.get(&entry.path) {
                Some(FileBackup::LinkTo(first)) => ctx.backup().lock().snapshot_hard_link_with_op(
                    req.session(),
                    entry_path,
                    first,
                    description,
                    op_id,
                ),
                Some(FileBackup::Content { detached: true }) => {
                    warnings.push(detached_hard_link_warning(&display));
                    ctx.backup().lock().snapshot_detached_hard_link_with_op(
                        req.session(),
                        entry_path,
                        description,
                        op_id,
                    )
                }
                _ => edit::auto_backup(ctx, req.session(), entry_path, description, Some(op_id)),
            },
        };
        match snapshot {
            Ok(Some(id)) => {
                backup_ids.push(id);
                backed_up_paths.push(entry.path.clone());
            }
            Ok(None) => {}
            Err(e) => {
                // Nothing has been deleted yet, so snapshots already captured
                // by this failed request must not enter undo history.
                discard_delete_backups(ctx, req.session(), op_id, &backed_up_paths);
                return Err(Response::error(
                    &req.id,
                    e.code(),
                    format!(
                        "delete_file: backup failed for '{}' inside '{}': {}",
                        display, original, e
                    ),
                )
                .into());
            }
        }
        crate::tool_progress::report();
    }

    if let Err(error) = crate::bounded_io::check_request_deadline(path, capture_now()) {
        discard_delete_backups(ctx, req.session(), op_id, &backed_up_paths);
        return Err(Response::error(
            &req.id,
            crate::bounded_io::timeout_code(&error),
            error.to_string(),
        )
        .into());
    }
    if let Err(error) = backup_syncs.finish() {
        discard_delete_backups(ctx, req.session(), op_id, &backed_up_paths);
        return Err(Response::error(
            &req.id,
            "io_error",
            format!(
                "delete_file: backup failed for '{}' inside '{}': {}",
                original, original, error
            ),
        )
        .into());
    }

    #[cfg(debug_assertions)]
    inject_entry_for_tests(path);

    let mut authorize = |root: &Path| {
        let (_, judged) = ctx.authorize_delete_location(&req.id, root)?;
        open_files.check_tree(req, ctx, root, &judged, &manifest)?;
        Ok(judged)
    };
    if let Err(mut stopped) = delete_recorded_tree(&manifest, &req.id, &mut authorize) {
        if let Some(refusal) = stopped.refusal.take() {
            // The root could not be bound to an authorized location, so
            // nothing was deleted and no backup belongs in undo history.
            discard_delete_backups(ctx, req.session(), op_id, &backed_up_paths);
            return Err(DeleteError::Refused(refusal));
        }
        // Keep backups for entries that are gone, so undo can bring them back,
        // and discard those for entries still present, so undo does not
        // overwrite them with an older copy.
        let not_deleted_paths = backed_up_paths
            .iter()
            .filter(|entry_path| std::fs::symlink_metadata(entry_path).is_ok())
            .cloned()
            .collect::<Vec<_>>();
        discard_delete_backups(ctx, req.session(), op_id, &not_deleted_paths);
        for entry in &manifest.entries {
            if entry.kind != NodeKind::Directory && std::fs::symlink_metadata(&entry.path).is_err()
            {
                ctx.lsp_notify_watched_config_file(&entry.path, FileChangeType::DELETED);
            }
        }
        crate::slog_warn!(
            "delete_file stopped recursive delete of '{}' partway at '{}': {}",
            original,
            stopped.path.display(),
            stopped.reason
        );
        return Err(Response::error_with_data(
            req.id.clone(),
            if stopped.cancelled { "request_cancelled" } else if stopped.changed { "path_changed" } else { "io_error" },
            format!(
                "delete_file: stopped deleting '{}' partway: could not remove '{}': {}. Entries already removed can be restored with undo; '{}' and whatever still holds it were left in place.",
                original,
                stopped.path.display(),
                stopped.reason,
                stopped.path.display()
            ),
            serde_json::json!({
                "partial": true,
                "complete": false,
                "files_deleted": stopped.files_deleted,
                "directories_deleted": stopped.directories_deleted,
                "remaining_entries": manifest.entries.len() - stopped.files_deleted - stopped.directories_deleted,
                "remaining_root": original,
                "stopped_at": stopped.path.display().to_string(),
            }),
        ).into());
    }

    budget.files_left = budget.files_left.saturating_sub(manifest.entries_counted);
    budget.bytes_left = budget.bytes_left.saturating_sub(manifest.bytes_counted);

    // Notify LSP for every entry that disappeared so watched-file diagnostics
    // refresh.
    let mut files_deleted = 0usize;
    let mut directories_deleted = 0usize;
    for entry in &manifest.entries {
        if entry.kind == NodeKind::Directory {
            directories_deleted += 1;
        } else {
            files_deleted += 1;
            ctx.lsp_notify_watched_config_file(&entry.path, FileChangeType::DELETED);
        }
    }

    log::debug!(
        "delete_file: recursively removed directory '{}' ({} file(s), {} directories)",
        original,
        files_deleted,
        directories_deleted
    );

    let mut result = serde_json::json!({
        "file": original,
        "deleted": true,
        "is_directory": true,
        "files_deleted": files_deleted,
        "directories_deleted": directories_deleted,
        "backup_ids": backup_ids,
    });
    if !warnings.is_empty() {
        result["warnings"] = serde_json::json!(warnings);
    }
    edit::attach_backup_skipped_reason(&mut result, ctx, req.session(), op_id, None);
    Ok(result)
}

/// Test hook for the race between backup and removal: in debug builds, when
/// `AFT_TEST_RECURSIVE_DELETE_INJECT` names a path relative to the tree root,
/// create that file after the backups and before anything is removed.
#[cfg(debug_assertions)]
fn inject_entry_for_tests(root: &Path) {
    if let Some(relative) = std::env::var_os("AFT_TEST_RECURSIVE_DELETE_INJECT") {
        let _ = std::fs::write(root.join(relative), "created during the delete");
    }
}

fn discard_delete_backups(ctx: &AppContext, session: &str, op_id: &str, paths: &[PathBuf]) {
    // No source was removed for these snapshots. Discard needs no device-cache
    // barrier: a crash may retain a pre-delete snapshot, but cannot lose source
    // bytes. Successful undo still uses its normal durable completion commit.
    let _discard_syncs = crate::durability::SyncGroup::new();
    let mut backup = ctx.backup().lock();
    for path in paths {
        backup.discard_latest_operation_entry_for_path(session, op_id, path);
    }
}

fn capture_now() -> std::time::Instant {
    #[cfg(test)]
    if let Some(now) = CAPTURE_CLOCK.with(|clock| clock.borrow_mut().as_mut().map(|clock| clock()))
    {
        return now;
    }
    std::time::Instant::now()
}

fn track_deleted_tree_files(manifest: &TreeManifest, path: &Path, resolved_root: &Path) {
    crate::concurrent_change::add_resolved_write_paths(manifest.entries.iter().filter_map(
        |entry| {
            if matches!(entry.kind, NodeKind::File { .. }) {
                let child = entry
                    .path
                    .strip_prefix(path)
                    .expect("entry belongs to the walk root");
                Some(resolved_root.join(child))
            } else {
                None
            }
        },
    ));
}

/// Recursively delete a directory none of whose entries would be backed up
/// (it is under a system temp directory, or backups are disabled).
///
/// With no undo to keep whole, symlinks, hard links, empty directories and
/// special files need no refusal and there is no copy to budget. A directory
/// on another filesystem is still refused: removing the tree would descend into
/// it and delete that filesystem's contents.
fn delete_directory_without_backups(
    req: &RawRequest,
    ctx: &AppContext,
    (path, resolved_root): (&Path, &Path),
    original: &str,
    op_id: &str,
    boundary: &crate::walk_boundary::DeviceBoundary,
    reason: crate::backup::BackupSkippedReason,
    entry_denial: &dyn Fn(&Path) -> Option<String>,
    open_files: &mut OpenFileCheck,
) -> Result<serde_json::Value, DeleteError> {
    let mut manifest = TreeManifest::default();
    let metadata = std::fs::symlink_metadata(path).ok();
    manifest.entries.push(TreeEntry::record(
        path.to_path_buf(),
        NodeKind::Directory,
        metadata.as_ref(),
    ));
    let mut mounts = Vec::new();
    let mut visits = 0;
    collect_for_unbacked_delete(
        path, boundary, &mut manifest, &mut mounts, &mut visits, entry_denial,
    )
    .map_err(|error| match error {
            CollectError::DeniedFloor(message) => Response::error(&req.id, "denied_floor", message),
            CollectError::OverBudget(_) => unreachable!("the unbacked walk has no backup budget"),
            CollectError::Io(e) => Response::error_with_data(
                req.id.clone(),
                if e.kind() == std::io::ErrorKind::Interrupted { "request_cancelled" } else { "io_error" },
                format!(
                    "delete_file: failed to walk directory '{}': {}",
                    original, e
                ),
                serde_json::json!({"complete": false, "files_deleted": 0, "remaining_root": original, "remaining_entries": null}),
            ),
    })?;
    if !mounts.is_empty() {
        log_refusal(
            "unsupported_directory_contents",
            path,
            &[(UnsupportedKind::OtherFilesystem, mounts.len())],
        );
        return Err(Response::error(
            &req.id,
            "unsupported_directory_contents",
            other_filesystem_message(&mounts),
        )
        .into());
    }

    approval::check_tree(req, path, &manifest)?;
    track_deleted_tree_files(&manifest, path, resolved_root);
    // Reuse preflight instead of enumerating the tree again in remove_dir_all.
    // Descriptor-relative removal never follows links and can stop between
    // entries, including for an explicit Cancel after some unlinks succeeded.
    let mut authorize = |root: &Path| {
        let (_, judged) = ctx.authorize_delete_location(&req.id, root)?;
        open_files.check_tree(req, ctx, root, &judged, &manifest)?;
        Ok(judged)
    };
    let mut stopped = delete_recorded_tree(&manifest, &req.id, &mut authorize).err();
    if let Some(refusal) = stopped
        .as_mut()
        .and_then(|stopped| std::mem::take(&mut stopped.refusal))
    {
        // The root could not be bound to an authorized location: nothing was
        // deleted.
        return Err(DeleteError::Refused(refusal));
    }
    ctx.backup()
        .lock()
        .record_skipped_without_snapshot(req.session(), path, op_id, reason);
    let files = manifest
        .entries
        .iter()
        .filter(|entry| entry.kind != NodeKind::Directory)
        .count();
    let directories = manifest.entries.len() - files;
    // External temp trees do not belong to this actor's workspace. Sending
    // thousands of config probes (including global TS invalidations) for them
    // cannot refresh its indexes and needlessly competes for LSP/config locks.
    if !outside_project_root(ctx, path) {
        for entry in &manifest.entries {
            if entry.kind != NodeKind::Directory
                && (stopped.is_none() || std::fs::symlink_metadata(&entry.path).is_err())
            {
                #[cfg(test)]
                DELETE_OPERATIONS.with(|ops| ops.borrow_mut().notifications += 1);
                ctx.lsp_notify_watched_config_file(&entry.path, FileChangeType::DELETED);
            }
        }
    }
    if let Some(stopped) = stopped {
        crate::slog_warn!(
            "delete_file stopped unbacked delete root='{}' at='{}' cancelled={} files_deleted={} directories_deleted={} remaining_recorded_entries={}: {}",
            original, stopped.path.display(), stopped.cancelled, stopped.files_deleted,
            stopped.directories_deleted,
            manifest.entries.len() - stopped.files_deleted - stopped.directories_deleted,
            stopped.reason
        );
        return Err(Response::error_with_data(req.id.clone(),
            if stopped.cancelled { "request_cancelled" } else if stopped.changed { "path_changed" } else { "io_error" },
            format!("delete_file: stopped deleting '{original}' at '{}': {}. Removed {} file(s) and {} directories; {} recorded entries remain at '{original}'. No undo is available.",
                stopped.path.display(), stopped.reason, stopped.files_deleted, stopped.directories_deleted,
                manifest.entries.len() - stopped.files_deleted - stopped.directories_deleted),
            serde_json::json!({
                "file": original, "partial": stopped.files_deleted + stopped.directories_deleted > 0,
                "complete": false, "files_deleted": stopped.files_deleted,
                "directories_deleted": stopped.directories_deleted,
                "remaining_entries": manifest.entries.len() - stopped.files_deleted - stopped.directories_deleted,
                "remaining_root": original, "stopped_at": stopped.path,
                "backup_skipped_reason": reason.as_str(),
            })).into());
    }

    let mut result = serde_json::json!({
        "file": original,
        "deleted": true,
        "is_directory": true,
        "files_deleted": files,
        "directories_deleted": directories,
        "backup_ids": Vec::<String>::new(),
    });
    edit::attach_backup_skipped_reason(&mut result, ctx, req.session(), op_id, None);
    Ok(result)
}

/// Collect every non-directory entry (for change notifications) and every
/// directory on another filesystem, without following symlinks.
fn collect_for_unbacked_delete(
    dir: &Path,
    boundary: &crate::walk_boundary::DeviceBoundary,
    manifest: &mut TreeManifest,
    mounts: &mut Vec<String>,
    visits: &mut usize,
    entry_denial: &dyn Fn(&Path) -> Option<String>,
) -> Result<(), CollectError> {
    for entry in std::fs::read_dir(dir)? {
        *visits += 1;
        if crate::executor::current_job_cancellation().is_some_and(|token| {
            token.cancel_already_requested()
                || (*visits % 64 == 1 && token.cancel_requested_before_commit())
        }) {
            return Err(std::io::Error::from(std::io::ErrorKind::Interrupted).into());
        }
        let entry = entry?;
        #[cfg(test)]
        DELETE_OPERATIONS.with(|ops| ops.borrow_mut().entries += 1);
        let path = entry.path();
        if let Some(message) = entry_denial(&path) {
            return Err(CollectError::DeniedFloor(message));
        }
        // Neither `DirEntry::file_type` nor `DirEntry::metadata` follows
        // symlinks. The identity lets the delete refuse an entry that was
        // replaced after this walk instead of unlinking it by name.
        let metadata = entry.metadata()?;
        crate::tool_progress::report();
        if entry.file_type()?.is_dir() {
            if boundary.should_descend(&path)? {
                manifest.entries.push(TreeEntry::record(
                    path.clone(),
                    NodeKind::Directory,
                    Some(&metadata),
                ));
                collect_for_unbacked_delete(
                    &path,
                    boundary,
                    manifest,
                    mounts,
                    visits,
                    entry_denial,
                )?;
            } else {
                mounts.push(path.display().to_string());
            }
        } else {
            manifest
                .entries
                .push(TreeEntry::record(path, NodeKind::Unbacked, Some(&metadata)));
        }
    }
    Ok(())
}

fn other_filesystem_message(paths: &[String]) -> String {
    let mut message = format!(
        "{} refuses to delete a directory tree that contains a mount point of another filesystem: removing the tree would delete that filesystem's contents. Unmount it first.",
        aft_base::host_tool_names::reply_tool_name("aft_delete")
    );
    append_offending_paths(&mut message, paths);
    message
}

#[cfg(test)]
mod reply_tests {
    #[test]
    fn reply_catalog_mount_refusal_keeps_the_path() {
        aft_base::host_tool_names::for_each_reply_catalog(|catalog, bare| {
            let name = if bare { "delete" } else { "aft_delete" };
            assert_eq!(super::other_filesystem_message(&["aft_delete".into()]), format!("{name} refuses to delete a directory tree that contains a mount point of another filesystem: removing the tree would delete that filesystem's contents. Unmount it first. Offending path(s): aft_delete"), "{catalog}");
        });
    }
}

fn append_offending_paths(message: &mut String, paths: &[String]) {
    const MAX_PATHS: usize = 5;
    message.push_str(" Offending path(s): ");
    message.push_str(
        &paths
            .iter()
            .take(MAX_PATHS)
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(", "),
    );
    if paths.len() > MAX_PATHS {
        message.push_str(&format!(", ... and {} more", paths.len() - MAX_PATHS));
    }
}

fn unsupported_contents_message(manifest: &TreeManifest) -> String {
    let mut kinds = manifest
        .unsupported_counts()
        .into_iter()
        .map(|(kind, _)| unsupported_kind_reason(kind))
        .collect::<Vec<_>>();
    kinds.dedup();
    let mut message = format!(
        "{} with recursive: true refuses this directory tree because it contains entries undo cannot restore or that removing would reach beyond the tree: {}. Nothing was deleted.",
        aft_base::host_tool_names::reply_tool_name("aft_delete"), kinds.join("; ")
    );
    let paths = manifest
        .unsupported
        .iter()
        .map(|(path, _)| path.display().to_string())
        .collect::<Vec<_>>();
    append_offending_paths(&mut message, &paths);
    message
}

/// Plain-language reason a kind of entry is refused.
fn unsupported_kind_reason(kind: UnsupportedKind) -> &'static str {
    match kind {
        UnsupportedKind::OtherFilesystem => {
            "a mount point of another filesystem (removing it would delete that filesystem's contents; unmount it first)"
        }
        UnsupportedKind::Fifo => "a named pipe (FIFO), which undo does not recreate",
        UnsupportedKind::Device => {
            "a device node, which undo could not recreate without special privileges"
        }
        UnsupportedKind::SymlinkNonUtf8Target | UnsupportedKind::WindowsSymlink => {
            "a symlink undo cannot recreate exactly"
        }
        UnsupportedKind::Other => "a special file undo cannot recreate",
    }
}

fn unsupported_symlink_reason(kind: UnsupportedKind) -> &'static str {
    match kind {
        UnsupportedKind::SymlinkNonUtf8Target => {
            "its target is not valid UTF-8, and undo could not recreate it exactly"
        }
        UnsupportedKind::WindowsSymlink => {
            "undo cannot yet recreate symlinks on Windows with their file or directory type"
        }
        other => unsupported_kind_reason(other),
    }
}

/// Log a refusal with its code and how many offending entries of each kind
/// it found, so refusals can be counted from the daemon log.
fn log_refusal(code: &str, target: &Path, counts: &[(UnsupportedKind, usize)]) {
    let counts = counts
        .iter()
        .map(|(kind, count)| format!("{}={}", kind.as_str(), count))
        .collect::<Vec<_>>()
        .join(" ");
    crate::slog_warn!(
        "delete_file refused '{}': code={} offending: {}",
        target.display(),
        code,
        counts
    );
}

fn budget_for_request(ctx: &AppContext) -> RecursiveDeleteBackupBudget {
    let backup = ctx.backup().lock();
    let policy = crate::backup::BackupPolicy {
        enabled: !matches!(
            backup.history_admission().require_generation(),
            Err(crate::error::AftError::BackupsDisabled)
        ),
        ..backup.policy()
    };
    RecursiveDeleteBackupBudget::new(
        policy,
        crate::backup::RECURSIVE_DELETE_BACKUP_MAX_FILES,
        crate::backup::RECURSIVE_DELETE_BACKUP_MAX_BYTES,
    )
}
fn format_mib(bytes: u64) -> String {
    format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
}

fn over_budget_response(
    req: &RawRequest,
    original: &str,
    exceeded: BudgetExceeded,
    budget: &RecursiveDeleteBackupBudget,
) -> Response {
    let max_files = crate::backup::RECURSIVE_DELETE_BACKUP_MAX_FILES;
    let max_bytes = crate::backup::RECURSIVE_DELETE_BACKUP_MAX_BYTES;
    // Earlier directories in the same batch call already spent part of the
    // budget; say so, or the numbers below would not add up for the caller.
    let used_files = max_files.saturating_sub(budget.files_left);
    let used_bytes = max_bytes.saturating_sub(budget.bytes_left);
    let counted = match exceeded.limit {
        BudgetLimit::Files => format!("at least {} entries", exceeded.files_counted),
        BudgetLimit::Bytes => format!(
            "at least {} in {} entries",
            format_mib(exceeded.bytes_counted),
            exceeded.files_counted
        ),
    };
    let earlier = if used_files > 0 || used_bytes > 0 {
        format!(
            " Earlier directories in this call already used {} entries and {}.",
            used_files,
            format_mib(used_bytes)
        )
    } else {
        String::new()
    };
    crate::slog_warn!(
        "delete_file refused recursive delete of '{}': code=recursive_delete_backup_too_large limit={} entries_counted_at_least={} bytes_counted_at_least={}",
        original,
        match exceeded.limit {
            BudgetLimit::Files => "entries",
            BudgetLimit::Bytes => "bytes",
        },
        exceeded.files_counted,
        exceeded.bytes_counted
    );
    Response::error_with_data(
        req.id.clone(),
        "recursive_delete_backup_too_large",
        format!(
            "delete_file: refusing to delete '{original}': its undo backup would record {counted} \
             (limit per call: {max_files} entries, counting files, directories and links, and {}); \
             counting stopped at the limit.{earlier} \
              Nothing was deleted. Delete it in smaller pieces to keep undo{hint}.",
            format_mib(max_bytes),
            hint = aft_base::tool_gate::reply_hint(
                "bash",
                ", or, when no undo is needed, remove it with bash `rm -rf`"
            ),
        ),
        serde_json::json!({
            "limit": match exceeded.limit {
                BudgetLimit::Files => "files",
                BudgetLimit::Bytes => "bytes",
            },
            "files_counted_at_least": exceeded.files_counted,
            "bytes_counted_at_least": exceeded.bytes_counted,
            "max_files": max_files,
            "max_bytes": max_bytes,
            "counting_stopped_early": true,
        }),
    )
}
