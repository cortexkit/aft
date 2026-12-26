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
use crate::bash_permissions::scan::EscapeArgumentReport;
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
) -> (T, EscapeArgumentReport) {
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
/// per-call `env`. `arguments` holds what the scan found: the paths inside the
/// decoded words, and the text whose working folder it can't know. Other
/// relative paths are resolved against each folder in `cwds`. The refusals
/// reuse the existing protected-path wording.
///
/// A setting in `env` that can choose what runs is refused by its name, because
/// the card doesn't show `env`. Written in the command, the person sees it.
///
/// Returns every path found in the text.
pub(super) fn check_written(
    ctx: &AppContext,
    req_id: &str,
    command: &str,
    request_env: &HashMap<String, String>,
    cwds: &[&Path],
    mut arguments: EscapeArgumentReport,
) -> Result<Vec<AccessGrant>, Response> {
    let mut folders: Vec<&Path> = Vec::new();
    for cwd in cwds {
        if !folders.contains(cwd) {
            folders.push(cwd);
        }
    }
    for cwd in folders {
        for text in std::iter::once(command).chain(request_env.values().map(String::as_str)) {
            arguments
                .written
                .extend(crate::bash_permissions::scan::written_path_targets(
                    text,
                    Some(cwd),
                ));
        }
    }
    ctx.check_shell_escape_argument_targets(req_id, &arguments.written)?;
    let written = std::mem::take(&mut arguments.written);
    check_unplaced(ctx, req_id, command, request_env, arguments)?;
    let mut names: Vec<&String> = request_env.keys().collect();
    names.sort();
    match names
        .into_iter()
        .find(|name| crate::bash_env::can_choose_programs(name))
    {
        Some(name) => Err(hidden_setting_refusal(req_id, name)),
        None => Ok(written),
    }
}

/// Refuse a relative path that names a protected place from some folder, in
/// the text whose folder the scan can't know. Every other such path goes to
/// the card, where the person sees the command as written.
fn check_unplaced(
    ctx: &AppContext,
    req_id: &str,
    command: &str,
    request_env: &HashMap<String, String>,
    arguments: EscapeArgumentReport,
) -> Result<(), Response> {
    let mut texts = arguments.unplaced_text;
    if texts.is_empty() {
        if !arguments.unplaced_relative {
            return Ok(());
        }
        // The scan stopped before it could tell the parts apart.
        texts.push(command.to_owned());
    }
    texts.extend(request_env.values().cloned());
    let written = texts
        .iter()
        .flat_map(|text| crate::bash_permissions::scan::relative_written_paths(text))
        .collect();
    ctx.check_shell_escape_unplaced_paths(req_id, &written)
}

fn hidden_setting_refusal(req_id: &str, name: &str) -> Response {
    Response::error(
        req_id,
        "blocked_env_var",
        format!(
            "bash env contains blocked variable: {name}. Write {name}=... in front of the command \
             instead, so that the person sees it on the card."
        ),
    )
}

/// Whether only the person may let this command start. Saved programs start
/// without a card, so they never cover a relative path in a folder the scan
/// can't know, or a setting that points a program at another login,
/// certificate or options file.
#[cfg(unix)]
pub(super) fn needs_card(
    command: &str,
    request_env: &HashMap<String, String>,
    unplaced_relative: bool,
) -> bool {
    unplaced_relative
        || request_env
            .keys()
            .any(|name| crate::bash_env::points_to_credential_file(name))
        || crate::bash_permissions::scan::assigned_credential_env_name(command).is_some()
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
    check_written(ctx, req_id, command, request_env, cwds, arguments).map(drop)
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
