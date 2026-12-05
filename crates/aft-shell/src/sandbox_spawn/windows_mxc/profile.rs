use super::*;
use crate::access_policy::AccessOperation;
use crate::sandbox_profile::SandboxProfile;

pub(super) fn build(
    ctx: &dyn SandboxHost,
    principal: &AuthenticatedPrincipal,
    session_dir: &Path,
    mode: SandboxMode,
) -> Result<SandboxProfile, String> {
    let config = ctx.config();
    let home = crate::production_storage::account_home().map_err(|error| error.to_string())?;
    let checkout = match principal {
        AuthenticatedPrincipal::RouteBind { project_root, .. } => project_root.clone(),
        _ => config
            .project_root
            .clone()
            .map_or_else(std::env::current_dir, Ok)
            .map_err(|error| error.to_string())?,
    };
    let checkout = checkout.canonicalize().map_err(|error| error.to_string())?;
    let mut access = ctx
        .access_policy("")
        .map_err(|error| error.data.to_string())?;
    access.roots = vec![checkout.clone()];
    access.private_stores.deny.push(session_dir.to_path_buf());
    access.private_stores.read_allow.push(checkout.clone());
    access.private_stores.write_allow.push(checkout.clone());
    let initial_temp = std::env::temp_dir()
        .canonicalize()
        .map_err(|error| error.to_string())?;
    let mut profile = access
        .compile_shell(initial_temp.clone(), Vec::new(), Vec::new())
        .map_err(|error| error.to_string())?;
    // The launcher grants a private task directory after allocating its output
    // layout. Do not retain the placeholder system temp as a private exception.
    profile
        .data_policy
        .read_allow
        .retain(|path| path != &initial_temp);
    profile
        .data_policy
        .write_allow
        .retain(|path| path != &initial_temp);
    profile.mode = mode;
    profile.worker_jail = super::super::worker_jail_active();
    profile
        .read_deny
        .extend(config.sandbox.read_deny.iter().cloned());
    let write_roots = access.shell_grants(AccessOperation::Write);
    for root in [&checkout].into_iter().chain(&write_roots) {
        profile
            .write_deny
            .extend(super::super::checkout_controls::remote_control_denies(
                root,
            )?);
    }
    super::super::add_credential_floor(&mut profile, &home, &[checkout])?;
    if let Some(home) = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        super::super::add_credential_floor(&mut profile, &home, &access.roots)?;
    }
    Ok(profile)
}
