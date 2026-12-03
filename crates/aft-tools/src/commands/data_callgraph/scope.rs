use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use aft_engine::data_layer::runtime::SideCopyFamily;

use crate::access_policy::OutsideRoots;
use crate::bounded_io::{timeout_code, IsolatedPool};
use crate::context::{AppContext, WorkerSearchTool};
use crate::path_identity::normalize_path;
use crate::protocol::{RawRequest, Response};

static GIT_PROBES: LazyLock<IsolatedPool> = LazyLock::new(IsolatedPool::without_queue);

pub(in crate::commands) struct Target {
    pub path: PathBuf,
    pub side: Option<SideCopyFamily>,
}

pub(in crate::commands) fn resolve(
    req: &RawRequest,
    ctx: &AppContext,
    path: &Path,
) -> Result<Target, Response> {
    let config = ctx.config();
    let project_root = config.project_root.as_deref();
    let requested = ctx.resolve_relative_path(path);
    let Some(project_root) = project_root.filter(|root| !under_root(&requested, root)) else {
        let path = validate_local(req, ctx, path)?;
        return Ok(Target { path, side: None });
    };

    let path = read_for_search(req, ctx, path)?;
    let refuse = || outside(&req.id, &path, project_root);
    if ctx.request_outside_roots(&req.id) == OutsideRoots::Deny {
        return Err(refuse());
    }
    let (canonical, root) = git_location(&path)
        .map_err(|error| probe_error(&req.id, error))?
        .ok_or_else(refuse)?;
    let session = project_root.to_path_buf();
    // Both probes are read-only. A stalled lane can finish after the request
    // without opening an index or caching a refusal.
    let marker = root.join(".git");
    let side = GIT_PROBES
        .run_probe(&marker, move |marker| {
            let root = marker.parent().expect(".git is inside the checkout");
            SideCopyFamily::probe(&session, root).map_err(io::Error::other)
        })
        .map_err(|error| probe_error(&req.id, error))?
        .ok_or_else(refuse)?;

    // As with aft_search, permission to read the named file does not grant
    // permission to index its containing root.
    read_for_search(req, ctx, side.root())?;
    if !canonical.starts_with(side.root()) {
        return Err(refuse());
    }
    if canonical != normalize_path(&path) {
        read_for_search(req, ctx, &canonical)?;
    }
    Ok(Target {
        path: canonical,
        side: Some(side),
    })
}

/// A session-root argument retains the ordinary file policy and legacy guard.
pub(in crate::commands) fn validate_local(
    req: &RawRequest,
    ctx: &AppContext,
    path: &Path,
) -> Result<PathBuf, Response> {
    let path = ctx.validate_read_path(&req.id, req.session(), path)?;
    if let Some(root) = ctx.config().project_root.as_deref() {
        if !under_root(&root.join(&path), root) {
            return Err(outside(&req.id, &path, root));
        }
    }
    Ok(path)
}

pub(in crate::commands) fn validate_side_destination(
    req: &RawRequest,
    ctx: &AppContext,
    path: &Path,
    source: &SideCopyFamily,
    missing: impl FnOnce() -> Response,
) -> Result<PathBuf, Response> {
    let path = read_for_search(req, ctx, path)?;
    if !path.exists() {
        return Err(missing());
    }
    let Some((canonical, _)) = git_location(&path)
        .map_err(|error| probe_error(&req.id, error))?
        .filter(|(file, root)| root == source.root() && file.starts_with(root))
    else {
        let config = ctx.config();
        return Err(outside(
            &req.id,
            &path,
            config.project_root.as_deref().unwrap_or(source.root()),
        ));
    };
    if canonical != normalize_path(&path) {
        read_for_search(req, ctx, &canonical)?;
    }
    Ok(canonical)
}

fn under_root(path: &Path, root: &Path) -> bool {
    let canonicalize =
        |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    canonicalize(path).starts_with(canonicalize(root))
}

pub(super) fn read_for_search(
    req: &RawRequest,
    ctx: &AppContext,
    path: &Path,
) -> Result<PathBuf, Response> {
    ctx.validate_search_path(&req.id, req.session(), path, WorkerSearchTool::AftSearch)
}

fn git_location(path: &Path) -> io::Result<Option<(PathBuf, PathBuf)>> {
    GIT_PROBES.run_probe(path, |path| {
        let path = std::fs::canonicalize(path)?;
        // A symbolic link may name a file in a different checkout.
        let dir = if std::fs::metadata(&path)?.is_file() {
            path.parent().unwrap_or(&path)
        } else {
            &path
        };
        let Some(root) =
            aft_base::git_root_resolution::git_toplevel(dir).map_err(io::Error::other)?
        else {
            return Ok(None);
        };
        let root = std::fs::canonicalize(root)?;
        Ok(Some((normalize_path(&path), normalize_path(&root))))
    })
}

fn probe_error(req_id: &str, error: io::Error) -> Response {
    Response::error(req_id, timeout_code(&error), error.to_string())
}

fn outside(req_id: &str, path: &Path, project_root: &Path) -> Response {
    Response::error(
        req_id,
        "path_outside_project_root",
        format!(
            "Callgraph target is not indexed: path is outside project_root. Got: {} (project_root: {}); use grep or aft_search with pattern to find references",
            path.display(),
            project_root.display(),
        ),
    )
}
