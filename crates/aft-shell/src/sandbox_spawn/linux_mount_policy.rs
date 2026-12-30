use std::path::{Path, PathBuf};

use super::checkout_controls::shell_denies;
use super::{
    absolute_env_path, git_worktree_paths, linked_git_file_grants, linked_git_grants,
    profile_candidate_exists, profile_candidate_is_dir, protect_worker_credential_services,
    resolve_git_policy, resolve_missing_repository_hooks, worker_jail_active, GitPolicy,
    SandboxHost,
};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use super::{
    build_slots,
    worker_reads::{grant_worker_pool_reads, worker_cargo_configs, worker_target_roots},
};
#[cfg(target_os = "linux")]
use crate::sandbox_profile::{LinuxMountPolicy, LocalSocketFolders, LoginSession};
use crate::{
    bash_background::profile_steps::{enter_profile_step, ProfileStep},
    config::SandboxMode,
    sandbox_profile::{resolved_env_deny_paths, SandboxProfile},
};

#[cfg(target_os = "linux")]
pub(super) mod system_ssh_config;

#[cfg(test)]
mod saved_output_tests;

pub(super) fn configured_shell_read_denies(
    ctx: &dyn SandboxHost,
    home: &Path,
) -> Result<Vec<PathBuf>, String> {
    let mut denies = Vec::new();
    for path in &ctx.config().sandbox.read_deny {
        let path = crate::access_policy::expand_home(path, home);
        denies.extend(
            crate::sandbox_profile::resolve_env_deny_paths(path, "sandbox.read_deny")
                .map_err(|error| error.to_string())?,
        );
    }
    Ok(denies)
}

const HOME_SESSION_STARTUP_CONTROLS: [&str; 8] = [
    ".zshenv",
    ".zlogin",
    ".bash_profile",
    ".bash_login",
    ".ssh/rc",
    ".config/fish",
    ".config/systemd/user",
    ".config/autostart",
];

fn standard_home_write_denies(home: &Path) -> impl Iterator<Item = PathBuf> + '_ {
    [
        ".zshrc",
        ".zprofile",
        ".bashrc",
        ".profile",
        ".gitconfig",
        ".config/git",
        "Library/LaunchAgents",
    ]
    .into_iter()
    .chain(HOME_SESSION_STARTUP_CONTROLS)
    .map(|path| home.join(path))
}

#[cfg(target_os = "macos")]
pub(super) fn finish_macos_strict(
    profile: &mut SandboxProfile,
    home: &Path,
    configured_read_denies: Vec<PathBuf>,
) {
    profile.write_deny.extend(configured_read_denies);
    profile
        .write_deny
        .extend(HOME_SESSION_STARTUP_CONTROLS.map(|path| home.join(path)));
    // The `gh` of a task is a link to this daemon's copy of its own program.
    // A copied app folder lies in the private storage, which the shell can't
    // read otherwise. A copy without an app folder lies in the task's folder.
    // On the way to the app is a second link, and following it needs a right
    // of its own.
    let program = crate::pinned_executable::path().ok();
    let app = program.and_then(|path| crate::pinned_executable::app_folder(&path));
    profile.data_policy.read_allow.extend(app);
    profile
        .data_policy
        .read_metadata_allow
        .extend(crate::pinned_executable::task_program_link());
}

#[cfg(target_os = "linux")]
pub(super) fn permissive(
    profile: &mut SandboxProfile,
    ctx: &dyn SandboxHost,
    home: &Path,
    project_roots: &[PathBuf],
) -> Result<(), String> {
    let (nested, deferred_read_only) = super::protected_folders::split_mounts(profile);
    let mut mounts = if profile.mode == SandboxMode::Credentials {
        LinuxMountPolicy {
            credential_masks: profile.read_deny.clone(),
            read_only: nested,
            deferred_read_only,
            ..Default::default()
        }
    } else {
        LinuxMountPolicy {
            credential_masks: configured_shell_read_denies(ctx, home)?,
            read_masks: profile.read_deny.clone(),
            read_only: profile.write_deny.iter().cloned().chain(nested).collect(),
            deferred_read_only,
            ..Default::default()
        }
    };
    mounts.login_session = Some(LoginSession::from_env());
    mounts.user_owned_files = system_ssh_config::included_files();
    mounts.local_sockets = local_socket_folders(home, project_roots);
    profile.linux_mounts = Some(mounts);
    Ok(())
}

#[cfg(target_os = "linux")]
pub(super) fn strict(
    profile: &mut SandboxProfile,
    ctx: &dyn SandboxHost,
    home: &Path,
    env_home: &Path,
    project_roots: &[PathBuf],
    control_roots: &[PathBuf],
) -> Result<(), String> {
    let mut read_only: Vec<_> = standard_home_write_denies(home).collect();
    let roots = project_roots
        .iter()
        .chain(control_roots)
        .collect::<std::collections::BTreeSet<_>>();
    for root in roots {
        read_only.extend(shell_denies(
            root,
            &resolve_git_policy(root)?,
            worker_jail_active(),
        )?);
    }
    profile.linux_mounts = Some(LinuxMountPolicy {
        read_masks: profile.read_deny.clone(),
        credential_masks: configured_shell_read_denies(ctx, env_home)?,
        read_only,
        login_session: Some(LoginSession::from_env()),
        user_owned_files: system_ssh_config::included_files(),
        local_sockets: local_socket_folders(home, project_roots),
        ..Default::default()
    });
    Ok(())
}

#[cfg(target_os = "linux")]
fn local_socket_folders(home: &Path, project_roots: &[PathBuf]) -> LocalSocketFolders {
    LocalSocketFolders {
        projects: project_roots.to_vec(),
        home: Some(home.to_path_buf()),
    }
}

/// Close the session's task store to a Strict command, and open what the
/// session itself may read in private folders: the outputs of its own tasks
/// there, and the tool results that a runner saved for it.
pub(super) fn grant_session_reads(
    policy: &mut crate::access_policy::AccessPolicy,
    session_store: &Path,
) {
    policy.add_session_store_floor(session_store.to_path_buf());
    policy.private_stores.session_task_read_dir = Some(session_store.to_path_buf());
    policy
        .private_stores
        .read_allow
        .extend(crate::saved_outputs::own_folders());
}

/// Build Standard's protected-path list without predicting the caches, sockets
/// or services a build will need. Each backend reports which denies it enforces.
pub(super) fn build_relaxed_profile(
    ctx: &dyn SandboxHost,
    home: &Path,
    roots: &[PathBuf],
    git_policies: &[GitPolicy],
    session_store: &Path,
    task_io: &Path,
    temp: &Path,
) -> Result<SandboxProfile, String> {
    enter_profile_step(ProfileStep::AccessPolicy);
    let mut policy = ctx
        .access_policy("")
        .map_err(|error| error.data.to_string())?;
    let read_deny = policy.absolute_floor.clone();
    let mut write_deny = read_deny.clone();
    write_deny.extend(standard_home_write_denies(home));
    let mut stores = policy.private_stores.clone();
    stores.deny.push(session_store.to_path_buf());
    stores.session_task_read_dir = Some(session_store.to_path_buf());
    stores.deny.extend([
        home.join(".local/share/cortexkit"),
        home.join(".local/state/cortexkit"),
        ctx.storage_dir(),
    ]);
    for key in ["XDG_DATA_HOME", "XDG_STATE_HOME"] {
        if let Some(base) = absolute_env_path(key) {
            stores
                .deny
                .extend(resolved_env_deny_paths(key, base.join("cortexkit")));
        }
    }
    stores.read_allow = roots.to_vec();
    stores.write_allow = roots.to_vec();
    if !worker_jail_active() {
        // The project can be a folder inside the agent's working folder. A
        // worker still reads only its own project.
        stores
            .read_allow
            .extend(policy.own_workspace().map(Path::to_path_buf));
    }
    for data in [
        Some(home.join(".local/share")),
        absolute_env_path("XDG_DATA_HOME"),
    ]
    .into_iter()
    .flatten()
    {
        // Workers already have their canonical checkout roots above.
        // Other workers' checkouts stay private; ancestor metadata does not
        // grant directory listings or access to their descendants.
        if !worker_jail_active() {
            stores
                .read_allow
                .push(data.join("cortexkit/alfonso/worktrees"));
        }
        stores.read_allow.push(data.join("cortexkit/bin"));
    }
    stores
        .read_allow
        .extend([temp.to_path_buf(), task_io.to_path_buf()]);
    stores
        .read_allow
        .extend(crate::saved_outputs::own_folders());
    stores
        .write_allow
        .extend([temp.to_path_buf(), task_io.to_path_buf()]);
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if worker_jail_active() {
        enter_profile_step(ProfileStep::WorkerPool);
        grant_worker_pool_reads(home, roots, &mut stores, &mut write_deny);
    }
    // Select grants against the complete credential and store floors before
    // protecting their control files or carving out sibling checkout denies.
    policy.absolute_floor = read_deny.clone();
    policy.private_stores = stores.clone();
    // The read limit hides the worker pool outside the worker's own
    // checkout, and the build-slot launcher sits in that pool.
    #[cfg(target_os = "linux")]
    let mut slot_files = Vec::new();
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if worker_jail_active() {
        let slots = build_slots::worker_build_slot_grants(home, roots, &policy);
        build_slots::add_build_slot_reads(&slots, &mut stores, &mut write_deny);
        #[cfg(target_os = "linux")]
        slot_files.extend(slots.files);
        policy.private_stores = stores.clone();
    }
    enter_profile_step(ProfileStep::CheckoutControls);
    let write_grants = policy.shell_grants(crate::access_policy::AccessOperation::Write);
    let mut control_roots = roots.to_vec();
    control_roots.extend(write_grants.iter().cloned());
    control_roots.sort_unstable();
    control_roots.dedup();
    let control_git_policies = control_roots
        .iter()
        .map(|root| resolve_git_policy(root))
        .collect::<Result<Vec<_>, _>>()?;
    let mut writable = roots.to_vec();
    writable.extend(linked_git_grants(git_policies));
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if worker_jail_active() {
        enter_profile_step(ProfileStep::WorkerPool);
        let targets = worker_target_roots(home, roots, &policy, &worker_cargo_configs(home, roots));
        stores.read_allow.extend(targets.iter().cloned());
        writable.extend(targets);
    }
    let files = linked_git_file_grants(git_policies);
    #[cfg(target_os = "linux")]
    let files = files.into_iter().chain(slot_files).collect::<Vec<_>>();
    stores.write_allow.extend(writable.iter().cloned());
    stores.write_allow.extend(files.iter().cloned());
    enter_profile_step(ProfileStep::CheckoutControls);
    let folders = super::protected_folders::ProtectedFolders::resolve(ctx, home)?;
    let mut checkout_denies = Vec::new();
    for (root, git) in control_roots.iter().zip(&control_git_policies) {
        write_deny.extend(shell_denies(root, git, worker_jail_active())?);
        stores.read_allow.extend(git.read_roots.iter().cloned());
        stores.read_allow.extend(git.hooks.iter().cloned());
        stores
            .read_allow
            .extend(git.configured_paths.iter().map(|(_, path)| path.clone()));
        stores
            .read_metadata_allow
            .extend(git.metadata_allow.iter().cloned());
        let mut metadata = Vec::new();
        for path in resolve_missing_repository_hooks(root, git, &mut metadata)? {
            if profile_candidate_is_dir(&path) {
                stores.read_allow.push(path);
            }
        }
        stores.read_metadata_allow.extend(metadata);
        for path in git_worktree_paths(root, git)? {
            if !roots.contains(&path) {
                checkout_denies.push(path);
            }
        }
    }
    // Select these before the lists they must respect receive more entries.
    let write_allow = folders.write_allow_outside(&[&read_deny, &stores.deny, &checkout_denies]);
    writable.extend(write_allow.iter().cloned());
    stores.write_allow.extend(write_allow);
    if folders.cover(task_io) {
        writable.push(task_io.to_path_buf());
    }
    checkout_denies.extend(folders.denies);
    enter_profile_step(ProfileStep::Body);
    let storage = ctx.storage_dir();
    for path in [
        crate::pinned_executable::shims_dir(&storage),
        crate::agent_child_env::managed_git_hooks_dir(&storage),
        crate::agent_child_env::configured_git_hooks_dir(&storage),
    ] {
        if profile_candidate_exists(&path) {
            stores.read_allow.push(path.clone());
        }
        write_deny.push(path);
    }
    if let Ok(binary) = crate::agent_child_env::shim_binary(&ctx.config()) {
        if profile_candidate_exists(&binary) {
            stores.read_allow.push(binary.clone());
        }
        // macOS checks a program in an app folder against the folder's other files.
        if let Some(app) = crate::pinned_executable::app_folder(&binary) {
            stores.read_allow.push(app.clone());
            write_deny.push(app);
        }
        write_deny.push(binary);
    }
    #[cfg(target_os = "macos")]
    write_deny.extend(crate::pinned_executable::launch_folders());
    #[cfg(target_os = "linux")]
    if let Some(pin) = crate::pinned_executable::linux_task_pin().map_err(|e| e.to_string())? {
        // The inner launcher and the task's shim use this exact image. The
        // private cache that contains the image stays masked.
        stores.read_files.push(pin);
    }
    stores
        .read_allow
        .retain(|path| profile_candidate_exists(path));
    writable.extend(write_grants.iter().cloned());
    stores.write_allow.extend(write_grants);
    stores
        .read_allow
        .extend(policy.shell_grants(crate::access_policy::AccessOperation::Read));
    enter_profile_step(ProfileStep::Credentials);
    let jailed = worker_jail_active();
    #[cfg(not(target_os = "linux"))]
    let mut read_deny = read_deny;
    let worker_gh_fence = if !jailed {
        stores
            .read_allow
            .extend(crate::worker_jail_canary::prepare_homes(home, false)?);
        None
    } else {
        // The Linux launcher installs its marker only after bubblewrap can
        // enforce it. Plain Standard Landlock keeps reporting no native fence.
        #[cfg(target_os = "linux")]
        let fence = crate::sandbox_profile::WorkerGhFence::Unenforced;
        #[cfg(not(target_os = "linux"))]
        let fence = {
            let dirs = crate::worker_jail_canary::prepare_homes(home, true)?;
            read_deny.extend(dirs.iter().cloned());
            write_deny.extend(dirs.iter().cloned());
            crate::sandbox_profile::WorkerGhFence::Canary {
                paths: dirs
                    .iter()
                    .map(|dir| dir.join(crate::worker_jail_canary::CANARY_FILE))
                    .collect(),
            }
        };
        Some(fence)
    };
    let mut profile = SandboxProfile {
        secret_proxy: false,
        local_secret: None,
        program_door: None,
        v: crate::sandbox_profile::SANDBOX_PROFILE_VERSION,
        mode: SandboxMode::Standard,
        worker_jail: false,
        keychain_deny: Vec::new(),
        deny_prefixes: Vec::new(),
        data_policy: stores,
        writable_roots: writable,
        writable_files: files,
        write_deny,
        write_deny_nested: checkout_denies,
        read_allow: Vec::new(),
        read_allow_listed: Vec::new(),
        read_deny,
        socket_deny: Vec::new(),
        loopback_tcp_connect_deny: Vec::new(),
        cache_roots: Vec::new(),
        temp_dir: temp.to_path_buf(),
        linux_mounts: None,
        worker_gh_fence,
        saved_grants: policy.grants.clone(),
    };
    if jailed {
        super::checkout_controls::protect_project_link_targets(&mut profile, &control_roots)?;
    }
    protect_worker_credential_services(&mut profile, home)?;
    Ok(profile)
}
