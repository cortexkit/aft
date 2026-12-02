use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::GenerationToken;
use crate::context::{AppContext, WorkerSearchTool};
use crate::file_kind::{is_checksum_manifest, is_test_file, is_test_support_file};
use crate::git_root_resolution::{self, GitRootResolutionError, SearchPath};
use crate::grep_executor::{self, GrepParams, GrepScope};
use crate::pattern_compile::CompiledPattern;
use crate::protocol::{RawRequest, Response};
use crate::search_index::{GrepPathExclusion, GrepScanOrder, PathFilters};

pub(super) fn resolve(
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
        Ok(SearchPath::Root(root)) if root != project_root => {
            if ctx.request_outside_roots(&req.id) == crate::access_policy::OutsideRoots::Deny {
                return Err(outside_root(&root));
            }
            // Permission to read one path does not authorize reading its containing root.
            validate(&root)?;
            Ok(SearchPath::Root(root))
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
    static FOLDER: RefCell<Option<Arc<Path>>> = const { RefCell::new(None) };
    static PATH_REQUESTED: Cell<bool> = const { Cell::new(false) };
}

pub(super) struct Restore(Option<Arc<Path>>, bool);

impl Drop for Restore {
    fn drop(&mut self) {
        FOLDER.with(|slot| slot.replace(std::mem::take(&mut self.0)));
        PATH_REQUESTED.set(self.1);
    }
}

/// Candidate workers must capture the request's scope on the search thread.
pub(super) fn enter(folder: Option<PathBuf>, path_requested: bool) -> Restore {
    Restore(
        FOLDER.with(|slot| slot.replace(folder.map(Arc::from))),
        PATH_REQUESTED.replace(path_requested),
    )
}

pub(super) fn checksum_allowed(path: &Path) -> bool {
    PATH_REQUESTED.get() || !is_checksum_manifest(path)
}

fn is_checksum_path(path: &Path, _: &Path) -> bool {
    is_checksum_manifest(path)
}

fn is_test_or_checksum_path(path: &Path, root: &Path) -> bool {
    is_checksum_manifest(path) || path_is_hidden_test_file(path, root)
}

pub(super) fn grep_path_exclusion(include_tests: bool) -> Option<GrepPathExclusion> {
    // Choose the callback before crossing threads. includeTests controls
    // fixtures, while only an explicit path makes checksum manifests eligible.
    match (PATH_REQUESTED.get(), include_tests) {
        (true, true) => None,
        (true, false) => Some(path_is_hidden_test_file),
        (false, true) => Some(is_checksum_path),
        (false, false) => Some(is_test_or_checksum_path),
    }
}

pub(super) fn project_relative_path<'a>(path: &'a Path, root: &'a Path) -> &'a Path {
    path.strip_prefix(root).unwrap_or(path)
}

pub(super) fn path_is_test_support_file(path: &Path, root: &Path) -> bool {
    let relative = project_relative_path(path, root);
    is_test_support_file(relative.to_string_lossy().as_ref())
}

/// By default, search hides fixtures and other test support as well as tests.
pub(super) fn path_is_hidden_test_file(path: &Path, root: &Path) -> bool {
    let relative = project_relative_path(path, root);
    let relative = relative.to_string_lossy();
    is_test_support_file(&relative) || is_test_file(&relative)
}

pub(crate) fn path_allowed_by_include_tests(path: &Path, root: &Path, include_tests: bool) -> bool {
    include_tests || !path_is_hidden_test_file(path, root)
}

pub(super) fn folder() -> Option<Arc<Path>> {
    FOLDER.with_borrow(Clone::clone)
}

pub(super) fn contains(folder: &Path, path: &Path) -> bool {
    #[cfg(windows)]
    let path = &crate::path_identity::normalize_path(path);

    path.starts_with(folder)
}

pub(super) fn predicate() -> impl Fn(&Path) -> bool {
    let folder = folder();
    move |path| {
        folder
            .as_deref()
            .is_none_or(|folder| contains(folder, path))
    }
}

pub(super) fn filters() -> PathFilters {
    PathFilters::default().with_directory(folder().as_deref())
}

pub(super) fn candidates(project_root: &Path, include_tests: bool) -> impl Fn(&Path) -> bool + '_ {
    let in_folder = predicate();
    let allow_checksums = PATH_REQUESTED.get();
    move |path| {
        in_folder(path)
            && (allow_checksums || !is_checksum_manifest(path))
            && path_allowed_by_include_tests(path, project_root, include_tests)
    }
}

pub(super) fn memo_generation(generation: GenerationToken) -> GenerationToken {
    match folder() {
        Some(folder) => GenerationToken::new_with_str(&format!(
            "{}|folder:{}",
            generation.as_str(),
            blake3::hash(folder.as_os_str().as_encoded_bytes()),
        )),
        // An explicitly named root has a different candidate set from the
        // same root searched by default: its checksum manifests are eligible.
        None if PATH_REQUESTED.get() => {
            GenerationToken::new_with_str(&format!("{}|explicit-path", generation.as_str()))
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
