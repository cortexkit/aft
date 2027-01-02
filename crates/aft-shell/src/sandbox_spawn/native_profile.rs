//! Translates AFT's launcher profile into the shared `cortexkit-sandbox`
//! profile at launch time.
//!
//! AFT keeps its own profile (levels, roles and the worker gh fence) for the
//! spawn policy and for restart recovery. The native backends now live in the
//! shared crate, which names only what the operating system enforces, so each
//! AFT concept becomes one or more mechanism fields here. The translation is
//! per backend because AFT's Seatbelt and Linux renderers used different
//! subsets of the same profile (for example, Credentials on macOS renders only
//! its read denies and protected folders, while Linux also enforces its other
//! write denies).
#![cfg(unix)]

use crate::config::SandboxMode;
use crate::sandbox_profile::{SandboxProfile, WorkerGhFence};
use cortexkit_sandbox as native;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

mod local_sockets;
#[cfg(target_os = "linux")]
pub mod service_calls;

/// Background task identifiers are `bash-` and sixteen lowercase hex digits.
const TASK_ID_PREFIX: &str = "bash-";
const TASK_ID_HEX_DIGITS: usize = 16;
/// Landlock and bubblewrap snapshot at most this many saved commands of a
/// session; older ones stay unreadable rather than granting the session root.
pub const MAX_SESSION_READ_TASKS: usize = 500;
/// Suffix of the per-command GitHub read broker endpoints beside task temps.
const WORKER_READ_BROKER_SUFFIX: &str = ".gh-read.sock";

/// The native backend a translated profile is rendered for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeBackend {
    Seatbelt,
    Linux,
}

impl NativeBackend {
    /// The backend this build of the launcher applies.
    pub const fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::Seatbelt
        } else {
            Self::Linux
        }
    }
}

/// Recover AFT's level from a translated profile, for the re-entered launcher
/// inside bubblewrap, which receives only the shared profile.
pub fn level_of(profile: &native::SandboxProfile) -> SandboxMode {
    match profile.reads {
        native::ReadPolicy::AllowList => SandboxMode::Strict,
        native::ReadPolicy::DenyList if profile.deny_writes_to_read_denied => {
            SandboxMode::Credentials
        }
        native::ReadPolicy::DenyList => SandboxMode::Standard,
    }
}

/// The worker canary paths a confining launch must deny once applied.
pub fn canary_paths(profile: &SandboxProfile) -> &[PathBuf] {
    match &profile.worker_gh_fence {
        Some(WorkerGhFence::Canary { paths }) => paths,
        _ => &[],
    }
}

pub(super) fn scopes_signals(profile: &SandboxProfile) -> bool {
    profile.worker_jail && profile.mode != SandboxMode::Off
}

/// Translate a canonical, confining (not Off) AFT profile for `backend`.
pub fn native_profile(
    profile: &SandboxProfile,
    backend: NativeBackend,
) -> Result<native::SandboxProfile, String> {
    check_local_secret_support(profile, backend)?;
    let mode = profile.mode;
    let worker = profile.worker_jail;
    let mut data_policy = native::SandboxDataPolicy {
        deny: profile.data_policy.deny.clone(),
        read_allow: profile.data_policy.read_allow.clone(),
        read_files: profile.data_policy.read_files.clone(),
        write_allow: profile.data_policy.write_allow.clone(),
        read_metadata_allow: profile.data_policy.read_metadata_allow.clone(),
        readable_names_in: profile
            .data_policy
            .session_task_read_dir
            .as_ref()
            .map(|dir| session_task_reads(dir, backend)),
    };
    let mut translated = native::SandboxProfile {
        deny_process_inspection: profile.secret_proxy,
        v: native::SANDBOX_PROFILE_VERSION,
        reads: if mode == SandboxMode::Strict {
            native::ReadPolicy::AllowList
        } else {
            native::ReadPolicy::DenyList
        },
        enforce_macos_read_allow_list: false,
        network: native::NetworkPolicy::Inherit,
        scope_signals: scopes_signals(profile),
        case_insensitive_nested_write_denies: worker,
        deny_authorization_services: worker,
        deny_writes_to_read_denied: mode == SandboxMode::Credentials,
        die_with_parent: false,
        landlock_fallback: if profile
            .linux_mounts
            .as_ref()
            .is_some_and(|mounts| mounts.require_bubblewrap)
        {
            native::LandlockFallback::Refuse
        } else {
            native::LandlockFallback::Degrade
        },
        list_directories: Vec::new(),
        keychain_deny: profile.keychain_deny.clone(),
        deny_prefixes: profile.deny_prefixes.clone(),
        data_policy: native::SandboxDataPolicy::default(),
        writable_roots: profile.writable_roots.clone(),
        writable_files: profile.writable_files.clone(),
        write_deny: profile.write_deny.clone(),
        write_deny_nested: profile.write_deny_nested.clone(),
        read_allow: profile.read_allow.clone(),
        read_allow_listed: profile.read_allow_listed.clone(),
        read_deny: profile.read_deny.clone(),
        socket_deny: profile.socket_deny.clone(),
        socket_scope: None,
        loopback_tcp_connect_deny: profile.loopback_tcp_connect_deny.clone(),
        cache_roots: profile.cache_roots.clone(),
        temp_dir: profile.temp_dir.clone(),
        must_be_denied_after_apply: Vec::new(),
        denied_when_mounts_apply: Vec::new(),
        linux_mounts: None,
    };
    match backend {
        NativeBackend::Seatbelt => {
            if mode == SandboxMode::Credentials {
                // AFT's Credentials Seatbelt profile renders only its read
                // denies (as read and write denies), its prefixes, protected
                // folders, the ancestors of all three, socket denies and
                // keychain item lookups.
                translated.deny_process_inspection = false;
                translated.deny_authorization_services = false;
                translated.case_insensitive_nested_write_denies = false;
                translated.keychain_deny.clear();
                let read_deny = &profile.read_deny;
                translated.write_deny.retain(|path| {
                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    if crate::rm_guard::is_protected_root(path, &data_policy.read_allow) {
                        return true;
                    }
                    // The door's scripts and manifest stay immutable even
                    // when Credentials otherwise leaves task storage writable.
                    read_deny.contains(path)
                        || (profile.program_door.is_some()
                            && path.file_name().is_some_and(|name| {
                                name == aft_base::pinned_executable::TASK_IMAGE_DIR
                            })
                            && data_policy
                                .read_files
                                .iter()
                                .any(|file| file.starts_with(path)))
                });
                data_policy = native::SandboxDataPolicy::default();
            } else {
                if worker {
                    translated.socket_scope = Some(worker_broker_scope(profile)?);
                } else {
                    // Only workers render keychain directory denies. Heads never
                    // carry them in production profiles.
                    translated.keychain_deny.clear();
                }
                // Render the metadata grants that let the gh shim resolve its
                // marker. AFT verifies the denies itself after applying.
                translated.must_be_denied_after_apply = canary_paths(profile).to_vec();
            }
        }
        NativeBackend::Linux => {
            translated.linux_mounts = profile
                .linux_mounts
                .as_ref()
                .map(|mounts| linux_mounts(profile, mounts));
            let canaries = canary_paths(profile).to_vec();
            if mode == SandboxMode::Strict {
                translated.must_be_denied_after_apply = canaries;
            } else if translated.linux_mounts.is_some() {
                // Broad-write levels prove the fence only through bubblewrap's
                // masks; the direct Landlock fallback does not install it.
                translated.denied_when_mounts_apply = canaries;
                #[cfg(target_os = "linux")]
                if mode == SandboxMode::Standard && worker {
                    let marker = aft_github::worker_jail_canary::linux_standard_marker_path();
                    if !translated.denied_when_mounts_apply.contains(&marker) {
                        translated.denied_when_mounts_apply.push(marker.clone());
                    }
                    if let (Some(mounts), Some(anchor)) =
                        (translated.linux_mounts.as_mut(), marker.parent())
                    {
                        if !mounts.no_search_dirs.iter().any(|dir| dir == anchor) {
                            mounts.no_search_dirs.push(anchor.to_path_buf());
                        }
                    }
                }
            }
            translated.list_directories = profile
                .linux_mounts
                .as_ref()
                .map(|mounts| hook_listing_roots(profile, mounts))
                .unwrap_or_default();
        }
    }
    translated.data_policy = data_policy;
    Ok(translated)
}

fn local_secret_resources(
    profile: &SandboxProfile,
) -> Option<&crate::sandbox_profile::LocalSecretProfile> {
    profile.local_secret.as_ref().filter(|local| {
        local.helper_socket.is_some() || local.proxy.is_some() || !local.read_only_files.is_empty()
    })
}

/// The shared launcher's optional rules for a confined shell. No sandboxed
/// shell may ask a system service to start a program, because that program
/// would not inherit the sandbox. Seatbelt calls with registered sockets or a
/// proxy also get their exact paths, which the launcher validates before exec.
/// Linux calls name the files that must show as the user's own: bubblewrap
/// shows root's files as nobody's, and ssh refuses such configuration files. They
/// also name the local sockets that stay open where bubblewrap is missing.
pub fn optional_rules(
    profile: &SandboxProfile,
    backend: NativeBackend,
) -> Result<native::SandboxOptionalRules, String> {
    let mut rules = native::SandboxOptionalRules::default();
    rules.deny_app_launch = true;
    // Seatbelt can't start a setuid program, so `ps` runs outside. It shows
    // nothing that the command couldn't read itself: macOS gives every process
    // the arguments and environment of its user's other processes.
    rules.allow_ps = backend == NativeBackend::Seatbelt;
    if backend == NativeBackend::Linux {
        rules.local_sockets = Some(local_sockets::reachable(profile));
        rules.announced_sockets = profile.announced_socket_channel().and_then(|channel| {
            let sockets: Vec<_> = profile.helper_sockets().map(Path::to_path_buf).collect();
            (!sockets.is_empty()).then(|| native::AnnouncedSockets::new(sockets, channel))
        });
    }
    if let Some(mounts) = profile
        .linux_mounts
        .as_ref()
        .filter(|_| backend == NativeBackend::Linux)
    {
        rules.user_owned_files = mounts.user_owned_files.clone();
    }
    if backend != NativeBackend::Seatbelt {
        return Ok(rules);
    }
    let mut scopes = BTreeMap::<_, Vec<_>>::new();
    for socket in profile.helper_sockets() {
        let directory = socket
            .parent()
            .and_then(Path::parent)
            .ok_or("helper socket has no scope directory")?;
        scopes
            .entry(directory)
            .or_default()
            .push(socket.to_path_buf());
    }
    // Both listeners can have the same scope directory. One rule must name
    // both exceptions, or each rule denies the other's socket.
    for (directory, sockets) in scopes {
        rules
            .nested_socket_scopes
            .push(native::NestedSocketScope::new(
                directory.to_path_buf(),
                "aft-secret-",
                "agent.sock",
                sockets,
            ));
    }
    if let Some(local) = local_secret_resources(profile) {
        if let Some(proxy) = &local.proxy {
            rules.loopback_tcp_connect_allow.push(proxy.port);
            rules.read_only_files.push(proxy.ca_bundle.clone());
        }
        rules
            .read_only_files
            .extend(local.read_only_files.iter().cloned());
    }
    Ok(rules)
}

fn check_local_secret_support(
    profile: &SandboxProfile,
    backend: NativeBackend,
) -> Result<(), String> {
    // Neither the bubblewrap mount namespace nor the shared Landlock policy
    // enforces these TCP connect restrictions.
    if backend == NativeBackend::Linux
        && local_secret_resources(profile).is_some()
        && !profile.loopback_tcp_connect_deny.is_empty()
    {
        return Err("local secret delivery cannot enforce the Linux loopback port policy".into());
    }
    Ok(())
}

fn session_task_reads(dir: &Path, backend: NativeBackend) -> native::ReadableNames {
    use crate::bash_background::persistence::{
        is_task_record_name, readable_task_file_names, TaskLayout,
    };
    // Linux grants the file that a name stands for while the sandbox is set up.
    // AFT replaces a task's record at every state change, also during that
    // setup: bubblewrap then can't mount it and the command doesn't start, and
    // a grant that did succeed would show an old state. Seatbelt checks the
    // name at each access, so macOS keeps the record.
    let names = |layout| {
        let mut names = readable_task_file_names(layout);
        if backend == NativeBackend::Linux {
            names.retain(|name| !is_task_record_name(layout, name));
        }
        names
    };
    native::ReadableNames {
        dir: dir.to_path_buf(),
        prefix: TASK_ID_PREFIX.to_string(),
        hex_digits: TASK_ID_HEX_DIGITS,
        directory_names: names(TaskLayout::Directory),
        flat_names: names(TaskLayout::Flat),
        max_entries: MAX_SESSION_READ_TASKS,
    }
}

/// A worker may connect to its own GitHub read broker, never another
/// command's. The endpoints are host-owned siblings of the task temps.
fn worker_broker_scope(profile: &SandboxProfile) -> Result<native::SocketScope, String> {
    let name = profile
        .temp_dir
        .file_name()
        .ok_or("worker temp has no name")?
        .to_string_lossy();
    let own_socket = profile
        .temp_dir
        .with_file_name(format!("{name}{WORKER_READ_BROKER_SUFFIX}"));
    let root = super::managed_task_temp_root();
    // The deny matches only `ROOT/<name>.gh-read.sock`, direct children of the
    // root. An endpoint anywhere else (a provider temp under a subdirectory,
    // or a test's temp) can never match it, so an exception for it would
    // change nothing; the shared profile accepts exceptions only inside the
    // scope directory, so leave it out.
    let allowed = if own_socket.parent() == Some(root) {
        vec![own_socket]
    } else {
        Vec::new()
    };
    Ok(native::SocketScope {
        directory: root.to_path_buf(),
        denied_suffix: WORKER_READ_BROKER_SUFFIX.to_string(),
        allowed,
    })
}

fn linux_mounts(
    profile: &SandboxProfile,
    mounts: &crate::sandbox_profile::LinuxMountPolicy,
) -> native::LinuxMountPolicy {
    let governed = matches!(profile.mode, SandboxMode::Standard | SandboxMode::Strict);
    native::LinuxMountPolicy {
        credential_masks: mounts.credential_masks.clone(),
        read_masks: mounts.read_masks.clone(),
        read_only: mounts.read_only.clone(),
        deferred_read_only: mounts.deferred_read_only.clone(),
        executable_alias: mounts.task_executable_alias.clone(),
        allowed_sockets: mounts.worker_read_broker_socket.iter().cloned().collect(),
        credential_mask_prefixes: mounts
            .cargo_homes
            .iter()
            .map(|home| home.join("credentials"))
            .collect(),
        // Each canary directory becomes a mode-0000 mount, so reading the
        // marker fails with permission denied instead of not-found.
        no_search_dirs: if profile.mode == SandboxMode::Credentials {
            Vec::new()
        } else {
            canary_paths(profile)
                .iter()
                .filter_map(|path| path.parent().map(Path::to_path_buf))
                .collect()
        },
        check_mask_and_deferred_links: governed,
        // Read-only project settings can point through replaceable links in
        // a worker's writable cache or task temp, not just in the checkout.
        check_controls_in_all_write_roots: profile.worker_jail,
        fallback_write_deny: mounts.fallback_write_deny.clone(),
    }
}

fn paths_overlap(left: &Path, right: &Path) -> bool {
    left == right || left.starts_with(right) || right.starts_with(left)
}

/// Landlock READ_DIR is recursive. A Strict head may list a checkout only when
/// the default hooks directory is the sole read exclusion that overlaps it.
/// Computed against the original mount policy, before bubblewrap or the
/// direct fallback filter it.
fn hook_listing_roots(
    profile: &SandboxProfile,
    mounts: &crate::sandbox_profile::LinuxMountPolicy,
) -> Vec<PathBuf> {
    if profile.mode != SandboxMode::Strict || profile.worker_jail {
        return Vec::new();
    }
    profile
        .writable_roots
        .iter()
        .filter(|root| {
            let hooks = root.join(".git/hooks");
            let overlaps = |path: &PathBuf| paths_overlap(root, path);
            profile.data_policy.read_allow.contains(root)
                && mounts.read_masks.contains(&hooks)
                && profile.read_deny.contains(&hooks)
                && !profile
                    .read_deny
                    .iter()
                    .chain(&mounts.read_masks)
                    .any(|path| *path != hooks && overlaps(path))
                && !profile.data_policy.deny.iter().any(overlaps)
                && !mounts.credential_masks.iter().any(overlaps)
                && !profile.deny_prefixes.iter().any(|prefix| {
                    prefix.starts_with(root)
                        || root
                            .as_os_str()
                            .as_encoded_bytes()
                            .starts_with(prefix.as_os_str().as_encoded_bytes())
                })
        })
        .cloned()
        .collect()
}
