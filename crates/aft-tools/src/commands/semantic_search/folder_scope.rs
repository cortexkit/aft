use std::cell::RefCell;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::GenerationToken;
use crate::context::{AppContext, WorkerSearchTool};
use crate::git_root_resolution::{self, GitRootResolutionError, SearchPath};
use crate::grep_executor::{self, GrepParams, GrepScope};
use crate::pattern_compile::CompiledPattern;
use crate::protocol::{RawRequest, Response};
use crate::search_index::{GrepScanOrder, PathFilters};

pub(super) fn begin(
    req: &RawRequest,
    ctx: &AppContext,
    project_root: &Path,
) -> ControlFlow<Response, (Option<PathBuf>, Restore)> {
    let requested_path = req.params["path"]
        .as_str()
        .map(str::trim)
        .filter(|path| !path.is_empty());
    let (external_root, scope) = match requested_path
        .map(|raw| resolve(req, ctx, project_root, raw))
        .transpose()
    {
        Ok(Some(SearchPath::Root(root))) if root != project_root => (Some(root), None),
        Ok(Some(SearchPath::ProjectFolder(folder))) => (None, Some(Scope::Folder(folder.into()))),
        Ok(Some(SearchPath::File { path, root })) => (
            (root != project_root).then_some(root),
            Some(Scope::File(path.into())),
        ),
        Ok(_) => (None, None),
        Err(response) => return ControlFlow::Break(response),
    };
    crate::bounded_io::name_walk_root(
        external_root.as_deref().unwrap_or(project_root),
        requested_path.map(Path::new).unwrap_or(project_root),
    );
    if let Some(root) = external_root.as_deref() {
        // The external search re-resolves the file relative to its own root.
        // Pass an absolute path because the caller's relative path used a different root.
        if let Some(external) = crate::commands::data_search::ExternalSearch::of(ctx, root) {
            let mut scoped;
            let request = if let Some(Scope::File(file)) = &scope {
                scoped = req.clone();
                scoped.params["path"] = serde_json::json!(file.as_ref());
                &scoped
            } else {
                req
            };
            return ControlFlow::Break(super::external_data_layer_search(
                request, ctx, root, &external,
            ));
        }
        if matches!(scope, Some(Scope::File(_))) {
            return ControlFlow::Break(Response::error(
                &req.id,
                "file_scope_unavailable",
                "Search cannot scope to this file outside the project. Use grep with the same path.",
            ));
        }
    }
    ControlFlow::Continue((external_root, enter(scope)))
}

fn resolve(
    req: &RawRequest,
    ctx: &AppContext,
    project_root: &Path,
    raw: &str,
) -> Result<SearchPath, Response> {
    let requested = project_root.join(git_root_resolution::expand_tilde(raw));
    let validate = |path: &Path| {
        ctx.validate_search_path(&req.id, req.session(), path, WorkerSearchTool::AftSearch)
    };
    let storage = crate::policy_path::policy_path(&ctx.storage_dir());
    let is_protected = |path: &Path| {
        // Both the storage path and the candidate may have symlinked parents.
        crate::policy_path::policy_path(path).starts_with(&storage)
            || validate(path).is_err_and(|response| response.data["code"] == "denied_floor")
    };
    let outside_root = |root: &Path| {
        Response::error(
            &req.id,
            "path_outside_root",
            format!(
                "aft_search path is outside the configured project root while path restriction is enabled: {}",
                root.display()
            ),
        )
    };
    if let Err(response) = validate(&requested) {
        // If the refused path is in another checkout, name that checkout's
        // root in the error. Resolving it here does not authorize a search.
        if response.data["code"] == "path_outside_root" {
            if let Ok(root) = ctx.resolve_external_git_root(project_root, raw, is_protected) {
                if root != project_root {
                    return Err(outside_root(&root));
                }
            }
        }
        return Err(response);
    }
    match git_root_resolution::resolve_search_path(project_root, raw, is_protected, true) {
        Ok(path @ SearchPath::Root(_) | path @ SearchPath::File { .. }) => {
            let (root, file) = match &path {
                SearchPath::Root(root) => (root, None),
                SearchPath::File { root, path } => (root, Some(path)),
                _ => unreachable!(),
            };
            if let Some(file) = file {
                validate(file)?;
            }
            if root == project_root {
                return Ok(path);
            }
            if ctx.request_outside_roots(&req.id) == crate::access_policy::OutsideRoots::Deny {
                return Err(outside_root(root));
            }
            // Permission to read one path does not authorize reading its containing root.
            validate(root)?;
            Ok(path)
        }
        Ok(path) => Ok(path),
        Err(error) => {
            let (code, text) = match error {
                GitRootResolutionError::PathNotFound(path) => {
                    ("path_not_found", format!("path does not exist: {}", path.display()))
                }
                GitRootResolutionError::NotAGitRoot => (
                    "not_a_git_root",
                    format!("aft_search cannot run a bounded lexical scan at this root: {raw}. Choose a narrower folder, or use grep or glob with path."),
                ),
                GitRootResolutionError::ProtectedScanRoot => (
                    "not_a_git_root",
                    format!("aft_search path must be the root of (or inside) another Git project to search: {raw}."),
                ),
                GitRootResolutionError::Other(error) => ("path_resolution_failed", error),
            };
            Err(Response::error(&req.id, code, text))
        }
    }
}

thread_local! {
    static SCOPE: RefCell<Option<Scope>> = const { RefCell::new(None) };
}

#[derive(Clone)]
pub(super) enum Scope {
    Folder(Arc<Path>),
    File(Arc<Path>),
}

pub(super) struct Restore(Option<Scope>);

impl Drop for Restore {
    fn drop(&mut self) {
        SCOPE.with(|slot| slot.replace(std::mem::take(&mut self.0)));
    }
}

/// Search routing and candidate selection are synchronous. Capture the folder
/// before handing work to another thread, rather than reading the slot there.
pub(super) fn enter(scope: Option<Scope>) -> Restore {
    Restore(SCOPE.with(|slot| slot.replace(scope)))
}

pub(super) fn folder() -> Option<Arc<Path>> {
    SCOPE.with_borrow(|scope| {
        scope.as_ref().map(|scope| match scope {
            Scope::Folder(path) | Scope::File(path) => Arc::clone(path),
        })
    })
}

pub(super) fn contains(folder: &Path, path: &Path) -> bool {
    #[cfg(windows)]
    let path = &crate::path_identity::normalize_path(path);

    path.starts_with(folder)
}

pub(super) fn predicate() -> impl Fn(&Path) -> bool {
    let scope = SCOPE.with_borrow(Clone::clone);
    move |path| match &scope {
        None => true,
        Some(Scope::Folder(folder)) => contains(folder, path),
        Some(Scope::File(file)) => {
            #[cfg(windows)]
            let path = &crate::path_identity::normalize_path(path);
            path == file.as_ref()
        }
    }
}

pub(super) fn filters() -> PathFilters {
    SCOPE.with_borrow(|scope| match scope {
        None => PathFilters::default(),
        Some(Scope::Folder(folder)) => PathFilters::default().with_directory(Some(folder)),
        Some(Scope::File(file)) => PathFilters::default().with_file(file),
    })
}

pub(super) fn candidates(project_root: &Path, include_tests: bool) -> impl Fn(&Path) -> bool + '_ {
    let in_folder = predicate();
    move |path| {
        in_folder(path) && super::path_allowed_by_include_tests(path, project_root, include_tests)
    }
}

pub(super) fn memo_generation(generation: GenerationToken) -> GenerationToken {
    let scope = SCOPE.with_borrow(Clone::clone);
    match scope {
        Some(scope) => {
            let (kind, path) = match scope {
                Scope::Folder(path) => ("folder", path),
                Scope::File(path) => ("file", path),
            };
            GenerationToken::new_with_str(&format!(
                "{}|{kind}:{}",
                generation.as_str(),
                blake3::hash(path.as_os_str().as_encoded_bytes()),
            ))
        }
        None => generation,
    }
}

pub(super) fn grep(
    ctx: &AppContext,
    compiled: &CompiledPattern,
    scope: &GrepScope,
    params: &GrepParams,
) -> crate::search_index::GrepResult {
    if folder().is_none() {
        return grep_executor::execute(ctx, compiled, scope, params);
    }
    let _io_scope = crate::bounded_io::enter_if_absent(grep_executor::FALLBACK_WALK_BUDGET);
    grep_executor::execute_profiled_with_filters_in_order(
        ctx,
        compiled,
        scope,
        params,
        &filters(),
        GrepScanOrder::Arrival,
    )
    .0
}
