//! Recognizes a command that failed because the sandbox keeps it from asking
//! the operating system to start a program.
//!
//! Each pattern below was recorded from a command that the sandbox refused. On
//! Linux the refused request looks like a missing session bus, so AFT also
//! checks that this computer has one.

use super::persistence::PersistedTask;

/// The line that AFT adds to the result of a command that failed this way.
pub const NOTICE: &str = "AFT's sandbox blocks opening apps, files and links from this shell.";

pub(super) fn notice(advice: super::closed_login::EscapeAdvice) -> String {
    advice.explain(
        NOTICE.to_owned(),
        "If you need it, run the command again with escape_sandbox.",
    )
}

/// Whether the command's sandbox keeps it from opening things. `mounts` says
/// whether bubblewrap ran, if AFT knows.
pub(super) fn applies(metadata: &PersistedTask, mounts: Option<bool>) -> bool {
    // Without bubblewrap the sandbox can't hide the sockets on Linux, so any
    // failure has another cause. If AFT doesn't know, the message decides:
    // the socket it calls missing must exist on this computer.
    metadata.app_launch_denied
        && (cfg!(target_os = "macos") || (cfg!(target_os = "linux") && mounts != Some(false)))
}

/// Whether the output's lines show that the sandbox refused to open something.
pub(super) fn shown(lines: &[String]) -> bool {
    if cfg!(target_os = "macos") {
        shown_on_macos(lines)
    } else {
        shown_on_linux(lines, SessionBus::on_this_computer)
    }
}

/// The buses outside the sandbox that a refused command could have used.
#[derive(Clone, Debug, Default)]
struct SessionBus {
    /// Sockets of the user's session services, which the sandbox hides.
    session: Vec<std::path::PathBuf>,
    /// The system bus, which stays reachable.
    system: bool,
}

impl SessionBus {
    #[cfg(not(unix))]
    fn on_this_computer() -> Self {
        Self::default()
    }

    #[cfg(unix)]
    fn on_this_computer() -> Self {
        use std::os::unix::fs::FileTypeExt as _;
        use std::path::{Path, PathBuf};
        let is_socket = |path: &Path| {
            std::fs::metadata(path).is_ok_and(|metadata| metadata.file_type().is_socket())
        };
        let login = crate::sandbox_profile::LoginSession::from_env();
        // SAFETY: geteuid has no preconditions and cannot fail.
        let own = PathBuf::from(format!("/run/user/{}", unsafe { libc::geteuid() }));
        let named = login
            .bus_address
            .iter()
            .flat_map(|list| list.split(';'))
            .filter_map(|address| address.strip_prefix("unix:path=")?.split(',').next())
            .map(PathBuf::from);
        let session = [Some(own), login.runtime_dir.map(PathBuf::from)]
            .into_iter()
            .flatten()
            .map(|dir| dir.join("bus"))
            .chain(named)
            .filter(|path| is_socket(path))
            .collect();
        Self {
            session,
            system: is_socket(Path::new("/run/dbus/system_bus_socket")),
        }
    }
}

/// The sandbox hides the sockets of the session services with bubblewrap, so a
/// connection fails as if there were no socket. Only an abstract socket is
/// refused by name, with "Operation not permitted".
fn shown_on_linux(lines: &[String], bus: impl FnOnce() -> SessionBus) -> bool {
    const MISSING: &str = "No such file or directory";
    const REFUSED: &str = "Operation not permitted";
    let bus = std::cell::LazyCell::new(bus);
    lines.iter().any(|line| {
        // gdbus
        if let Some(cause) = line.strip_prefix("Error connecting: Could not connect: ") {
            return cause == REFUSED || (cause == MISSING && !bus.session.is_empty());
        }
        // systemctl --user, systemd-run --user and busctl --user
        if let Some(cause) =
            line.strip_prefix("Failed to connect to user scope bus via local transport: ")
        {
            return cause == MISSING && !bus.session.is_empty();
        }
        // The same tools before systemd 257, which don't name the bus. If the
        // system bus is there, only the hidden one can be missing.
        if let Some(cause) = line.strip_prefix("Failed to connect to bus: ") {
            return cause == MISSING && bus.system && !bus.session.is_empty();
        }
        // dbus-send, which names the socket
        if let Some((socket, cause)) = line
            .strip_prefix(
                "Failed to open connection to \"session\" message bus: Failed to connect to socket ",
            )
            .and_then(|rest| rest.rsplit_once(": "))
        {
            return cause == REFUSED
                || (cause == MISSING
                    && bus
                        .session
                        .iter()
                        .any(|hidden| hidden == std::path::Path::new(socket)));
        }
        false
    })
}

/// macOS answers a refused request to open something with error -54, and a
/// refused Apple event with error -600, "the application isn't running". The
/// second is safe to match because no sandboxed shell can send such an event,
/// whether the application runs or not. `osascript` prints both messages in the
/// person's language, so only the numbers count there.
fn shown_on_macos(lines: &[String]) -> bool {
    lines.iter().any(|line| {
        // open
        if let Some(rest) = line.strip_prefix("_LSOpenURLsWithCompletionHandler() failed ") {
            return rest
                .split_once("with error -54")
                .is_some_and(|(_, end)| end.starts_with(['.', ' ']));
        }
        // osascript, which puts the script's name and position in front
        line.split_once("execution error: ")
            .is_some_and(|(position, message)| {
                (position.is_empty() || ends_with_position(position))
                    && (message.ends_with(" (-54)") || message.ends_with(" (-600)"))
            })
    })
}

/// Whether text ends with `<start>:<end>: `, a place in an AppleScript.
fn ends_with_position(text: &str) -> bool {
    let number = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    let mut parts = text.strip_suffix(": ").unwrap_or_default().rsplit(':');
    parts.next().is_some_and(number) && parts.next().is_some_and(number)
}

/// What a refused command printed, for tests that need one example.
#[cfg(all(test, target_os = "linux"))]
pub(super) const SAMPLE: &str = "Error connecting: Could not connect: Operation not permitted\n";

#[cfg(all(test, target_os = "macos"))]
pub(super) const SAMPLE: &str = "_LSOpenURLsWithCompletionHandler() failed with error -54.\n";

#[cfg(test)]
#[path = "app_launch_block_tests.rs"]
mod tests;
