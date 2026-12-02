use std::path::{Path, PathBuf};

use crate::access_policy::{self, AccessOperation, AccessPolicy};
use crate::policy_path::{
    canonicalize_with_link_budget, is_link_loop, try_link_location, try_policy_path,
};
use crate::protocol::Response;

pub(super) fn resolve_with_existing_ancestors(path: &Path) -> PathBuf {
    let mut existing = path.to_path_buf();
    let mut tail_segments = Vec::new();

    while !existing.exists() {
        if let Some(name) = existing.file_name() {
            tail_segments.push(name.to_owned());
        } else {
            break;
        }

        existing = match existing.parent() {
            Some(parent) => parent.to_path_buf(),
            None => break,
        };
    }

    let mut resolved = std::fs::canonicalize(&existing).unwrap_or(existing);
    for segment in tail_segments.into_iter().rev() {
        resolved.push(segment);
    }

    resolved
}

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
            Ok(resolve_with_existing_ancestors(path))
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

pub(super) fn check_read_link_floor(
    ctx: &super::AppContext,
    req_id: &str,
    original: &Path,
    target: &Path,
    policy: &AccessPolicy,
) -> Result<(), Response> {
    let rooted = ctx.resolve_relative_path(original);
    let target = target.to_path_buf();
    let location = crate::bounded_io::run(&rooted, None, move |path| {
        Ok(try_link_location(&path, &target))
    })
    .map_err(|error| {
        Response::error(
            req_id,
            crate::bounded_io::timeout_code(&error),
            error.to_string(),
        )
    })?
    .map_err(|error| crate::bounded_io::access_error(req_id, original, error))?;
    if let Some(location) = location.filter(|path| policy.read_link_location_is_blocked(path)) {
        if let access_policy::AskRoute::Plugin { scope, .. } = access_policy::current_ask_route() {
            scope.log_retry_refusal(AccessOperation::Read, &location, "denied_floor");
        }
        return Err(Response::error(
            req_id,
            "denied_floor",
            policy.floor_denial_message(AccessOperation::Read, &location, original, false),
        ));
    }
    Ok(())
}
