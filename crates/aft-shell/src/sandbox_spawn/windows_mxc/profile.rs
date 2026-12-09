use super::*;
use crate::access_policy::AccessOperation;
use crate::agent_child_env;
use crate::sandbox_profile::SandboxProfile;

mod git;
pub(super) mod tool_homes;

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
    let caches = tool_homes::approved(&home, |key| std::env::var_os(key));
    let mut profile = access
        .compile_shell(initial_temp.clone(), caches, Vec::new())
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
    let managed =
        agent_child_env::managed_sandbox_paths(&config, &ctx.storage_dir(), profile.worker_jail)?;
    for path in managed.into_iter().filter(|path| path.exists()) {
        profile.data_policy.read_allow.push(path.clone());
        profile.write_deny.push(path);
    }
    profile.read_allow.extend(
        tool_homes::cargo_read_paths(&home, std::env::var_os("CARGO_HOME"))
            .into_iter()
            .filter(|path| path.exists()),
    );
    if profile.worker_jail && mode == SandboxMode::Strict {
        profile.loopback_tcp_connect_deny = super::super::sccache_server_ports(
            std::env::var("SCCACHE_SERVER_PORT").ok().as_deref(),
        );
    }
    profile
        .read_deny
        .extend(config.sandbox.read_deny.iter().cloned());
    let mut control_roots = std::iter::once(checkout.clone())
        .chain(access.shell_grants(AccessOperation::Write))
        .collect::<Vec<_>>();
    for root in &control_roots {
        git::add(&mut profile, root, &access.roots)?;
    }
    control_roots.sort_unstable();
    control_roots.dedup();
    super::super::checkout_controls::add_mxc_worker_controls(&mut profile, &control_roots)?;
    super::super::add_credential_floor(&mut profile, &home, &[checkout])?;
    for path in tool_homes::credential_paths(&home, |key| std::env::var_os(key)) {
        profile.read_deny.push(path.clone());
        profile.write_deny.push(path);
    }
    if let Some(home) = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        super::super::add_credential_floor(&mut profile, &home, &access.roots)?;
    }
    Ok(profile)
}
