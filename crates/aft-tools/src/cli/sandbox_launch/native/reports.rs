//! AFT's Linux launcher lines, built from the shared launcher's report
//! events. They go to AFT's log, or next to the refusal when a launch is
//! refused. AFT reads the backend from them, and its worker-jail tests the
//! rest, so their wording and order are fixed.

use aft::config::SandboxMode;
use aft::sandbox_profile::SandboxProfile;
use aft::sandbox_spawn::native_profile::level_of;
use cortexkit_sandbox::{FailureReason, SandboxProfile as NativeProfile, SignalScope};
use std::path::{Path, PathBuf};

const SESSION_DBUS_KEYRING: &str = "session_dbus_keyring";
/// The shared launcher's name for the rule that keeps a command from asking a
/// session service to start a program.
const APP_LAUNCH: &str = "app_launch";
/// How far the launcher's list of local sockets holds. Where the computer lets no
/// process look at another one, a command makes no local socket at all, so also a
/// worker's GitHub reads get no answer.
pub(super) fn local_sockets_line(served: bool) -> String {
    if served {
        "sandbox-launch: local_sockets=served".to_string()
    } else {
        "sandbox-launch: local_sockets=closed (kernel.yama.ptrace_scope lets no process look at another one, so a command reaches no local socket, not even AFT's)".to_string()
    }
}

/// The command reaches every local socket, because this computer refuses `call` to the
/// launcher, which needs it to make the command's connections.
pub(super) fn no_local_sockets_line(call: &str) -> String {
    format!("sandbox-launch: local_sockets=unavailable reason={call}")
}

/// Whether the command can ask the session's bus to start a program. The shared
/// launcher closes the bus with its list of local sockets, and names this entry
/// where it stays open.
fn session_bus_open(unenforced: &[String]) -> bool {
    unenforced.iter().any(|entry| entry == APP_LAUNCH)
}

const SESSION_DBUS_KEYRING_REASON: &str =
    " session_dbus_keyring_reason=Landlock_does_not_mediate_AF_UNIX_connect";
/// The shared report's summary entries that AFT words differently or not at
/// all on the direct broad-write line.
const SHARED_SUMMARY_ENTRIES: [&str; 3] = [
    "unix_socket_connect",
    "loopback_tcp_connect_deny",
    "proc_same_uid_exposure",
];

fn paths_overlap(left: &Path, right: &Path) -> bool {
    left == right || left.starts_with(right) || right.starts_with(left)
}

fn gh_fence_entry(mode: SandboxMode) -> String {
    format!("operator gh fence: unenforced ({mode} profile)")
}

pub(super) fn signal_line(scope: SignalScope) -> String {
    // Landlock scopes kill(pid, 0) too and has no per-signal exception, so a
    // worker's existence probe of a process outside its own command fails
    // with EPERM on Linux. docs/config.md states this limit; real signals
    // stay confined.
    format!(
        "sandbox-launch: signal_scope={}",
        super::super::signal_scope_label(scope == SignalScope::SameCommand)
    )
}

/// The line printed before direct Landlock replaces an unavailable
/// bubblewrap: the cause and the mount-only rules that are not enforced.
pub(super) fn fallback_line(
    mode: SandboxMode,
    cause: FailureReason,
    dropped: &[String],
    no_search_dirs: &[PathBuf],
) -> String {
    let cause = match cause {
        FailureReason::BubblewrapMissing => "bwrap_missing",
        FailureReason::BubblewrapTooOld => "bwrap_too_old",
        FailureReason::UserNamespacesBlocked => "bwrap_user_namespace_unavailable",
        other => other.code(),
    };
    // The worker canary's own assertion and no-search mounts were never part
    // of this report; the direct Landlock line names the unenforced fence.
    let hidden = no_search_dirs
        .iter()
        .map(|dir| format!("mask:{}", dir.display()))
        .collect::<Vec<_>>();
    let mut entries = vec![cause.to_string()];
    for entry in dropped {
        if entry.starts_with("denied_when_mounts_apply:") || hidden.contains(entry) {
            continue;
        }
        entries.push(if entry == "loopback_tcp_connect_deny" {
            "sccache_server_unblockable_on_landlock".to_string()
        } else {
            entry.clone()
        });
    }
    entries.sort_unstable();
    entries.dedup();
    format!(
        "sandbox-launch: profile={mode} unenforced=[{}] (bubblewrap unavailable; using direct Landlock)",
        entries.join(",")
    )
}

/// The direct Landlock line, without bubblewrap. `profile` is the effective
/// profile that was applied, after any fallback transform.
pub(super) fn direct_landlock_line(
    mode: SandboxMode,
    gh_fence_unenforced: bool,
    profile: &NativeProfile,
    unenforced: &[String],
) -> String {
    // Landlock's filesystem rights do not mediate AF_UNIX connect. Removing
    // the address from the environment does not hide predictable session-bus
    // paths.
    let bus_open = profile.scope_signals && session_bus_open(unenforced);
    if mode == SandboxMode::Strict {
        return strict_line(profile, bus_open, unenforced);
    }
    let mut denies = Vec::new();
    if bus_open {
        denies.push(SESSION_DBUS_KEYRING.to_string());
    }
    for entry in unenforced {
        if SHARED_SUMMARY_ENTRIES.contains(&entry.as_str()) {
            continue;
        }
        match entry.strip_prefix("prefix:") {
            Some(prefix) => {
                denies.push(format!("read:{prefix}"));
                denies.push(format!("write:{prefix}"));
            }
            None => denies.push(entry.clone()),
        }
    }
    // The direct Landlock policy does not install the gh-shim canary, so the
    // shim cannot recognize this worker shell.
    if gh_fence_unenforced {
        denies.push(gh_fence_entry(mode));
    }
    format!(
        "sandbox-launch: profile={mode} backend=landlock unenforced=[{}]{}",
        denies.join(","),
        session_bus_reason(bus_open)
    )
}

/// Inside bubblewrap only Strict prints a Landlock line; the broad levels
/// rely on the mounts and report them in the mount line.
pub(super) fn inner_landlock_line(
    profile: &NativeProfile,
    unenforced: &[String],
) -> Option<String> {
    // The mounts hide the session bus here, and the mount line names any part
    // of that rule that is not enforced.
    (level_of(profile) == SandboxMode::Strict).then(|| strict_line(profile, false, unenforced))
}

fn exposes_same_uid(unenforced: &[String]) -> bool {
    unenforced
        .iter()
        .any(|entry| entry == "proc_same_uid_exposure")
}

fn session_bus_reason(open: bool) -> &'static str {
    if open {
        SESSION_DBUS_KEYRING_REASON
    } else {
        ""
    }
}

fn strict_line(profile: &NativeProfile, session_bus_reachable: bool, shared: &[String]) -> String {
    let write_roots = profile.write_allow_roots();
    let nested_overlaps = |deny: &PathBuf| write_roots.iter().any(|root| paths_overlap(deny, root));
    let named_nested = |names: &[&str]| {
        profile.write_deny_nested.iter().any(|deny| {
            deny.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| names.contains(&name))
                && nested_overlaps(deny)
        })
    };
    let mut unenforced = Vec::new();
    if session_bus_reachable {
        unenforced.push(SESSION_DBUS_KEYRING);
    }
    if session_bus_open(shared) {
        unenforced.push(APP_LAUNCH);
    }
    if !profile.deny_prefixes.is_empty() {
        unenforced.push("credential_filename_prefix_future_entries_unenforced_on_landlock");
    }
    if profile.write_deny_nested.iter().any(nested_overlaps) {
        unenforced.push("nested_write_deny");
    }
    let nested_paths = profile
        .write_deny_nested
        .iter()
        .filter(|deny| nested_overlaps(deny))
        .map(|path| format!("write:{}", path.display()))
        .collect::<Vec<_>>();
    if profile.read_deny.iter().any(|deny| {
        profile
            .read_allow
            .iter()
            .any(|grant| paths_overlap(deny, grant))
    }) {
        unenforced.push("read_deny");
    }
    if !profile.socket_deny.is_empty() {
        unenforced.push("socket_deny");
    }
    if !profile.loopback_tcp_connect_deny.is_empty() {
        // Handling TCP connect in Landlock would deny every unlisted port;
        // leave networking alone rather than break builds and local test servers.
        unenforced.push("sccache_server_unblockable_on_landlock");
    }
    if named_nested(&["config", "config.worktree"]) {
        // Git metadata must be writable for index updates, but Landlock's
        // additive grants cannot subtract repository configuration.
        unenforced.push("worktree_git_config_mutable_on_landlock");
    }
    if named_nested(&["commondir", "gitdir"]) {
        unenforced.push("worktree_git_binding_mutable_on_landlock");
    }
    let mut line = format!(
        "sandbox-launch: unenforced=[{}] nested_write_deny_paths=[{}]",
        unenforced.join(","),
        nested_paths.join(",")
    );
    // The shared launcher refuses a partially enforced mandatory ruleset, so
    // a successful launch never appends the Landlock ABI numbers.
    if exposes_same_uid(shared) {
        line.push_str(
            " proc_same_uid_exposure=[environ,maps,mem] yama_ptrace_scope=zero_or_unknown",
        );
    }
    line.push_str(session_bus_reason(session_bus_reachable));
    line
}

/// The mount line of the launcher re-entered inside bubblewrap.
pub(super) fn mount_line(profile: &NativeProfile, unenforced: &[String]) -> String {
    let level = level_of(profile);
    let worker = profile.scope_signals;
    // The mounts hide the session bus. The shared launcher's `app_launch`
    // entries name any part of that rule that is not enforced.
    let mut entries = unenforced.to_vec();
    if inner_gh_fence_unenforced(level, worker) {
        entries.push(gh_fence_entry(level));
    }
    entries.sort_unstable();
    entries.dedup();
    let backend = if level == SandboxMode::Strict {
        "bwrap+landlock"
    } else {
        "bwrap"
    };
    format!(
        "sandbox-launch: profile={level} backend={backend} unenforced=[{}]",
        entries.join(",")
    )
}

/// Whether the re-entered launcher reports the operator gh fence unenforced.
/// It sees only the shared profile: a Credentials worker has no canary (AFT's
/// spawn policy always marks its fence unenforced), while Standard workers get
/// the launcher-prepared canary and Strict workers carry theirs.
fn inner_gh_fence_unenforced(level: SandboxMode, worker: bool) -> bool {
    worker && level == SandboxMode::Credentials
}

/// Refuse a bubblewrap launch whose gh fence state the re-entered launcher
/// would report wrongly. AFT's spawn policy never builds such a profile.
pub(super) fn check_gh_fence_carries(profile: &SandboxProfile) -> Result<(), String> {
    use aft::sandbox_profile::WorkerGhFence;
    let worker = profile.worker_jail;
    // The launcher prepares the canary for a Standard worker before the
    // re-entered launcher reports, so its fence is no longer unenforced.
    let prepared = profile.mode == SandboxMode::Standard && worker;
    let unenforced = profile.worker_gh_fence == Some(WorkerGhFence::Unenforced) && !prepared;
    if unenforced != inner_gh_fence_unenforced(profile.mode, worker) {
        return Err(format!(
            "the {} profile's worker gh fence state cannot be reported inside bubblewrap",
            profile.mode
        ));
    }
    Ok(())
}

/// AFT's own rules for the worker GitHub read broker endpoint, checked with
/// AFT's wording before the shared launcher restores the socket.
pub(super) fn check_worker_read_broker_socket(profile: &SandboxProfile) -> Result<(), String> {
    let Some(socket) = profile
        .linux_mounts
        .as_ref()
        .and_then(|mounts| mounts.worker_read_broker_socket.as_ref())
    else {
        return Ok(());
    };
    let invalid = || {
        format!(
            "invalid worker GitHub read broker socket: {}",
            socket.display()
        )
    };
    let temp = &profile.temp_dir;
    let name = temp
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| aft_base::task_temp_reads::task_name(name))
        .ok_or_else(invalid)?;
    if !profile.worker_jail
        || profile.mode != SandboxMode::Strict
        || !socket.is_absolute()
        || *socket != temp.with_file_name(format!("{name}.gh-read.sock"))
    {
        return Err(invalid());
    }
    Ok(())
}
