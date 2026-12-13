use std::path::{Path, PathBuf};

use crate::access_policy::{
    self, AccessDecision, AccessDenial, AccessOperation, AccessPolicy, OutsideRoots,
};
use crate::config::SandboxMode;
use crate::policy_path::{
    canonicalize_with_link_budget, is_link_loop, resolve_read_path, try_policy_path,
    ReadPathResolution,
};
use crate::protocol::Response;

use super::{AppContext, ReadPathPurpose};

impl AppContext {
    /// Validate a read path. Saved tool results, registered bash output and a task's
    /// recorded scratch directory may live outside the project root; their owning
    /// session may read them without an additional permission request. Mutating
    /// tools use [`Self::validate_path`] or [`Self::validate_write_location`]
    /// and never receive this exception.
    pub fn validate_read_path(
        &self,
        req_id: &str,
        session_id: &str,
        path: &Path,
    ) -> Result<PathBuf, Response> {
        self.validate_read_path_with_approval(req_id, session_id, path, ReadPathPurpose::File, true)
    }

    /// Apply the regular read policy to a discovered outline leaf, reusing its
    /// resolved path for ownership lookups.
    #[doc(hidden)]
    pub fn validate_discovered_outline_path(
        &self,
        req_id: &str,
        session_id: &str,
        path: &Path,
    ) -> Result<PathBuf, Response> {
        self.validate_read_path_with_approval(
            req_id,
            session_id,
            path,
            ReadPathPurpose::OutlineFile,
            true,
        )
    }

    pub(super) fn validate_unrestricted_outline_path(
        &self,
        req_id: &str,
        original: &Path,
        rooted: PathBuf,
        session: &str,
    ) -> Result<PathBuf, Response> {
        let resolution = checked_read_path(req_id, original, &rooted)?;
        if resolution.canonical
            && self
                .bash_background
                .is_session_owned_scratch_at_resolved_path(session, &resolution.target)
        {
            // Revalidate scratch from the caller's spelling. The regular read
            // path returns a canonical path so readers can verify that the
            // opened file stays inside scratch, even when the caller uses an alias.
            return self.validate_path_with_artifact_session(
                req_id,
                original,
                Some(session),
                ReadPathPurpose::File,
                true,
            );
        }
        self.check_path_access(
            req_id,
            original,
            &rooted,
            Some(session),
            ReadPathPurpose::OutlineFile,
            false,
            true,
            Some(resolution),
        )?;
        Ok(rooted)
    }

    pub(super) fn owns_checked_read_artifact(
        &self,
        session: &str,
        identity: &Path,
        canonical_read: Option<&Path>,
        purpose: ReadPathPurpose,
    ) -> bool {
        let registry = &self.bash_background;
        (if matches!(purpose, ReadPathPurpose::OutlineFile) {
            canonical_read.is_some_and(|resolved| {
                (registry.is_session_owned_artifact_at_resolved_path(session, resolved)
                    || registry.is_session_owned_scratch_at_resolved_path(session, resolved))
                    && still_resolves_to(identity, resolved)
            })
        } else {
            registry.is_session_owned_artifact_path(session, identity)
                || registry.is_session_owned_scratch_path(session, identity)
        }) || registry.is_readable_task_path(session, identity)
    }
}

// Recheck positive ownership matches. A replacement link must not inherit
// permission to read the artifact or scratch entry that used to be there.
fn still_resolves_to(path: &Path, resolved: &Path) -> bool {
    std::fs::canonicalize(path).is_ok_and(|current| current == resolved)
}

const PROJECT_CONTROL_CODE: &str = "access_project_control";

pub(super) fn refusal_reason(denial: &AccessDenial) -> &'static str {
    match denial {
        AccessDenial::Floor => "denied_floor",
        AccessDenial::ProjectControl => PROJECT_CONTROL_CODE,
        AccessDenial::ProjectControlUnverified(..) => "path_access_denied",
        AccessDenial::OutsideRoots => "outside_roots_denied",
        AccessDenial::ReadOnly => "access_read_only",
        AccessDenial::UnsafeTemp(_) => "unsafe_temp_path",
        AccessDenial::ScopeGrants(_) => "scope_grants_denied",
    }
}

pub(super) fn current_call_is_worker(ctx: &super::AppContext) -> bool {
    let Some(scope) = access_policy::current_scope() else {
        return false;
    };
    let Some(db) = ctx.db() else {
        return false;
    };
    let Ok(conn) = db.lock() else {
        return false;
    };
    crate::db::access_grants::is_worker(&conn, &scope).unwrap_or(false)
}

pub(super) fn worker_control_mode(ctx: &super::AppContext, worker: bool) -> Option<SandboxMode> {
    worker.then(|| {
        let principal = crate::sandbox_spawn::current_authenticated_principal();
        if crate::sandbox_spawn::principal_requires_strict(&principal) {
            SandboxMode::Strict
        } else {
            // The native launcher can fall back to Off when its backend is
            // unavailable. That must not relax in-process file authorization.
            ctx.config().sandbox.profile.worker
        }
    })
}

pub(super) fn decide(
    ctx: &super::AppContext,
    policy: &AccessPolicy,
    original: &Path,
    identity: &Path,
    operation: AccessOperation,
    preserve_final: bool,
    owned_artifact: bool,
) -> AccessDecision {
    if operation == AccessOperation::Read && !preserve_final {
        return policy.decide_resolved(operation, identity, owned_artifact);
    }
    let spelled = crate::path_identity::normalize_path(&ctx.resolve_relative_path(original));
    policy.decide_file_write(&spelled, identity, preserve_final)
}

pub(super) fn project_control_refusal(
    ctx: &super::AppContext,
    req_id: &str,
    path: &Path,
) -> Response {
    let root = ctx.config().project_root.clone();
    let relative = root
        .as_ref()
        .and_then(|root| {
            path.strip_prefix(root)
                .or_else(|_| path.strip_prefix(ctx.resolved_path_restriction_root(root)))
                .ok()
        })
        .unwrap_or(path);
    let path = relative.to_string_lossy();
    #[cfg(windows)]
    let path = path.replace('\\', "/");
    Response::error(
        req_id,
        PROJECT_CONTROL_CODE,
        format!("{path} is a project control file (editor, agent, shell or Git settings). Worker sessions can't change it; ask the agent that started you."),
    )
}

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
    resolved_root: PathBuf,
    raw_root: PathBuf,
    read: bool,
) -> Result<(PathBuf, Option<ReadPathResolution>), Response> {
    // Symlink and ancestor probes can block on remote volumes. Do not fall
    // back to authorizing the lexical spelling after a timed-out probe.
    let id = req_id.to_owned();
    crate::bounded_io::run(path, None, move |path| {
        Ok(resolve_restricted_inner(
            &id,
            &path,
            &resolved_root,
            &raw_root,
            read,
        ))
    })
    .map_err(|error| {
        Response::error(
            req_id,
            crate::bounded_io::timeout_code(&error),
            error.to_string(),
        )
    })?
}

fn resolve_restricted_inner(
    req_id: &str,
    path: &Path,
    resolved_root: &Path,
    raw_root: &Path,
    read: bool,
) -> Result<(PathBuf, Option<ReadPathResolution>), Response> {
    let access_error = |error| crate::bounded_io::access_error(req_id, path, error);
    let read_resolution = if read {
        let resolution = resolve_read_path(path).map_err(access_error)?;
        if resolution.canonical {
            return Ok((resolution.target.clone(), Some(resolution)));
        }
        Some(resolution)
    } else {
        match canonicalize_with_link_budget(path) {
            Ok(resolved) => return Ok((resolved, None)),
            Err(error) if is_link_loop(&error) => return Err(access_error(error)),
            Err(_) => {
                // Check the whole spelling before resolving its longest existing
                // prefix, which would reset the budget for a missing suffix.
                try_policy_path(path).map_err(access_error)?;
            }
        }
        None
    };
    // Keep the existing outside-root check and returned spelling for dangling
    // links. Policy still sees the hops and the missing target of the read.
    super::reject_escaping_symlink(req_id, path, path, resolved_root, raw_root)?;
    Ok((resolve_with_existing_ancestors(path), read_resolution))
}

pub(super) struct CheckedAccessPaths {
    pub identity: PathBuf,
    pub links: Vec<PathBuf>,
    pub canonical_read: Option<PathBuf>,
}

pub(super) fn checked_access_paths(
    req_id: &str,
    original: &Path,
    resolved: &Path,
    preserve_final: bool,
    operation: AccessOperation,
    read_resolution: Option<ReadPathResolution>,
) -> Result<CheckedAccessPaths, Response> {
    if operation == AccessOperation::Read {
        let resolution = match read_resolution {
            Some(resolution) => resolution,
            None => checked_read_path(req_id, original, resolved)?,
        };
        return Ok(CheckedAccessPaths {
            identity: crate::path_identity::normalize_path(&resolution.target),
            links: resolution.links,
            canonical_read: resolution.canonical.then_some(resolution.target),
        });
    }
    Ok(CheckedAccessPaths {
        identity: checked_identity(req_id, original, resolved, preserve_final)?,
        links: Vec::new(),
        canonical_read: None,
    })
}

fn checked_identity(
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
    checked_resolution(req_id, original, resolved, identify)
}

pub(super) fn checked_read_path(
    req_id: &str,
    original: &Path,
    rooted: &Path,
) -> Result<ReadPathResolution, Response> {
    checked_resolution(req_id, original, rooted, |path| resolve_read_path(&path))
}

fn checked_resolution<T: Send + 'static>(
    req_id: &str,
    original: &Path,
    rooted: &Path,
    identify: impl FnOnce(PathBuf) -> std::io::Result<T> + Send + 'static,
) -> Result<T, Response> {
    let result = if crate::bounded_io::current().is_some() {
        crate::bounded_io::run(rooted, None, move |path| Ok(identify(path))).map_err(|error| {
            Response::error(
                req_id,
                crate::bounded_io::timeout_code(&error),
                error.to_string(),
            )
        })?
    } else {
        identify(rooted.to_path_buf())
    };
    result.map_err(|error| crate::bounded_io::access_error(req_id, original, error))
}

pub(super) fn check_read_link_floor(
    ctx: &super::AppContext,
    req_id: &str,
    original: &Path,
    links: &[PathBuf],
    policy: &AccessPolicy,
) -> Result<(), Response> {
    if let Some(location) = links
        .iter()
        .find(|path| policy.read_link_location_is_blocked(path))
    {
        // A blocked entry outside the roots gets the same answer whether it
        // is missing, a regular file, or a link into an allowed root.
        if let Some(response) = floor_outside_root(ctx, req_id, original, location, policy) {
            return Err(response);
        }
        if let access_policy::AskRoute::Plugin { scope, .. } = access_policy::current_ask_route() {
            scope.log_retry_refusal(AccessOperation::Read, location, "denied_floor");
        }
        return Err(Response::error(
            req_id,
            "denied_floor",
            policy.floor_denial_message(AccessOperation::Read, location, original, false),
        ));
    }
    Ok(())
}

// Select the outside-root wording while still denying access, not requesting approval.
pub(super) fn floor_outside_root(
    ctx: &super::AppContext,
    req_id: &str,
    original: &Path,
    location: &Path,
    policy: &AccessPolicy,
) -> Option<Response> {
    if ctx.request_outside_roots(req_id) != OutsideRoots::Deny
        || policy.roots.iter().any(|root| location.starts_with(root))
    {
        return None;
    }
    let config = ctx.config();
    let root = ctx.resolved_path_restriction_root(config.project_root.as_ref()?);
    Some(super::path_error_response(req_id, original, &root))
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::symlink;
    use std::path::Path;

    #[test]
    fn ordinary_paths_keep_working_through_a_linked_project_parent() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().canonicalize().unwrap();
        let real = parent.join("home/project");
        let linked = parent.join("home_alias/project");
        let secret = real.join("src/secret");
        std::fs::create_dir_all(&secret).unwrap();
        std::fs::write(secret.join("present.rs"), "").unwrap();
        std::fs::write(real.join("src/public.rs"), "").unwrap();
        symlink("home", parent.join("home_alias")).unwrap();
        symlink("secret", real.join("src/linked_dir")).unwrap();

        let ctx = super::super::AppContext::new(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(linked.clone()),
                storage_dir: Some(parent.join("storage")),
                ..Default::default()
            },
        );
        ctx.update_config(|config| config.sandbox.read_deny.push(secret));
        for restricted in [false, true] {
            ctx.update_config(|config| config.restrict_to_project_root = restricted);
            for path in [
                Path::new("src/public.rs").to_path_buf(),
                linked.join("src/secret/../public.rs"),
                linked.join("src/linked_dir/../public.rs"),
                real.join("src/public.rs"),
            ] {
                let result = ctx.validate_read_path("read", "session", &path);
                assert!(result.is_ok(), "{path:?}: {result:?}");
                assert_eq!(
                    ctx.validate_discovered_outline_path("read", "session", &path)
                        .unwrap(),
                    result.unwrap(),
                );
            }
            for dir in ["src/secret", "src/linked_dir"] {
                for name in ["present.rs", "absent.rs"] {
                    let path = linked.join(dir).join(name);
                    let denied = ctx
                        .validate_read_path("read", "session", &path)
                        .unwrap_err();
                    assert_eq!(denied.data["code"], "denied_floor", "{path:?}: {denied:?}");
                    assert_eq!(
                        ctx.validate_discovered_outline_path("read", "session", &path)
                            .unwrap_err()
                            .data,
                        denied.data,
                    );
                }
            }
        }
    }

    #[test]
    fn discovered_outline_leaf_is_denied_after_replacement_with_outside_link() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        let leaf = root.join("leaf.rs");
        let outside = dir.path().join("outside.rs");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(&leaf, "").unwrap();
        std::fs::write(&outside, "").unwrap();
        let ctx = super::AppContext::new(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root),
                storage_dir: Some(dir.path().join("storage")),
                restrict_to_project_root: true,
                ..Default::default()
            },
        );
        ctx.validate_discovered_outline_path("read", "session", &leaf)
            .unwrap();

        std::fs::remove_file(&leaf).unwrap();
        symlink(&outside, &leaf).unwrap();
        let denied = ctx
            .validate_discovered_outline_path("read", "session", &leaf)
            .unwrap_err();
        assert_eq!(denied.data["code"], "path_outside_root", "{denied:?}");
    }
}
