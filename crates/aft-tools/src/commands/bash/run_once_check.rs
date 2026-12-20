//! A head's one-time run outside the sandbox ("Run once") refuses a protected
//! path written anywhere in the command, and checks the same paths again just
//! before the approved command starts, so that a link changed while the card
//! waited for the person cannot reach a protected file.
//!
//! The paths are checked with the whole argument words, before shell
//! permission questions and before saved programs are matched: a saved
//! program launches without a card, so it must not run a command that writes
//! a protected path either.

use std::collections::HashMap;
use std::path::Path;

use crate::access_policy::AccessGrant;
use crate::context::AppContext;
use crate::protocol::Response;

/// An explicitly selected PowerShell command, its working folder and the
/// project root, for PowerShell's own argument reader.
pub(super) type PowerShellLine<'a> = Option<(&'a str, &'a Path, Option<&'a Path>)>;

/// Run `scan` while collecting argument paths: the whole words, then the
/// paths written inside words. An explicitly selected PowerShell command is
/// read by its own argument reader as well.
pub(super) fn capture<T>(
    powershell: PowerShellLine<'_>,
    scan: impl FnOnce() -> T,
) -> (T, crate::bash_permissions::scan::EscapeArgumentReport) {
    crate::bash_permissions::scan::capture_escape_argument_report(|| {
        if let Some((command, cwd, project_root)) = powershell {
            crate::bash_permissions::scan::collect_powershell_escape_arguments(
                command,
                cwd,
                project_root,
            );
        }
        scan()
    })
}

/// Refuse a protected path written in `command` or in a value of the
/// per-call `env`, or a setting there or in the command that points a
/// program at a credential or trust file. `written` holds the paths found
/// inside the decoded argument words. Relative paths are resolved against
/// each folder in `cwds`. The refusals reuse the existing protected-path and
/// blocked-variable wording.
pub(super) fn check_written(
    ctx: &AppContext,
    req_id: &str,
    command: &str,
    request_env: &HashMap<String, String>,
    cwds: &[&Path],
    mut written: Vec<AccessGrant>,
) -> Result<(), Response> {
    let mut folders: Vec<&Path> = Vec::new();
    for cwd in cwds {
        if !folders.contains(cwd) {
            folders.push(cwd);
        }
    }
    for cwd in folders {
        for text in std::iter::once(command).chain(request_env.values().map(String::as_str)) {
            written.extend(crate::bash_permissions::scan::written_path_targets(
                text,
                Some(cwd),
            ));
        }
    }
    ctx.check_shell_escape_argument_targets(req_id, &written)?;
    let mut names: Vec<&String> = request_env.keys().collect();
    names.sort();
    let setting = names
        .into_iter()
        .find(|name| crate::bash_env::points_to_credential_file(name))
        .cloned()
        .or_else(|| crate::bash_permissions::scan::assigned_credential_env_name(command));
    match setting {
        Some(name) => Err(super::blocked_env_var_refusal(req_id, &name)),
        None => Ok(()),
    }
}

/// Check again, just before an approved Run once command starts, everything
/// the preflight checked before its card: the whole argument words (from
/// `scan`, the same scan the preflight ran) and the written paths.
pub(super) fn recheck_at_launch(
    ctx: &AppContext,
    req_id: &str,
    command: &str,
    request_env: &HashMap<String, String>,
    cwds: &[&Path],
    powershell: PowerShellLine<'_>,
    scan: impl FnOnce(),
) -> Result<(), Response> {
    #[cfg(feature = "test-support")]
    hooks::before_launch_recheck();
    let ((), arguments) = capture(powershell, scan);
    ctx.check_shell_escape_argument_targets(req_id, &arguments.targets)?;
    check_written(ctx, req_id, command, request_env, cwds, arguments.written)?;
    refuse_unplaced(req_id, arguments.unplaced_relative)
}

/// A relative argument the reader could place in no folder cannot be
/// checked for protected paths, so it refuses with the unavailable-escape
/// wording rather than reaching the card unchecked.
pub(super) fn refuse_unplaced(req_id: &str, unplaced_relative: bool) -> Result<(), Response> {
    if unplaced_relative {
        return Err(super::sandbox_escape_unavailable(req_id));
    }
    Ok(())
}

/// Lets a test change the filesystem between the card's check and the
/// approved launch's recheck, at the exact point the recheck starts.
#[cfg(feature = "test-support")]
pub mod hooks {
    use std::sync::Mutex;

    type Hook = Box<dyn FnOnce() + Send>;

    static BEFORE_LAUNCH_RECHECK: Mutex<Option<Hook>> = Mutex::new(None);

    /// Run `hook` once, when the next approved Run once launch starts its
    /// recheck.
    pub fn set_before_launch_recheck(hook: impl FnOnce() + Send + 'static) {
        *BEFORE_LAUNCH_RECHECK.lock().unwrap() = Some(Box::new(hook));
    }

    pub(super) fn before_launch_recheck() {
        let hook = BEFORE_LAUNCH_RECHECK.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
    }
}
