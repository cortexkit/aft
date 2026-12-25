use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use aft_engine::data_layer::runtime::SideCopyFamily;

use crate::access_policy::OutsideRoots;
use crate::bounded_io::{timeout_code, IsolatedPool};
use crate::context::{AppContext, WorkerSearchTool};
use crate::path_identity::{canonicalize_normalized, normalize_path};
use crate::protocol::{RawRequest, Response};

static GIT_PROBES: LazyLock<IsolatedPool> = LazyLock::new(IsolatedPool::without_queue);

pub(in crate::commands) struct Target {
    pub path: PathBuf,
    pub side: Option<External>,
}

pub(in crate::commands) enum External {
    Held {
        root: PathBuf,
        reader: Arc<AppContext>,
    },
    SideCopy(SideCopyFamily),
}

impl External {
    pub(in crate::commands) fn root(&self) -> &Path {
        match self {
            Self::Held { root, .. } => root,
            Self::SideCopy(side) => side.root(),
        }
    }
}

pub(in crate::commands) fn resolve(
    req: &RawRequest,
    ctx: &AppContext,
    path: &Path,
) -> Result<Target, Response> {
    let config = ctx.config();
    let project_root = config.project_root.as_deref();
    let requested = ctx.resolve_relative_path(path);
    let external = project_root.filter(|root| !under_root(&requested, root));
    let path = if let Some(origin) = external {
        let path = read_for_search(req, ctx, path)?;
        if ctx.request_outside_roots(&req.id) == OutsideRoots::Deny {
            return Err(outside(&req.id, &path, origin));
        }
        path
    } else {
        validate_local(req, ctx, path)?
    };
    if let Some((root, reader)) = ctx.held_project_folder(req.session(), &requested) {
        let canonical = crate::bounded_io::canonicalize(&requested)
            .map(|path| normalize_path(&path))
            .map_err(|error| probe_error(&req.id, error))?;
        if !canonical.starts_with(&root) {
            return Err(outside(&req.id, &canonical, project_root.unwrap_or(&root)));
        }
        read_for_search(req, ctx, &root)?;
        read_for_search(req, ctx, &canonical)?;
        return Ok(Target {
            path: canonical,
            side: Some(External::Held { root, reader }),
        });
    }
    let Some(project_root) = external else {
        return Ok(Target { path, side: None });
    };

    let refuse = || outside(&req.id, &path, project_root);
    let (canonical, root) = git_location(&path)
        .map_err(|error| probe_error(&req.id, error))?
        .ok_or_else(refuse)?;
    let session = project_root.to_path_buf();
    // A checkout of another repository uses that repository's own store, as a
    // session there does. A folder that no session indexes is refused, also
    // when it is a checkout of the session's repository. The probes are
    // read-only. A stalled lane can finish after the request without opening
    // an index or caching a refusal.
    let marker = root.join(".git");
    let side = GIT_PROBES
        .run_probe(&marker, move |marker| {
            let root = marker.parent().expect(".git is inside the checkout");
            if aft_base::git_root_resolution::root_is_never_indexed(root) {
                return Ok(None);
            }
            SideCopyFamily::probe(&session, root)
                .map(Some)
                .map_err(io::Error::other)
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
        side: Some(External::SideCopy(side)),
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
    source: &External,
    missing: impl FnOnce() -> Response,
) -> Result<PathBuf, Response> {
    let path = read_for_search(req, ctx, path)?;
    if !path.exists() {
        return Err(missing());
    }
    let canonical = match source {
        External::Held { root, .. } => crate::bounded_io::canonicalize(&path)
            .map(|path| normalize_path(&path))
            .map_err(|error| probe_error(&req.id, error))
            .map(|file| file.starts_with(root).then_some(file))?,
        External::SideCopy(side) => git_location(&path)
            .map_err(|error| probe_error(&req.id, error))?
            .filter(|(file, root)| root == side.root() && file.starts_with(root))
            .map(|(file, _)| file),
    };
    let Some(canonical) = canonical else {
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
    !aft_base::network_share::outside_allowance(path)
        && canonicalize_normalized(path).starts_with(canonicalize_normalized(root))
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
            "Callgraph target is not indexed: path is outside project_root. Got: {} (project_root: {}); use grep or {search} with pattern to find references",
            path.display(),
            project_root.display(),
            search = aft_base::host_tool_names::reply_tool_name("aft_search"),
        ),
    )
}

#[cfg(test)]
mod reply_tests {
    #[test]
    fn reply_catalog_callgraph_outside_project_advice() {
        aft_base::host_tool_names::for_each_reply_catalog(|catalog, bare| {
            let search = if bare { "search" } else { "aft_search" };
            let reply = super::outside(
                "1",
                super::Path::new("outside.rs"),
                super::Path::new("project"),
            );
            assert_eq!(reply.data["message"], format!("Callgraph target is not indexed: path is outside project_root. Got: outside.rs (project_root: project); use grep or {search} with pattern to find references"), "{catalog}");
        });
    }
}

#[cfg(test)]
#[test]
fn outside_project_callgraph_scope_matches_ask() {
    use crate::commands::callgraph_side_copies_tests::{request, Fixture, SOURCE};
    use crate::config::OutsideProject;

    let f = Fixture::new();
    let ctx = f.context();
    let req = request("callers", serde_json::json!({}));
    let path = f.side.join(SOURCE);
    for setting in [OutsideProject::Ask, OutsideProject::Allow] {
        ctx.update_config(|config| config.file_access.outside_project = setting);
        let target = resolve(&req, &ctx, &path).unwrap();
        assert_eq!(target.path, path);
        assert_eq!(target.side.unwrap().root(), f.side);
    }
    ctx.update_config(|config| config.file_access.outside_project = OutsideProject::Refuse);
    let refusal = resolve(&req, &ctx, &path).err().unwrap();
    assert_eq!(refusal.data["code"], "path_outside_root");
}
