use super::{
    emit_linux_warning, exec_target, landlock_backend, read_profile, seal_failure_fd,
    signal_scope_label, verify_worker_gh_fence, LaunchArgs, SandboxLaunchError,
    SESSION_DBUS_KEYRING, SESSION_DBUS_KEYRING_REASON,
};
use aft::config::SandboxMode;
use aft::sandbox_profile::{LinuxMountPolicy, SandboxProfile, WorkerGhFence};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{self, Seek, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;

mod mounts;
use mounts::{Mount, Snapshot};
mod handoff;

#[cfg(test)]
mod tests;

const BWRAP: &str = "/usr/bin/bwrap";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fallback {
    Missing,
    UserNamespaceUnavailable,
}

impl Fallback {
    fn code(self) -> &'static str {
        match self {
            Self::Missing => "bwrap_missing",
            Self::UserNamespaceUnavailable => "bwrap_user_namespace_unavailable",
        }
    }
}

pub(super) fn launch(args: &LaunchArgs, profile: SandboxProfile) -> Result<(), SandboxLaunchError> {
    launch_with_probe(args, profile, probe)
}

fn launch_with_probe(
    args: &LaunchArgs,
    profile: SandboxProfile,
    probe: impl FnOnce() -> Result<Option<Fallback>, String>,
) -> Result<(), SandboxLaunchError> {
    if let Some(fd) = args.failure_fd {
        // Keep the engine's failure descriptor writable here. Bubblewrap and
        // the inner launcher use a separate descriptor to report setup status.
        seal_failure_fd(fd).map_err(SandboxLaunchError::unavailable)?;
    }
    if let Some(reason) = probe().map_err(SandboxLaunchError::unavailable)? {
        let (profile, listing_dirs) = fallback_profile(profile, reason)?;
        super::apply_linux_sandbox(
            &profile,
            &listing_dirs,
            fallback_exact_write_denies(&profile),
        )?;
        return exec_target(&args.command);
    }
    exec_bwrap(args, profile)
}

fn bwrap_command(path: &Path) -> Command {
    let mut command = Command::new(path);
    // Keep the network, PID namespace, devices and terminal the command had
    // before launch. Prevent the payload from creating a user namespace of its own.
    command.args(["--unshare-user", "--disable-userns", "--dev-bind", "/", "/"]);
    command
}

fn probe() -> Result<Option<Fallback>, String> {
    probe_at(Path::new(BWRAP))
}

pub(super) fn available() -> bool {
    matches!(probe(), Ok(None))
}

fn probe_at(path: &Path) -> Result<Option<Fallback>, String> {
    match std::fs::metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(Some(Fallback::Missing))
        }
        Err(error) => return Err(format!("cannot inspect {BWRAP}: {error}")),
        Ok(_) => {}
    }
    let output = bwrap_command(path)
        .current_dir("/")
        .env("LC_ALL", "C")
        .args(["--", "/usr/bin/true"])
        .output()
        .map_err(|error| format!("cannot execute {BWRAP}: {error}"))?;
    if output.status.success() {
        return Ok(None);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    if output.status.code() == Some(1)
        && stderr.starts_with("bwrap: No permissions to create a new namespace, likely because the kernel does not allow non-privileged user namespaces.")
    {
        return Ok(Some(Fallback::UserNamespaceUnavailable));
    }
    Err(format!(
        "bubblewrap namespace probe failed: {} ({})",
        stderr.trim_end(),
        output.status
    ))
}

fn fallback_profile(
    mut profile: SandboxProfile,
    reason: Fallback,
) -> Result<(SandboxProfile, Vec<PathBuf>), SandboxLaunchError> {
    let broad_writes = matches!(
        profile.mode,
        SandboxMode::Credentials | SandboxMode::Standard
    );
    let mut mounts = profile.linux_mounts.take();
    if let Some(mounts) = &mut mounts {
        profile.write_deny.append(&mut mounts.fallback_write_deny);
        if broad_writes {
            // Standard carries configured read denies in the mount policy.
            // Keep socket masks separate: Landlock cannot block a connection.
            profile.read_deny.extend(
                mounts
                    .credential_masks
                    .iter()
                    .filter(|path| !landlock_backend::is_unix_socket(path))
                    .cloned(),
            );
        }
    }
    if broad_writes && profile.worker_gh_fence.is_some() {
        // The direct Landlock read split does not install the marker the gh
        // shim uses to tell worker shells from head shells.
        profile.worker_gh_fence = Some(WorkerGhFence::Unenforced);
    }
    let profile = profile
        .canonicalize_for_launch()
        .map_err(|error| SandboxLaunchError::unavailable(error.to_string()))?;
    if let Some(mounts) = &mounts {
        for_blocked_mount_layer(&profile, mounts, reason);
    }
    let listing_dirs = hook_listing_roots(&profile, mounts.as_ref());
    Ok((profile, listing_dirs))
}

fn fallback_exact_write_denies(profile: &SandboxProfile) -> &[PathBuf] {
    if profile.mode == SandboxMode::Strict {
        &profile.write_deny_nested
    } else {
        &[]
    }
}

fn hook_listing_roots(profile: &SandboxProfile, mounts: Option<&LinuxMountPolicy>) -> Vec<PathBuf> {
    let Some(mounts) = mounts else {
        return Vec::new();
    };
    if profile.mode != SandboxMode::Strict || profile.worker_jail {
        return Vec::new();
    }
    // Landlock READ_DIR is recursive. Allow listing only when the default
    // hooks directory is the sole read exclusion that overlaps the checkout.
    profile
        .writable_roots
        .iter()
        .filter(|root| {
            let hooks = root.join(".git/hooks");
            let overlaps = |path: &PathBuf| super::paths_overlap(root, path);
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

fn for_blocked_mount_layer(profile: &SandboxProfile, policy: &LinuxMountPolicy, reason: Fallback) {
    let mut unenforced = vec![reason.code().to_string()];
    for path in policy.credential_masks.iter().chain(&policy.read_masks) {
        if matches!(
            profile.mode,
            SandboxMode::Credentials | SandboxMode::Standard
        ) && profile.read_deny.contains(path)
            && !landlock_backend::is_unix_socket(path)
        {
            // The direct Landlock report covers these read denies instead.
            continue;
        }
        unenforced.push(format!("mask:{}", path.display()));
    }
    let exact_write_denies = fallback_exact_write_denies(profile);
    let write_roots = profile.write_allow_roots();
    for path in policy.read_only.iter().chain(&policy.deferred_read_only) {
        // Omitting an exact write rule protects the file only if no directory
        // grant still allows writes to it.
        if exact_write_denies.contains(path)
            && profile.writable_files.contains(path)
            && !write_roots.iter().any(|root| path.starts_with(root))
        {
            continue;
        }
        unenforced.push(format!("read_only_bind:{}", path.display()));
    }
    for path in &profile.data_policy.deny {
        unenforced.push(format!("mask:{}", path.display()));
    }
    for path in &profile.socket_deny {
        unenforced.push(format!("socket_deny:{}", path.display()));
    }
    if profile.mode != SandboxMode::Strict && !profile.loopback_tcp_connect_deny.is_empty() {
        unenforced.push("sccache_server_unblockable_on_landlock".to_string());
    }
    for path in &policy.cargo_homes {
        unenforced.push(format!("mask:{}*", path.join("credentials").display()));
    }
    unenforced.sort_unstable();
    unenforced.dedup();
    eprintln!("sandbox-launch: profile={} unenforced=[{}] (bubblewrap unavailable; using direct Landlock)", profile.mode, unenforced.join(","));
}

#[derive(Deserialize, Serialize)]
struct InnerProfile {
    profile: SandboxProfile,
    unenforced: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    listing_dirs: Vec<PathBuf>,
}

#[derive(Deserialize, Serialize)]
struct InnerLaunch {
    #[serde(flatten)]
    inner: InnerProfile,
    signals: handoff::PayloadSignals,
}

impl InnerProfile {
    fn mount_report(&self) -> String {
        let backend = if self.profile.mode == SandboxMode::Strict {
            "bwrap+landlock"
        } else {
            "bwrap"
        };
        let session_bus_reason = if self
            .unenforced
            .iter()
            .any(|entry| entry == SESSION_DBUS_KEYRING)
        {
            SESSION_DBUS_KEYRING_REASON
        } else {
            ""
        };
        format!(
            "sandbox-launch: profile={} backend={backend} unenforced=[{}]{session_bus_reason}",
            self.profile.mode,
            self.unenforced.join(",")
        )
    }
}

fn prepare_inner(mut profile: SandboxProfile, snapshot: &Snapshot) -> InnerProfile {
    let protected = |path: &Path| {
        path.ancestors()
            .find_map(|ancestor| snapshot.mounts.get(ancestor))
            .is_some_and(|mount| !matches!(mount, Mount::Guard | Mount::WriteException))
    };
    let listing_dirs = hook_listing_roots(&profile, profile.linux_mounts.as_ref());
    profile.linux_mounts = None;
    profile.write_deny_nested.retain(|path| !protected(path));
    profile.socket_deny.retain(|path| !protected(path));
    // The mount report names the prefix rather than describing Landlock's
    // inability to enforce it. Landlock itself does not use prefix rules.
    profile.deny_prefixes.clear();
    let mut unenforced = snapshot.unenforced.clone();
    // The mount masks do not block access to the D-Bus session socket.
    // Strict already reports this limitation when it prints its Landlock warnings.
    if profile.worker_jail
        && matches!(
            profile.mode,
            SandboxMode::Standard | SandboxMode::Credentials
        )
    {
        unenforced.push(SESSION_DBUS_KEYRING.to_string());
    }
    if profile.worker_gh_fence == Some(WorkerGhFence::Unenforced) {
        unenforced.push(format!(
            "operator gh fence: unenforced ({} profile)",
            profile.mode
        ));
    }
    unenforced.sort_unstable();
    unenforced.dedup();
    InnerProfile {
        profile,
        unenforced,
        listing_dirs,
    }
}

fn prepare_standard_worker_fence(profile: &mut SandboxProfile) -> Result<(), String> {
    if profile.mode == SandboxMode::Standard && profile.worker_jail {
        let marker = aft_base::worker_jail_canary::prepare_linux_standard()?;
        match &mut profile.worker_gh_fence {
            Some(WorkerGhFence::Canary { paths }) => {
                if !paths.contains(&marker) {
                    paths.push(marker);
                }
            }
            fence => {
                *fence = Some(WorkerGhFence::Canary {
                    paths: vec![marker],
                });
            }
        }
    }
    Ok(())
}

fn exec_bwrap(args: &LaunchArgs, mut profile: SandboxProfile) -> Result<(), SandboxLaunchError> {
    let unavailable = |error: io::Error| SandboxLaunchError::unavailable(error.to_string());
    prepare_standard_worker_fence(&mut profile).map_err(SandboxLaunchError::unavailable)?;
    let executable = std::env::current_exe().map_err(unavailable)?;
    let snapshot =
        Snapshot::take(&profile, &executable).map_err(SandboxLaunchError::unavailable)?;
    let inner = prepare_inner(profile, &snapshot);
    let handoff = handoff::Handoff::new().map_err(unavailable)?;
    let profile_fd = write_inner_launch(inner, handoff.payload_signals())?;

    let mut command = bwrap_command(Path::new(BWRAP));
    let (_mount_args, _empty_files) = append_mounts(&mut command, snapshot).map_err(unavailable)?;
    append_target(&mut command, args, &executable, profile_fd.as_raw_fd());
    handoff.supervise(&mut command)
}

fn append_target(command: &mut Command, args: &LaunchArgs, executable: &Path, profile_fd: RawFd) {
    command
        .arg("--")
        .arg(executable)
        .args(["sandbox-launch", "--bwrap-inner", "--profile-fd"])
        .arg(profile_fd.to_string());
    if let Some(path) = &args.failure_marker {
        command.arg("--failure-marker").arg(path);
    }
    command
        .arg("--failure-fd")
        .arg(handoff::INNER_FD.to_string())
        .arg("--")
        .args(&args.command);
}

#[cfg(test)]
#[path = "tests/bubblewrap_golden_support.rs"]
pub(super) mod golden_support;

fn write_inner_launch(
    inner: InnerProfile,
    signals: handoff::PayloadSignals,
) -> Result<File, SandboxLaunchError> {
    let unavailable = |error: io::Error| SandboxLaunchError::unavailable(error.to_string());
    let mut fd = memfd(c"aft-bwrap-profile").map_err(unavailable)?;
    serde_json::to_writer(&mut fd, &InnerLaunch { inner, signals })
        .map_err(|error| SandboxLaunchError::unavailable(error.to_string()))?;
    fd.rewind().map_err(unavailable)?;
    Ok(fd)
}

fn append_mounts(command: &mut Command, snapshot: Snapshot) -> io::Result<(File, Vec<File>)> {
    // Each ro-bind-data operation consumes and closes its own source FD. The
    // kernel keeps the sources alive across exec without putting them on disk.
    let mut files = Vec::new();
    let mut argv = Vec::new();
    for (path, mount) in &snapshot.mounts {
        let path = path.as_os_str().as_bytes();
        let mut append = |args: &[&[u8]]| {
            for arg in args {
                argv.extend_from_slice(arg);
                argv.push(0);
            }
        };
        match mount {
            Mount::Guard => append(&[b"--dev-bind", path, path]),
            Mount::WriteException => append(&[b"--bind", path, path]),
            Mount::ReadOnly | Mount::DeferredReadOnly | Mount::ReadException => {
                append(&[b"--ro-bind", path, path])
            }
            Mount::EmptyDir => {
                append(&[b"--perms", b"0555", b"--tmpfs", path, b"--remount-ro", path])
            }
            Mount::NoSearchDir => {
                append(&[b"--perms", b"0000", b"--tmpfs", path, b"--remount-ro", path])
            }
            // Bubblewrap sources binds in the host mount tree. On the destination
            // side it needs to create only placeholders inside this private tmpfs.
            Mount::PrivateDir => append(&[b"--perms", b"0755", b"--tmpfs", path]),
            Mount::EmptyFile => {
                let file = memfd(c"aft-bwrap-mask")?;
                let fd = file.as_raw_fd().to_string();
                append(&[b"--perms", b"0444", b"--ro-bind-data", fd.as_bytes(), path]);
                files.push(file);
            }
        }
    }
    if let Some((source, alias)) = &snapshot.task_executable_bind {
        for arg in [
            b"--ro-bind".as_slice(),
            source.as_os_str().as_bytes(),
            alias.as_os_str().as_bytes(),
        ] {
            argv.extend_from_slice(arg);
            argv.push(0);
        }
    }
    // Remount only the tmpfs, not its writable exception submounts.
    for (path, mount) in &snapshot.mounts {
        if *mount == Mount::PrivateDir {
            argv.extend_from_slice(b"--remount-ro\0");
            argv.extend_from_slice(path.as_os_str().as_bytes());
            argv.push(0);
        }
    }
    // The inventory can outgrow execve's argument-vector limit on large homes.
    let mut mount_args = memfd(c"aft-bwrap-args")?;
    mount_args.write_all(&argv)?;
    mount_args.rewind()?;
    command
        .arg("--args")
        .arg(mount_args.as_raw_fd().to_string());
    Ok((mount_args, files))
}

fn memfd(name: &std::ffi::CStr) -> io::Result<File> {
    // The glibc wrapper was added in 2.27. Leave MFD_CLOEXEC unset so the
    // descriptor survives the immediately following bubblewrap exec.
    // SAFETY: name is a C string and zero is a valid flag bitmask.
    let fd = unsafe { libc::syscall(libc::SYS_memfd_create, name.as_ptr(), 0u32) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: memfd_create returns a new file descriptor on success.
    Ok(unsafe { File::from_raw_fd(fd as RawFd) })
}

pub(super) fn apply_inner(args: &LaunchArgs) -> Result<(), SandboxLaunchError> {
    let fd = args
        .profile_fd
        .ok_or_else(|| SandboxLaunchError::unavailable("--bwrap-inner needs --profile-fd"))?;
    let failure_fd = args
        .failure_fd
        .filter(|&failure_fd| failure_fd == handoff::INNER_FD && failure_fd != fd)
        .ok_or_else(|| {
            SandboxLaunchError::unavailable("--bwrap-inner needs its setup descriptor")
        })?;
    let InnerLaunch { inner, signals } =
        read_profile(fd).map_err(|error| SandboxLaunchError::unavailable(error.to_string()))?;
    let profile = &inner.profile;
    let applied = landlock_backend::apply_inside_bubblewrap(profile, &inner.listing_dirs).map_err(
        |error| {
            SandboxLaunchError::unavailable(format!("failed to apply Landlock ruleset: {error}"))
        },
    )?;
    verify_worker_gh_fence(profile)?;
    if profile.mode == SandboxMode::Strict {
        emit_linux_warning(profile, applied);
    } else if profile.worker_jail {
        eprintln!(
            "sandbox-launch: signal_scope={}",
            signal_scope_label(applied.signal_scope_enforced)
        );
    }
    eprintln!("{}", inner.mount_report());
    seal_failure_fd(failure_fd).map_err(SandboxLaunchError::unavailable)?;
    // A terminal interrupt after acknowledgement is a payload exit, not a
    // sandbox setup failure. Keep the ignores until setup has been reported.
    super::write_marker_fd(failure_fd, handoff::COMPLETE).map_err(|error| {
        SandboxLaunchError::unavailable(format!("cannot acknowledge bubblewrap setup: {error}"))
    })?;
    signals.restore().map_err(|error| {
        SandboxLaunchError::unavailable(format!(
            "cannot restore payload signal dispositions: {error}"
        ))
    })
}

pub(super) fn mark_inner_failure(fd: i32) -> io::Result<()> {
    super::write_marker_fd(fd, handoff::FAILED)
}
