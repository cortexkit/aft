use super::*;
use crate::agent_child_env;
use crate::sandbox_profile::{SandboxProfile, CARGO_HOME_FILES};

mod controls;
pub(super) mod tool_homes;

pub(super) fn build(
    ctx: &dyn SandboxHost,
    principal: &AuthenticatedPrincipal,
    session_dir: &Path,
    mode: SandboxMode,
) -> Result<(SandboxProfile, PathBuf), String> {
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
    // The runners' data folder is in the local application data, which the
    // policy doesn't close as a whole.
    access
        .private_stores
        .deny
        .extend(access.saved_outputs().to_vec());
    access
        .private_stores
        .read_allow
        .extend(crate::saved_outputs::own_folders());
    access.private_stores.read_allow.push(checkout.clone());
    access.private_stores.write_allow.push(checkout.clone());
    let folders = if mode == SandboxMode::Strict {
        Default::default()
    } else {
        super::super::protected_folders::ProtectedFolders::resolve(ctx, &home)?
    };
    // For a folder that both settings name, the protection wins.
    access.shell_write_allow.retain(|path| {
        !path
            .canonicalize()
            .is_ok_and(|path| folders.denies.contains(&path))
    });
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
    if super::super::level_policy::protects_outside_project_changes(mode, &access.outside) {
        profile.windows_change_homes.push(home.clone());
    }
    profile.worker_jail = super::super::worker_jail_active();
    let managed =
        agent_child_env::managed_sandbox_paths(&config, &ctx.storage_dir(), profile.worker_jail)?;
    for path in managed.into_iter().filter(|path| path.exists()) {
        profile.data_policy.read_allow.push(path.clone());
        profile.write_deny.push(path);
    }
    add_cargo_paths(
        &mut profile,
        &tool_homes::cargo_home(&home, std::env::var_os("CARGO_HOME")),
    );
    if profile.worker_jail && mode == SandboxMode::Strict {
        profile.loopback_tcp_connect_deny = super::super::sccache_server_ports(
            std::env::var("SCCACHE_SERVER_PORT").ok().as_deref(),
        );
    }
    profile
        .read_deny
        .extend(config.sandbox.read_deny.iter().cloned());
    super::super::protected_folders::protect_inside_writable(&mut profile, &folders);
    controls::add(&mut profile, &access)?;
    super::super::add_credential_floor(&mut profile, &home, std::slice::from_ref(&checkout))?;
    for path in tool_homes::credential_paths(&home, |key| std::env::var_os(key)) {
        profile.read_deny.push(path.clone());
        profile.write_deny.push(path);
    }
    if let Some(home) = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        super::super::add_credential_floor(&mut profile, &home, &access.roots)?;
        if !profile.windows_change_homes.is_empty() {
            profile.windows_change_homes.insert(0, home);
        }
    }
    Ok((profile, checkout))
}

fn add_cargo_paths(profile: &mut SandboxProfile, cargo_home: &Path) {
    profile.read_allow.extend(
        ["bin", "config", "config.toml"]
            .map(|name| cargo_home.join(name))
            .into_iter()
            .filter(|path| path.exists()),
    );
    if cargo_home.is_dir() {
        // Cargo creates locks and journals as needed. Keep missing names, but
        // don't grant directories or links in place of the expected files.
        profile.writable_files.extend(
            CARGO_HOME_FILES
                .iter()
                .map(|name| cargo_home.join(name))
                .filter(|path| match std::fs::symlink_metadata(path) {
                    Ok(metadata) => metadata.is_file(),
                    Err(error) => error.kind() == io::ErrorKind::NotFound,
                }),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::BTreeSet, fs};

    #[test]
    fn mxc_profile_grants_cargo_cache_files_only_under_an_existing_home() {
        let fixture = tempfile::tempdir().unwrap();
        let home = fixture.path();
        let mut profile = SandboxProfile::build(
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            home.to_path_buf(),
        )
        .unwrap();
        add_cargo_paths(&mut profile, &tool_homes::cargo_home(home, None));
        assert!(profile.writable_files.is_empty());

        let cargo = home.join("custom-cargo");
        fs::create_dir_all(cargo.join("bin")).unwrap();
        fs::create_dir(cargo.join(".global-cache-wal")).unwrap();
        fs::write(cargo.join("config.toml"), "").unwrap();
        fs::write(cargo.join("credentials.toml"), "").unwrap();
        fs::write(cargo.join(".package-cache"), "").unwrap();
        add_cargo_paths(
            &mut profile,
            &tool_homes::cargo_home(home, Some(cargo.clone().into_os_string())),
        );

        let expected = [
            ".package-cache",
            ".package-cache-mutate",
            ".global-cache",
            ".global-cache-journal",
            ".global-cache-shm",
        ]
        .map(|name| cargo.join(name));
        assert_eq!(
            profile.writable_files.into_iter().collect::<BTreeSet<_>>(),
            BTreeSet::from(expected)
        );
        assert_eq!(
            profile.read_allow,
            [cargo.join("bin"), cargo.join("config.toml")]
        );
        assert!(profile.writable_roots.is_empty());
    }
}
