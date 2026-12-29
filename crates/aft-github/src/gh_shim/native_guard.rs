//! Native gh is an operator-only exit from the shim, never a worker fallback.

use super::*;
use std::process::Stdio;
use std::sync::OnceLock;

pub(super) mod gh_config;
#[cfg(windows)]
mod windows_child;

type ProgramDoor = fn(&[OsString]) -> Option<i32>;
static PROGRAM_DOOR: OnceLock<ProgramDoor> = OnceLock::new();

/// Install the program-door client in the managed shim process. A client returning
/// `None` leaves native delegation and its environment unchanged.
#[doc(hidden)]
pub fn install_program_door(client: ProgramDoor) {
    let _ = PROGRAM_DOOR.set(client);
}

/// Find the upstream program at task launch, leaving the managed entry in place.
#[doc(hidden)]
pub fn door_target(managed: &Path, path: &OsStr, cwd: &Path) -> Option<PathBuf> {
    let image = managed.join("gh");
    if !image.is_file() {
        return None;
    }
    let directories = std::env::split_paths(path)
        .map(|dir| cwd.join(dir))
        .filter(|dir| !aft_base::pinned_executable::is_image_shims_dir(dir));
    let path = std::env::join_paths(directories).ok()?;
    super::real_gh::resolve_real_gh_in_path(&image, &path, Some(managed))
}

pub(super) fn check_host() -> Result<(), &'static str> {
    if std::env::var_os("GH_HOST").is_some_and(|host| !host.to_str().is_some_and(bare_hostname)) {
        return Err("GitHub command refused: unset GH_HOST or set it to a bare hostname");
    }
    Ok(())
}

pub(super) fn bare_hostname(value: &str) -> bool {
    !value.is_empty()
        && value.trim_end_matches('.').split('.').all(|label| {
            !label.is_empty()
                && label.as_bytes()[0].is_ascii_alphanumeric()
                && label.as_bytes()[label.len() - 1].is_ascii_alphanumeric()
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
        && !value.ends_with("..")
}

/// True when the operator asked to run administration under their own `gh`.
pub(super) fn operator_bypass_requested() -> bool {
    std::env::var_os("GH_SHIM_BYPASS").as_deref() == Some(OsStr::new("operator"))
}

pub(super) fn refuse_bypass_bot_credentials(detectors: &Detectors) -> Option<i32> {
    find_ambient_agent_credential(detectors).map(|credential| {
        refuse(
            RefusalCode::BypassBotCredentials,
            &format!(
                "{}; operator commands must run from a shell without bot credentials",
                credential.presence()
            ),
        )
    })
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct ShellSignals {
    pub(super) sandboxed: bool,
    pub(super) worker_marked: bool,
}

impl ShellSignals {
    pub(super) fn from_process() -> Self {
        Self {
            sandboxed: native_sandbox_active(),
            worker_marked: std::env::var_os(crate::gh_shim_paths::GH_SHIM_WORKER_ENV).is_some(),
        }
    }
}

/// Whether this shell runs inside AFT's own worker jail, from kernel state only.
///
/// A generic sandbox signal is not enough. Linux `no_new_privs` and macOS
/// `sandbox_check(pid, NULL, 0)` are also set by containers, Kubernetes pods
/// with `allowPrivilegeEscalation: false`, systemd `NoNewPrivileges=`,
/// bubblewrap, CI job sandboxes and other tools' Seatbelt profiles. A standalone
/// user there had working gh passthrough and must keep it.
///
/// Only the worker jail denies a fixed canary path (see
/// `crate::worker_jail_canary`). The kernel deny survives exec, so clearing the
/// environment or unsetting the ticket cannot make a fenced worker look like a
/// head. Off workers, Standard on plain Landlock, and Windows lack this fence.
/// This gates the shim, not direct upstream execution or credential services.
pub(super) fn native_sandbox_active() -> bool {
    let jailed = crate::worker_jail_canary::inside_worker_jail();
    // Support aid: show what the canary probe saw. It never changes the
    // decision, so a worker setting or clearing it gains nothing.
    if std::env::var_os(CANARY_DIAGNOSTICS_ENV).is_some() {
        eprintln!(
            "gh-shim: worker-jail canary jailed={jailed}: {}",
            crate::worker_jail_canary::diagnostics()
        );
    }
    jailed
}

/// Whether this is a worker's shell, by any of the marks that one can have. A
/// worker reads through the daemon's broker and never uses the person's `gh`.
pub(super) fn of_a_worker(relay: &RelayContext) -> bool {
    let signals = ShellSignals::from_process();
    relay.worker_broker.is_some()
        || signals.sandboxed
        || signals.worker_marked
        || crate::environment::non_empty_var(crate::gh_shim_speech::start_view::WORKER_POLICY_ENV)
            .as_deref()
            == Some("1")
}

/// Set to any value to print the canary probe's raw results on stderr.
pub(super) const CANARY_DIAGNOSTICS_ENV: &str = "AFT_GH_SHIM_CANARY_DIAGNOSTICS";
pub(super) const WORKER_MARKED_REFUSAL: &str =
    "operator gh is not available to worker-marked shells; use governed reads or bot speech";

pub(super) fn permission_with(
    relay: &RelayContext,
    signals: ShellSignals,
    lookup: impl FnOnce(&RelayContext) -> Result<Option<bool>, String>,
) -> Result<(), String> {
    // Denied access to the worker-jail canary proves confinement even without
    // a ticket. Reject it regardless of the daemon's session lookup result.
    if signals.sandboxed {
        if relay
            .ticket
            .as_deref()
            .is_none_or(|ticket| ticket.is_empty())
        {
            // A worker shell gets the read broker, never a ticket, so a
            // command that is not a repository read always lands here.
            return Err(
                "in a worker shell, gh runs only reads of a repository; this command is not one"
                    .into(),
            );
        }
        return Err(
            "operator gh is not available inside the worker jail; use governed reads or bot speech"
                .into(),
        );
    }
    // AFT also marks worker shells on platforms without an enforced canary
    // fence. Keep those shells off operator gh even when scope lookup is down.
    if signals.worker_marked {
        return Err(WORKER_MARKED_REFUSAL.into());
    }
    if relay
        .ticket
        .as_deref()
        .is_some_and(|ticket| !ticket.is_empty())
    {
        if matches!(lookup(relay), Ok(Some(true))) {
            return Err(
                "operator gh is not available to worker sessions; use governed reads or bot speech"
                    .into(),
            );
        }
    }
    // The main agent can have a ticket without an authenticated session scope
    // when prefrontal-core is offline. In an unconfined, unmarked shell, a failed
    // or empty lookup does not establish worker status.
    Ok(())
}

pub(super) fn permission_from_process() -> Result<(), String> {
    permission_with(
        &RelayContext::from_process(),
        ShellSignals::from_process(),
        relay_client::worker_session,
    )
}

pub(super) fn dispatch_with(
    args: &[OsString],
    relay: &RelayContext,
    signals: ShellSignals,
    lookup: impl FnOnce(&RelayContext) -> Result<Option<bool>, String>,
    native: impl FnOnce(&[OsString]) -> i32,
) -> i32 {
    match permission_with(relay, signals, lookup) {
        Ok(()) => native(args),
        Err(text) => refuse(RefusalCode::WorkerNativeGh, &text),
    }
}

pub(super) fn delegate(
    guard: Option<&manifest_guard::ManifestGuard<'_>>,
    args: &[OsString],
    relay: &relay_client::CommandRelay,
) -> i32 {
    if guard.is_none() && automatic::active() && !automatic::worker_marked() {
        // Without the shim nothing would check this command either. Asking the
        // daemon about its session could hold it up for no reason.
        return match resolve_real_gh(&executing_image()) {
            Some(real_gh) => execute_gh(real_gh, args, false),
            None => automatic::gh_not_found(),
        };
    }
    dispatch_with(
        args,
        &relay.relay,
        ShellSignals::from_process(),
        |_| relay.worker_session(),
        |args| delegate_allowed(guard, args),
    )
}

fn delegate_allowed(guard: Option<&manifest_guard::ManifestGuard<'_>>, args: &[OsString]) -> i32 {
    let Some(real_gh) = resolve_real_gh(&executing_image()) else {
        return refuse(
            RefusalCode::NoRealGh,
            "PATH contains no upstream gh after skipping the executing shim image",
        );
    };
    let execute = |args: &[OsString]| {
        execute_gh(
            real_gh,
            args,
            guard.is_some() && operator_bypass_requested(),
        )
    };
    // The ticket lookup can wait on the daemon while policy changes.
    // Look at the owners again just before execution.
    match guard {
        Some(guard) => guard.delegate(args, execute),
        None => execute(args),
    }
}

fn execute_gh(real_gh: PathBuf, args: &[OsString], isolate_config: bool) -> i32 {
    let quiet = environment_admin::targets_secret(args);
    // The operator bypass needs an alias-free config, and secret input must
    // keep the existing stream suppression. Neither uses the generic door.
    if !isolate_config && !quiet {
        if let Some(status) = PROGRAM_DOOR
            .get()
            .filter(|_| !is_local_program_door_call(args))
            .and_then(|client| client(args))
        {
            return status;
        }
    }
    let mut command = Command::new(real_gh);
    command.args(args);
    if quiet {
        // stdin goes straight to gh. An upstream diagnostic or debug dump
        // could include the input, so suppress both output streams.
        command
            .env_remove("GH_DEBUG")
            .env_remove("DEBUG")
            .env("GH_PROMPT_DISABLED", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
    }
    let status = if isolate_config {
        let Ok(snapshot) = gh_config::Snapshot::new() else {
            return refuse(
                RefusalCode::Unclassified,
                "operator bypass refused: the shim could not prepare an alias-free gh configuration",
            );
        };
        snapshot.configure(&mut command);
        wait_with_snapshot(&mut command, &snapshot)
    } else if quiet {
        use crate::process_spawn::CommandExt as _;
        command.status_locked()
    } else {
        return exec_real_gh(command);
    };
    if !quiet {
        return render_exit_status(status);
    }
    match status {
        Ok(status) if status.success() => 0,
        Ok(status) => {
            eprintln!("gh-shim: upstream gh failed to set the environment secret; its output was suppressed to protect the secret value");
            exit_code(status)
        }
        Err(_) => refuse(
            RefusalCode::NoRealGh,
            "unable to start upstream gh for environment secret set",
        ),
    }
}

fn is_local_program_door_call(args: &[OsString]) -> bool {
    (local_text::is_exact(args) || unbound_safe::help_requested(args))
        && !automatic::may_be_an_alias(args)
}

#[cfg(test)]
mod door_tests {
    use super::*;
    use crate::gh_shim::v22_tests::EnvGuard;

    #[test]
    fn gh_door_keeps_builtin_help_inside_but_not_alias_or_extension() {
        let _lock = aft_base::test_env::process_env_lock();
        let config = tempfile::tempdir().unwrap();
        let _env = EnvGuard::set("GH_CONFIG_DIR", config.path().to_str());
        let local = |args: &[&str]| {
            let args = args.iter().map(OsString::from).collect::<Vec<_>>();
            is_local_program_door_call(&args)
        };
        assert!(local(&["pr", "--help"]));
        assert!(local(&["--help", "pr"]));
        assert!(local(&["help", "pr"]));
        assert!(!local(&["extension", "exec", "help", "--help"]));
        assert!(!local(&["unknown-extension", "--help"]));
        fs::write(
            config.path().join("config.yml"),
            "aliases:\n  'help pr': '!true'\n",
        )
        .unwrap();
        assert!(!local(&["help", "pr"]));
    }
}

fn wait_with_snapshot(
    command: &mut Command,
    snapshot: &gh_config::Snapshot,
) -> std::io::Result<std::process::ExitStatus> {
    // Keep gh in the foreground process group with the same stdio and TTY.
    // Waiting instead of exec lets the shim remove the snapshot after gh exits.
    #[cfg(windows)]
    windows_child::leave_ctrl_c_to_the_child();
    let mut child = snapshot.spawn(command)?;
    #[cfg(windows)]
    let _tie = windows_child::end_with_this_process(&child);
    loop {
        snapshot.forward_signals(&child, false);
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(10)),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
        }
    }
}

fn exit_code(status: std::process::ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status
            .code()
            .or_else(|| status.signal().map(|signal| 128 + signal))
            .unwrap_or(1)
    }
    #[cfg(not(unix))]
    status.code().unwrap_or(1)
}

#[cfg(unix)]
fn exec_real_gh(mut command: Command) -> i32 {
    use std::os::unix::process::CommandExt;
    let error = command.exec();
    // `exec` returns only on failure; a candidate can disappear after the PATH scan.
    refuse(
        RefusalCode::NoRealGh,
        &format!("unable to exec upstream gh: {error}"),
    )
}

/// Windows can't replace a running program with another, so the shim stays and
/// passes the exit code on.
#[cfg(windows)]
fn exec_real_gh(mut command: Command) -> i32 {
    render_exit_status(windows_child::status(&mut command))
}

#[cfg(not(any(unix, windows)))]
fn exec_real_gh(mut command: Command) -> i32 {
    use crate::process_spawn::CommandExt as _;
    render_exit_status(command.status_locked())
}

fn render_exit_status(status: std::io::Result<std::process::ExitStatus>) -> i32 {
    match status {
        Ok(status) => exit_code(status),
        Err(error) => refuse(
            RefusalCode::NoRealGh,
            &format!("unable to exec upstream gh: {error}"),
        ),
    }
}
