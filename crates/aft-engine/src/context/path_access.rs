use std::path::{Path, PathBuf};

use crate::policy_path::{canonicalize_with_link_budget, is_link_loop, try_policy_path};
use crate::protocol::Response;

pub(super) fn resolve_restricted(
    req_id: &str,
    path: &Path,
    resolved_root: &Path,
    raw_root: &Path,
) -> Result<PathBuf, Response> {
    match canonicalize_with_link_budget(path) {
        Ok(resolved) => Ok(resolved),
        Err(error) if is_link_loop(&error) => {
            Err(crate::bounded_io::access_error(req_id, path, error))
        }
        Err(_) => {
            // Check the whole spelling before resolving its longest existing
            // prefix, which would otherwise reset the budget for a missing
            // suffix that continues through links.
            try_policy_path(path)
                .map_err(|error| crate::bounded_io::access_error(req_id, path, error))?;
            // Keep the outside-root check for dangling links. The policy
            // check will judge them at the location of their missing target.
            super::reject_escaping_symlink(req_id, path, path, resolved_root, raw_root)?;
            Ok(super::resolve_with_existing_ancestors(path))
        }
    }
}

pub(super) fn checked_identity(
    req_id: &str,
    original: &Path,
    resolved: &Path,
    preserve_final: bool,
) -> Result<PathBuf, Response> {
    let identify = move |resolved: PathBuf| {
        if preserve_final {
            // Resolve the parent before removing dot components: link/.. can
            // name the target's parent, not the link's containing directory.
            if let (Some(parent), Some(name)) = (resolved.parent(), resolved.file_name()) {
                return try_policy_path(parent).map(|parent| parent.join(name));
            }
        }
        try_policy_path(&resolved)
    };
    let identity = if crate::bounded_io::current().is_some() {
        crate::bounded_io::run(resolved, None, move |path| Ok(identify(path))).map_err(|error| {
            Response::error(
                req_id,
                crate::bounded_io::timeout_code(&error),
                error.to_string(),
            )
        })?
    } else {
        identify(resolved.to_path_buf())
    };
    identity.map_err(|error| crate::bounded_io::access_error(req_id, original, error))
}
