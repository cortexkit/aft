use super::*;
use crate::backup::BackupSkippedReason;
use crate::commands::{delete_tree::EntryVersion, edit_approval};
use std::{collections::BTreeMap, sync::Arc};

type Versions = BTreeMap<PathBuf, EntryVersion>;

#[derive(PartialEq, Eq)]
struct Target {
    location: PathBuf,
    version: Option<EntryVersion>,
    tree: Option<Versions>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct DeleteApproval(Arc<BTreeMap<PathBuf, Target>>);

impl DeleteApproval {
    pub fn entry_count(&self) -> usize {
        self.0
            .values()
            .map(|target| target.tree.as_ref().map_or(1, Versions::len))
            .sum()
    }
}

pub fn preview_personal_delete(
    req: &RawRequest,
    ctx: &AppContext,
) -> Result<DeleteApproval, Response> {
    let recursive = req
        .params
        .get("recursive")
        .and_then(crate::subc_translate::model_boolean)
        .unwrap_or(false);
    observe(req, ctx, recursive, None)
}

pub(super) fn check_all(
    req: &RawRequest,
    ctx: &AppContext,
    recursive: bool,
    skip: Option<BackupSkippedReason>,
) -> Result<(), Response> {
    let Some(approved) = edit_approval::approved_delete() else {
        return Ok(());
    };
    // The executor has exclusive write access for this project. Check every
    // target before backing up or unlinking any of them.
    match observe(req, ctx, recursive, skip) {
        Ok(current) if current == approved => Ok(()),
        Err(response) if crate::access_policy::closes_path(&response) => Err(response),
        _ => Err(edit_approval::stale(&req.id)),
    }
}

pub(super) fn check_target(
    req: &RawRequest,
    path: &Path,
    location: &Path,
    version: Option<&EntryVersion>,
) -> Result<(), DeleteError> {
    let Some(approved) = edit_approval::approved_delete() else {
        return Ok(());
    };
    if approved
        .0
        .get(path)
        .is_some_and(|target| target.location == location && version == target.version.as_ref())
    {
        Ok(())
    } else {
        Err(DeleteError::Refused(edit_approval::stale(&req.id)))
    }
}

pub(super) fn check_tree(
    req: &RawRequest,
    path: &Path,
    manifest: &TreeManifest,
) -> Result<(), DeleteError> {
    let Some(approved) = edit_approval::approved_delete() else {
        return Ok(());
    };
    if approved
        .0
        .get(path)
        .and_then(|target| target.tree.as_ref())
        .is_some_and(|versions| {
            manifest
                .approval_versions()
                .is_ok_and(|current| &current == versions)
        })
    {
        Ok(())
    } else {
        Err(DeleteError::Refused(edit_approval::stale(&req.id)))
    }
}

fn observe(
    req: &RawRequest,
    ctx: &AppContext,
    recursive: bool,
    skip: Option<BackupSkippedReason>,
) -> Result<DeleteApproval, Response> {
    let parsed = req.params["files"]
        .as_str()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
    let files = parsed.as_ref().unwrap_or(&req.params["files"]);
    let files = files
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_else(|| std::slice::from_ref(&req.params["file"]));
    let mut budget = budget_for_request(ctx);
    let mut targets = BTreeMap::new();
    for file in files.iter().filter_map(Value::as_str) {
        let (path, location) = ctx.authorize_delete_location(&req.id, Path::new(file))?;
        let inspect_error = |error| {
            Response::error(
                &req.id,
                "io_error",
                format!("delete_file: failed to inspect '{file}': {error}"),
            )
        };
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => Some(metadata),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(inspect_error(error)),
        };
        let tree = if recursive && metadata.as_ref().is_some_and(std::fs::Metadata::is_dir) {
            let boundary =
                crate::walk_boundary::DeviceBoundary::for_root(&path).map_err(inspect_error)?;
            let policy = ctx.access_policy(&req.id)?;
            let unbacked = skip
                .or_else(|| no_backup_reason(ctx, &path, true))
                .is_some();
            let check = |entry: &Path| {
                if unbacked {
                    if let Err(error) = crate::backup::check_mutation_storage(entry) {
                        return Some(error.to_string());
                    }
                }
                let relative = entry
                    .strip_prefix(&path)
                    .expect("entry is under the walked root");
                policy.cortexkit_tree_entry_denial(&location.join(relative))
            };
            let manifest = if unbacked {
                let mut manifest = TreeManifest::default();
                manifest.entries.push(TreeEntry::record(
                    path.clone(),
                    NodeKind::Directory,
                    metadata.as_ref(),
                ));
                let mut mounts = Vec::new();
                collect_for_unbacked_delete(
                    &path,
                    &boundary,
                    &mut manifest,
                    &mut mounts,
                    &mut 0,
                    &check,
                )
                .map_err(|error| walk_error(req, file, error, &budget))?;
                if !mounts.is_empty() {
                    return Err(Response::error(
                        &req.id,
                        "unsupported_directory_contents",
                        other_filesystem_message(&mounts),
                    ));
                }
                manifest
            } else {
                let manifest = walk_tree(&path, &boundary, &budget, &check)
                    .map_err(|error| walk_error(req, file, error, &budget))?;
                if !manifest.unsupported.is_empty() {
                    return Err(Response::error(
                        &req.id,
                        "unsupported_directory_contents",
                        unsupported_contents_message(&manifest),
                    ));
                }
                budget.files_left = budget.files_left.saturating_sub(manifest.entries_counted);
                budget.bytes_left = budget.bytes_left.saturating_sub(manifest.bytes_counted);
                manifest
            };
            Some(manifest.approval_versions().map_err(inspect_error)?)
        } else {
            None
        };
        let version = metadata.map(|meta| EntryVersion::observed(&path, &meta));
        targets.insert(
            path,
            Target {
                location,
                version,
                tree,
            },
        );
    }
    Ok(DeleteApproval(Arc::new(targets)))
}

fn walk_error(
    req: &RawRequest,
    file: &str,
    error: CollectError,
    budget: &RecursiveDeleteBackupBudget,
) -> Response {
    match error {
        CollectError::DeniedFloor(message) => Response::error(&req.id, "denied_floor", message),
        CollectError::OverBudget(exceeded) => over_budget_response(req, file, exceeded, budget),
        CollectError::Io(error) => Response::error(
            &req.id,
            if error.kind() == std::io::ErrorKind::Interrupted {
                "request_cancelled"
            } else {
                "io_error"
            },
            format!("delete_file: failed to walk directory '{file}': {error}"),
        ),
    }
}
