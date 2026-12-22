//! Recognizes a command that failed because the sandbox keeps it from asking
//! the operating system to start a program.
//!
//! macOS and Linux don't tell the sandbox's owner about a refused request, so
//! the only evidence is what the command printed. Each pattern below was
//! recorded from a command that the sandbox refused. A line counts only if it
//! is the whole message at the start of a line, and only together with a
//! nonzero exit. On Linux the refused request looks like a missing session bus,
//! so AFT also checks that this computer has one.

use super::buffer::BgBuffer;
use super::persistence::PersistedTask;

/// The line that AFT adds to the result of a command that failed this way.
pub const NOTICE: &str = "AFT's sandbox blocks opening apps, files and links from this shell. If you need it, run the command again with escape_sandbox.";

/// How much of the captured output is searched, half at each end.
const SEARCHED_BYTES: usize = 1024 * 1024;

/// Add [`NOTICE`] below a command's output and above its list trailer.
pub fn append_notice(output: &mut String, trailer: Option<&str>) {
    crate::local_secret::refusal::append_ending_line(output, NOTICE, trailer);
}

/// Record the outcome on a task that has just ended.
pub(super) fn record(metadata: &mut PersistedTask, buffer: &BgBuffer) {
    metadata.app_launch_blocked =
        metadata.exit_code.is_some_and(|code| code != 0) && blocked(metadata, buffer);
}

/// Whether the output of a command that exited with an error shows that the
/// sandbox refused to open something. The caller checks the exit code.
pub(super) fn blocked(metadata: &PersistedTask, buffer: &BgBuffer) -> bool {
    if !metadata.sandbox_native
        || metadata.remote.is_some()
        || !cfg!(any(target_os = "macos", target_os = "linux"))
    {
        return false;
    }
    let output = buffer
        .read_combined_head_tail(SEARCHED_BYTES, SEARCHED_BYTES / 2, SEARCHED_BYTES / 2)
        .text;
    if cfg!(target_os = "macos") {
        shown_on_macos(&output)
    } else {
        shown_on_linux(&output, SessionBus::on_this_computer)
    }
}

/// The output's lines as a terminal shows them.
fn lines(output: &str) -> Vec<String> {
    crate::compress::generic::strip_ansi(output)
        .lines()
        .map(|line| line.trim_end().to_owned())
        .collect()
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
    fn on_this_computer() -> Self {
        let mut bus = Self::default();
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileTypeExt as _;
            let is_socket = |path: &std::path::Path| {
                std::fs::metadata(path).is_ok_and(|metadata| metadata.file_type().is_socket())
            };
            let login = crate::sandbox_profile::LoginSession::from_env();
            // SAFETY: geteuid has no preconditions and cannot fail.
            let own = format!("/run/user/{}", unsafe { libc::geteuid() });
            let mut candidates = vec![std::path::Path::new(&own).join("bus")];
            candidates.extend(
                login
                    .runtime_dir
                    .map(|dir| std::path::Path::new(&dir).join("bus")),
            );
            candidates.extend(
                login
                    .bus_address
                    .iter()
                    .flat_map(|list| list.split(';'))
                    .filter_map(|address| address.strip_prefix("unix:path="))
                    .filter_map(|rest| rest.split(',').next())
                    .map(std::path::PathBuf::from),
            );
            candidates.retain(|path| is_socket(path));
            bus.session = candidates;
            bus.system = is_socket(std::path::Path::new("/run/dbus/system_bus_socket"));
        }
        bus
    }
}

/// The sandbox hides the sockets of the session services with bubblewrap, so a
/// connection fails as if there were no socket. Only an abstract socket is
/// refused by name, with "Operation not permitted".
fn shown_on_linux(output: &str, bus: impl FnOnce() -> SessionBus) -> bool {
    const MISSING: &str = "No such file or directory";
    const REFUSED: &str = "Operation not permitted";
    let lines = lines(output);
    // Without bubblewrap the sandbox can't hide the sockets, and the launcher
    // says so. Any failure then has another cause.
    if !lines
        .iter()
        .any(|line| line.starts_with("sandbox-launch: profile=") && line.contains(" backend=bwrap"))
    {
        return false;
    }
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
fn shown_on_macos(output: &str) -> bool {
    lines(output).iter().any(|line| {
        // open, up to macOS 26
        if let Some(rest) = line.strip_prefix("_LSOpenURLsWithCompletionHandler() failed ") {
            return rest
                .split_once("with error -54")
                .is_some_and(|(_, end)| end.starts_with(['.', ' ']));
        }
        // open, from macOS 27
        if let Some(rest) = line.strip_prefix("The application ") {
            return rest.contains(
                "cannot be opened for an unexpected reason, error=Error Domain=NSOSStatusErrorDomain Code=-54 ",
            );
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
pub(super) const SAMPLE: &str = "sandbox-launch: profile=standard backend=bwrap unenforced=[]\nError connecting: Could not connect: Operation not permitted\n";

#[cfg(all(test, target_os = "macos"))]
pub(super) const SAMPLE: &str = "_LSOpenURLsWithCompletionHandler() failed with error -54.\n";

#[cfg(test)]
#[path = "app_launch_block_tests.rs"]
mod tests;
