use super::{CatalogPreset, ErrorBody, RouteRole};
use crate::hashline::integration::RegistrationRequest;
use crate::subc::{remote_policy, RouteIdentity};

/// Key for a runner head's persisted edit mode. A code-mode call uses the
/// owner route's catalog and key. Only authenticated, scoped v1 routes have
/// a key.
pub(in crate::subc) fn head_catalog_key(
    identity: &RouteIdentity,
) -> Option<crate::db::rich_ui::PresetKey> {
    let identity = identity
        .run_owner
        .as_ref()
        .map_or(identity, |owner| &owner.owner_route);
    if identity.role != RouteRole::ToolProviderV1 {
        return None;
    }
    remote_policy::session_preset_key(identity, CatalogPreset::Head.name())
}

/// Persist the runner head's catalog edit mode and update the session's
/// hashline binding so `read` mints the tags its hashline `edit` uses.
///
/// A runner retains the catalog across AFT restarts and route rebinds, so
/// later calls are decoded using the database record. A catalog that no
/// longer uses hashline disables the binding an earlier hashline catalog
/// installed, but leaves bindings installed by other means alone. Do not
/// acknowledge the catalog if its edit mode cannot be written.
pub(in crate::subc) fn record_runner_head_edit_mode(
    ctx: &crate::context::AppContext,
    identity: &RouteIdentity,
    registration: RegistrationRequest,
) -> Result<(), ErrorBody> {
    let hashline = registration.effective();
    // Without a key or database the catalog omits hashline and its calls use
    // the standard grammar, so there is no edit mode to record.
    let (Some(key), Some(db)) = (head_catalog_key(identity), ctx.db()) else {
        return Ok(());
    };
    let unavailable = || {
        ErrorBody::new(
            "database_unavailable",
            "catalog edit mode persistence unavailable",
        )
    };
    let prior = {
        let conn = db.lock().map_err(|_| unavailable())?;
        let prior =
            crate::db::catalog_edit_modes::lookup(&conn, &key).map_err(|_| unavailable())?;
        crate::db::catalog_edit_modes::record(
            &conn,
            &key,
            hashline,
            crate::bash_background::persistence::unix_millis() as i64,
        )
        .map_err(|_| unavailable())?;
        prior
    };
    // Registering can wait for the session's in-flight edits to finish, so it
    // runs after the database lock is released.
    if hashline || prior == Some(true) {
        ctx.hashline_bindings().register(
            crate::run_tool_call::hashline_binding_root(ctx, &identity.project_root),
            identity.session.clone(),
            registration,
        );
    }
    Ok(())
}
