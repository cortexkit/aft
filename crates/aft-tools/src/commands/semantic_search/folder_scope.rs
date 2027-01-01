use std::cell::{Cell, RefCell};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::{
    stale_cli_snapshot_partial_response, standing_snapshot_metadata, ExternalBorrowMetadata,
    GenerationToken, STALE_CLI_SNAPSHOT_WARNING,
};
use crate::commands::data_search::ExternalSearch;
use crate::context::confinement::{self, read_deny};
use crate::context::{AppContext, WorkerSearchTool};
use crate::file_kind::{is_checksum_manifest, is_test_file, is_test_support_file};
use crate::git_root_resolution::{self, GitRootResolutionError, SearchPath};
use crate::grep_executor::{self, GrepParams, GrepScope};
use crate::pattern_compile::CompiledPattern;
use crate::protocol::{RawRequest, Response};
use crate::search_index::{GrepPathExclusion, GrepScanOrder, PathFilters};

pub(super) fn can_read_external_member(req: &RawRequest, ctx: &AppContext, path: &Path) -> bool {
    crate::bounded_io::with_private_read_diagnostics(|| {
        ctx.validate_index_member(&req.id, req.session(), path, WorkerSearchTool::AftSearch)
            .is_ok()
    })
}

pub(super) fn begin(
    req: &RawRequest,
    ctx: &AppContext,
    project_root: &Path,
) -> ControlFlow<Response, (Option<PathBuf>, Restore)> {
    let requested_path = req.params["path"]
        .as_str()
        .map(str::trim)
        .filter(|path| !path.is_empty());
    let mut held_root = None;
    if let Some(raw) = requested_path {
        let requested = project_root.join(git_root_resolution::expand_tilde(raw));
        // The held folder can be a checkout around the confined root.
        if let Some((root, reader)) = ctx
            .held_project_folder(req.session(), &requested)
            .filter(|(root, _)| !confinement::refuses(root))
        {
            let canonical = crate::policy_path::policy_path(&requested);
            let local = crate::policy_path::policy_path(project_root);
            if canonical.starts_with(&root)
                && (canonical.starts_with(local)
                    || ctx.request_outside_roots(&req.id)
                        != crate::access_policy::OutsideRoots::Deny)
            {
                for path in [&requested, &root, &canonical] {
                    if let Err(response) = ctx.validate_search_path(
                        &req.id,
                        req.session(),
                        path,
                        WorkerSearchTool::AftSearch,
                    ) {
                        return ControlFlow::Break(response);
                    }
                }
                held_root = Some(root.clone());
                let indexed = ExternalSearch::from_held(ctx, &reader, &root).filter(|(_, view)| {
                    crate::commands::data_callgraph::folder_readable(
                        req,
                        ctx,
                        &reader,
                        view.clone(),
                        WorkerSearchTool::AftSearch,
                    )
                });
                if let Some((external, checked_view)) = indexed {
                    let scope = if canonical == root {
                        None
                    } else if crate::bounded_io::metadata(&canonical)
                        .is_ok_and(|meta| meta.is_file())
                    {
                        Some(Scope::File(canonical.clone().into()))
                    } else {
                        Some(Scope::Folder(canonical.clone().into()))
                    };
                    let _restore = enter(scope, true);
                    let mut request = req.clone();
                    request.params["path"] = serde_json::json!(canonical);
                    let response = external_data_layer_search(&request, ctx, &root, &external);
                    // A newer text generation can contain members we did not check.
                    if external.same_text_view(&checked_view) {
                        return ControlFlow::Break(response);
                    }
                }
            }
        }
    }
    let (external_root, scope) = match requested_path
        .map(|raw| resolve(req, ctx, project_root, raw))
        .transpose()
    {
        Ok(Some(SearchPath::Root(root))) if root != project_root => (Some(root), None),
        Ok(Some(SearchPath::ProjectFolder(folder))) => (None, Some(Scope::Folder(folder.into()))),
        Ok(Some(SearchPath::ExternalFolder { path, root })) => {
            (Some(root), Some(Scope::Folder(path.into())))
        }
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
    let restore = enter(scope, requested_path.is_some());
    if let Some(root) = external_root.as_deref() {
        // A held checkout that did not pass the read check must not get
        // another chance through the published-only lookup of that folder.
        let published = (!held_root
            .as_ref()
            .is_some_and(|held| root.starts_with(held) || held.starts_with(root)))
        .then(|| ExternalSearch::of(ctx, root))
        .flatten();
        if let Some((external, checked_view)) = published.and_then(|external| {
            let view = external.view_for_read_check()?;
            crate::commands::data_callgraph::folder_readable(
                req,
                ctx,
                external.reader_context(),
                view.clone(),
                WorkerSearchTool::AftSearch,
            )
            .then_some((external, view))
        }) {
            // The borrowed index resolves paths relative to its own checkout,
            // not the caller's. Forward the canonical scope (or checkout root).
            let mut request = req.clone();
            let folder = folder();
            request.params["path"] = serde_json::json!(folder.as_deref().unwrap_or(root));
            let response = external_data_layer_search(&request, ctx, root, &external);
            // A newer text generation can contain members we did not check.
            if external.same_text_view(&checked_view) {
                return ControlFlow::Break(response);
            }
        }
    }
    ControlFlow::Continue((external_root, restore))
}

fn external_data_layer_search(
    req: &RawRequest,
    ctx: &AppContext,
    root: &Path,
    external: &ExternalSearch,
) -> Response {
    let (mut response, drift) = external.search_checked(req, ctx);
    if !response.success {
        return response;
    }
    let mut metadata = if ctx.daemonless_query_mode() {
        standing_snapshot_metadata(root, Some(&ctx.storage_dir()))
    } else {
        ExternalBorrowMetadata::default()
    };
    metadata.record_drift(drift, false);
    let stale = metadata.stale_cli_snapshot();
    if let Some(body) = response.data.as_object_mut() {
        body.insert(
            "external_root".into(),
            serde_json::json!(root.display().to_string()),
        );
        if stale {
            let warnings = body
                .entry("warnings")
                .or_insert_with(|| serde_json::json!([]));
            if let Some(warnings) = warnings.as_array_mut() {
                warnings.push(serde_json::json!(STALE_CLI_SNAPSHOT_WARNING));
            }
        }
    }
    stale_cli_snapshot_partial_response(response, stale)
}

/// The question that a search of the requested folder would put to the person.
pub(super) fn access_request(req: &RawRequest, ctx: &AppContext) -> Option<Response> {
    let raw = req.params["path"]
        .as_str()
        .map(str::trim)
        .filter(|path| !path.is_empty())?;
    let project_root = ctx.config().project_root.clone()?;
    resolve(req, ctx, &project_root, raw)
        .err()
        .filter(crate::access_policy::is_access_request)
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
                "{search} path is outside the configured project root while path restriction is enabled: {}",
                root.display(),
                search = aft_base::host_tool_names::reply_tool_name("aft_search")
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
        Ok(
            path @ (SearchPath::Root(_)
            | SearchPath::ExternalFolder { .. }
            | SearchPath::File { .. }),
        ) => {
            let (root, member) = match &path {
                SearchPath::Root(root) => (root, None),
                SearchPath::ExternalFolder { root, path } | SearchPath::File { root, path } => {
                    (root, Some(path))
                }
                _ => unreachable!(),
            };
            if let Some(member) = member {
                validate(member)?;
            }
            if root == project_root {
                return Ok(path);
            }
            if confinement::active() {
                // A repository inside the confined root may be searched; one
                // that merely contains the named path is not named.
                if confinement::refuses(root) {
                    return Err(confinement::refusal(&req.id, Path::new(raw)));
                }
            } else if ctx.request_outside_roots(&req.id) == crate::access_policy::OutsideRoots::Deny
            {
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
                    format!("{search} cannot run a bounded lexical scan at this root: {raw}. Choose a narrower folder{fallback}.", search = aft_base::host_tool_names::reply_tool_name("aft_search"), fallback = match (aft_base::tool_gate::reply_tool_available("grep"), aft_base::tool_gate::reply_tool_available("glob")) {
                        (true, true) => ", or use grep or glob with path",
                        (true, false) => ", or use grep with path",
                        (false, true) => ", or use glob with path",
                        (false, false) => "",
                    }),
                ),
                GitRootResolutionError::ProtectedScanRoot => (
                    "not_a_git_root",
                    format!("{search} path must be the root of (or inside) another Git project to search: {raw}.", search = aft_base::host_tool_names::reply_tool_name("aft_search")),
                ),
                GitRootResolutionError::Other(error) => ("path_resolution_failed", error),
            };
            Err(Response::error(&req.id, code, text))
        }
    }
}

thread_local! {
    static SCOPE: RefCell<Option<Scope>> = const { RefCell::new(None) };
    static PATH_REQUESTED: Cell<bool> = const { Cell::new(false) };
}

#[derive(Clone)]
pub(super) enum Scope {
    Folder(Arc<Path>),
    File(Arc<Path>),
}

pub(super) struct Restore(Option<Scope>, bool);

impl Drop for Restore {
    fn drop(&mut self) {
        SCOPE.with(|slot| slot.replace(std::mem::take(&mut self.0)));
        PATH_REQUESTED.set(self.1);
    }
}

/// Candidate workers must capture the request's scope on the search thread.
pub(super) fn enter(scope: Option<Scope>, path_requested: bool) -> Restore {
    Restore(
        SCOPE.with(|slot| slot.replace(scope)),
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
    SCOPE.with_borrow(|scope| {
        scope.as_ref().map(|scope| match scope {
            Scope::Folder(path) | Scope::File(path) => Arc::clone(path),
        })
    })
}

pub(super) fn file() -> Option<Arc<Path>> {
    SCOPE.with_borrow(|scope| match scope.as_ref() {
        Some(Scope::File(path)) => Some(Arc::clone(path)),
        _ => None,
    })
}

pub(super) fn contains(folder: &Path, path: &Path) -> bool {
    #[cfg(windows)]
    let path = &crate::path_identity::normalize_path(path);

    path.starts_with(folder)
}

pub(super) fn predicate() -> impl Fn(&Path) -> bool {
    let scope = SCOPE.with_borrow(Clone::clone);
    let denied = read_deny::current();
    let fence = confinement::ReadCheck::current();
    let documents = super::document_lane::active();
    move |path| {
        let in_scope = match &scope {
            None => true,
            Some(Scope::Folder(folder)) => contains(folder, path),
            Some(Scope::File(file)) => {
                #[cfg(windows)]
                let path = &crate::path_identity::normalize_path(path);
                path == file.as_ref()
            }
        };
        in_scope
            && !denied
                .as_ref()
                .is_some_and(|denied| denied.holds_and_notes_rules(path))
            && !fence.refuses(path)
            && !documents
                .as_ref()
                .is_some_and(|documents| documents.contains(path))
    }
}

/// Which files of the checkout at `root`, named relative to it, the call may
/// read; `None` when it may read them all.
pub(super) fn member_admission(root: &Path) -> Option<impl Fn(&str) -> bool> {
    let policy = read_deny::current();
    let denied = policy
        .as_ref()
        .map(|deny| deny.below(root))
        .filter(|denied| !denied.is_empty());
    let rules = policy.filter(|deny| deny.rule_filter().is_some());
    let fence = confinement::active().then(confinement::ReadCheck::current);
    let root = root.to_path_buf();
    (denied.is_some() || fence.is_some() || rules.is_some()).then_some(move |path: &str| {
        denied
            .as_ref()
            .is_none_or(|denied| denied.entry_of_member(path.as_bytes()).is_none())
            && !rules
                .as_ref()
                .is_some_and(|deny| deny.leaves_out_rule_member(&root, path.as_bytes()))
            && fence
                .as_ref()
                .is_none_or(|fence| !fence.refuses(&root.join(path)))
    })
}

/// Count for the reply the denied paths whose files meaning search left out,
/// among those in the folder the search was asked for.
pub(super) fn note_denied(meaning: &crate::commands::data_search::DataMeaning) {
    let Some(denied) = read_deny::current() else {
        return;
    };
    let root = meaning.snapshot.root();
    for (entry, member) in denied.below(root).members() {
        let path = root.join(member);
        let in_scope = SCOPE.with_borrow(|scope| match scope {
            None => true,
            Some(Scope::Folder(folder)) => contains(folder, &path),
            Some(Scope::File(_)) => false,
        });
        if in_scope && meaning.snapshot.left_out(&denied, entry) {
            denied.note(entry);
        }
    }
}

pub(super) fn filters() -> PathFilters {
    let filters = SCOPE.with_borrow(|scope| match scope {
        None => PathFilters::default(),
        Some(Scope::Folder(folder)) => PathFilters::default().with_directory(Some(folder)),
        Some(Scope::File(file)) => PathFilters::default().with_file(file),
    });
    match super::document_lane::active() {
        Some(documents) => filters.without_files(documents.paths().cloned()),
        None => filters,
    }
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
    // A list kept for an unconfined call was not checked against the fence.
    let generation = if confinement::active() {
        GenerationToken::new_with_str(&format!("{}|confined", generation.as_str()))
    } else {
        generation
    };
    // A list kept for one `sandbox.read_deny` must not answer for another.
    let generation = match read_deny::current() {
        Some(denied) => {
            let mut hasher = blake3::Hasher::new();
            for path in denied.configured() {
                hasher.update(path.as_os_str().as_encoded_bytes());
                hasher.update(b"\0");
            }
            if let Some(rules) = denied.rule_filter() {
                hasher.update(rules.fingerprint().as_bytes());
            }
            GenerationToken::new_with_str(&format!(
                "{}|denied:{}",
                generation.as_str(),
                hasher.finalize()
            ))
        }
        None => generation,
    };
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
    if folder().is_none() && super::document_lane::active().is_none() {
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

#[cfg(test)]
#[test]
fn outside_project_folder_scope_matches_ask() {
    use crate::commands::callgraph_side_copies_tests::{request, Fixture};
    use crate::config::OutsideProject;

    let f = Fixture::new();
    let ctx = f.context();
    let req = request("aft_search", serde_json::json!({"path": f.side}));
    let path = f.side.to_str().unwrap();
    // Git root resolution can return a Windows verbatim path, unlike the fixture.
    let expected_root = f.side.canonicalize().unwrap();
    for setting in [OutsideProject::Ask, OutsideProject::Allow] {
        ctx.update_config(|config| config.file_access.outside_project = setting);
        let root = match resolve(&req, &ctx, &f.main, path) {
            Ok(SearchPath::Root(root)) => root,
            Ok(_) => panic!("{setting:?} did not resolve to a search root"),
            Err(response) => panic!("{setting:?} resolution failed: {:?}", response.data),
        };
        assert_eq!(
            root.canonicalize().unwrap(),
            expected_root,
            "{setting:?} returned the wrong search root: {root:?}"
        );
    }
    ctx.update_config(|config| config.file_access.outside_project = OutsideProject::Refuse);
    let refusal = resolve(&req, &ctx, &f.main, path).err().unwrap();
    assert_eq!(refusal.data["code"], "path_outside_root");
}

#[cfg(test)]
mod reply_tests {
    #[test]
    fn reply_catalog_search_scope_refusal() {
        use super::*;
        use crate::commands::callgraph_side_copies_tests::{request, Fixture};
        let fixture = Fixture::new();
        let ctx = fixture.context();
        ctx.update_config(|config| {
            config.file_access.outside_project = crate::config::OutsideProject::Refuse
        });
        let path = fixture.side.to_str().unwrap();
        let req = request("semantic_search", serde_json::json!({"path": path}));
        aft_base::host_tool_names::for_each_reply_catalog(|catalog, bare| {
            let search = if bare { "search" } else { "aft_search" };
            let reply = resolve(&req, &ctx, &fixture.main, path).err().unwrap();
            let message = reply.data["message"].as_str().unwrap();
            assert!(message.starts_with(&format!("{search} path is outside the configured project root while path restriction is enabled: ")), "{catalog}: {message}");
        });
    }
}
