//! Bind a standalone request to the edit format its host registration shows the
//! model. See [`aft_base::edit_registration`] for what a registration is.

use serde_json::{json, Value};

use aft_base::edit_registration::EditRegistration;

use crate::context::AppContext;
use crate::protocol::{RawRequest, Response};

/// A request's session now uses the format of the registration it carried.
pub struct BoundRegistration {
    /// The project's config asks for hashline edits, the host registered the
    /// standard tool, and this is the session's first call that shows it.
    pub report_downgrade: bool,
}

/// Bind the request's session to the registration it carries, or do nothing
/// when it carries none. Every request brings its registration, so a session
/// is bound again after the process restarts.
///
/// The refusal names both formats: two registrations that disagree about one
/// live session mean the model was shown one tool and the call was made
/// through the other, and reading it either way could apply the wrong edit.
pub fn bind(req: &RawRequest, ctx: &AppContext) -> Result<Option<BoundRegistration>, Response> {
    let registration = match EditRegistration::from_request(req) {
        Ok(Some(registration)) => registration,
        Ok(None) => return Ok(None),
        Err(message) => return Err(Response::error(&req.id, "invalid_request", message)),
    };
    let config = ctx.config();
    let project_root = config
        .project_root
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let root = crate::run_tool_call::hashline_binding_root(ctx, &project_root);
    match ctx.hashline_bindings().register_for_lease(
        &root,
        req.session(),
        &registration,
        config.hashline_enabled,
    ) {
        Ok(outcome) => Ok(Some(BoundRegistration {
            report_downgrade: outcome.downgrade.is_some() && !outcome.stores_preserved,
        })),
        Err(conflict) => Err(Response::error(
            &req.id,
            "edit_registration_conflict",
            format!(
                "This session is registered with the {} edit format, but this call comes from a registration with the {} edit format. The project is open twice with different edit settings. Close one of them, then try again.",
                conflict.registered.name(),
                conflict.requested.name(),
            ),
        )),
    }
}

/// Handle `release_edit_registration`: the host closed the project that owned
/// this lease, so its sessions may be registered with another format.
pub fn handle_release(req: &RawRequest, ctx: &AppContext) -> Response {
    let Some(lease) = req
        .params
        .get("lease")
        .and_then(Value::as_str)
        .filter(|lease| !lease.is_empty())
    else {
        return Response::error(
            &req.id,
            "invalid_request",
            "release_edit_registration: missing required string param 'lease'",
        );
    };
    Response::success(
        &req.id,
        json!({ "released_sessions": ctx.hashline_bindings().release_lease(lease) }),
    )
}
