//! Tells the shared launcher where the daemon's login session keeps its bus.
//!
//! The shared launcher reads `XDG_RUNTIME_DIR` and `DBUS_SESSION_BUS_ADDRESS`
//! from its own environment to plan the mounts that hide the session services.
//! AFT starts it with the command's environment, which has neither value of the
//! daemon. So set the daemon's values while the mounts are planned, and put the
//! command's own values back before the command starts.

use aft::sandbox_profile::{LoginSession, SandboxProfile};
use std::ffi::{OsStr, OsString};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

const RUNTIME_DIR: &str = "XDG_RUNTIME_DIR";
const BUS_ADDRESS: &str = "DBUS_SESSION_BUS_ADDRESS";
/// Set while the planned values are in place. The launcher re-entered inside
/// bubblewrap inherits it and knows that it must restore the command's values.
const PLANNED: &str = "AFT_SANDBOX_SESSION_PLANNED";
/// The command's own values, for the names above in the same order.
const SAVED: [(&str, &str); 2] = [
    (RUNTIME_DIR, "AFT_SANDBOX_TARGET_XDG_RUNTIME_DIR"),
    (BUS_ADDRESS, "AFT_SANDBOX_TARGET_DBUS_SESSION_BUS_ADDRESS"),
];

/// Replace the two variables with the values the mounts must cover. The
/// launcher has no other thread that could read the environment meanwhile.
pub(super) fn set_for_planning(profile: &SandboxProfile) {
    std::env::remove_var(PLANNED);
    for (_, saved) in SAVED {
        std::env::remove_var(saved);
    }
    let Some(mounts) = &profile.linux_mounts else {
        return;
    };
    let session = mounts.login_session.clone().unwrap_or_default();
    let own_address = std::env::var_os(BUS_ADDRESS);
    let (runtime_dir, bus_address) = planned_values(&session, own_address.as_deref(), |dir| {
        replaceable(dir, profile)
    });
    for ((name, saved), planned) in SAVED.into_iter().zip([runtime_dir, bus_address]) {
        if let Some(own) = std::env::var_os(name) {
            std::env::set_var(saved, own);
        }
        match planned {
            Some(value) => std::env::set_var(name, value),
            None => std::env::remove_var(name),
        }
    }
    std::env::set_var(PLANNED, "1");
}

/// Give the command the environment it would have without the planning step.
pub(super) fn restore_for_target() {
    if std::env::var_os(PLANNED).is_none() {
        return;
    }
    std::env::remove_var(PLANNED);
    for (name, saved) in SAVED {
        match std::env::var_os(saved) {
            Some(own) => std::env::set_var(name, own),
            None => std::env::remove_var(name),
        }
        std::env::remove_var(saved);
    }
}

/// The runtime folder and bus address list to plan with. The shared launcher
/// replaces a runtime folder with a private one, so a folder that `replaceable`
/// refuses is given as the two sockets in it instead: the launcher then hides
/// only those, if they are sockets, and reports their places.
fn planned_values(
    session: &LoginSession,
    own_address: Option<&OsStr>,
    replaceable: impl Fn(&Path) -> bool,
) -> (Option<OsString>, Option<OsString>) {
    let mut addresses = Vec::new();
    if let Some(address) = &session.bus_address {
        addresses.push(OsString::from(address));
    }
    // The person's shell setup can give the command a bus the daemon lacks.
    if let Some(address) = own_address.filter(|address| !address.is_empty()) {
        if !addresses.iter().any(|known| known == address) {
            addresses.push(address.to_owned());
        }
    }
    let mut runtime_dir = session
        .runtime_dir
        .as_ref()
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute());
    if let Some(dir) = runtime_dir.take_if(|dir| !replaceable(dir)) {
        for socket in ["bus", "systemd/private"] {
            addresses.push(format!("unix:path={}", escaped(&dir.join(socket))).into());
        }
    }
    let list = (!addresses.is_empty()).then(|| addresses.join(OsStr::new(";")));
    (runtime_dir.map(PathBuf::into_os_string), list)
}

/// Percent-encode a path as the D-Bus address format requires.
fn escaped(path: &Path) -> String {
    let mut text = String::new();
    for byte in path.as_os_str().as_encoded_bytes() {
        if byte.is_ascii_alphanumeric() || b"-_/.\\*".contains(byte) {
            text.push(char::from(*byte));
        } else {
            text.push_str(&format!("%{byte:02x}"));
        }
    }
    text
}

/// Whether a runtime folder can become private to the command. It must be this
/// user's own folder, and hold neither the project nor anything else the
/// command writes to: what a command creates in it never reaches the host.
fn replaceable(dir: &Path, profile: &SandboxProfile) -> bool {
    let (resolved, metadata) = match dir
        .canonicalize()
        .and_then(|resolved| Ok((resolved.clone(), resolved.metadata()?)))
    {
        Ok(found) => found,
        // Nothing to replace. The shared launcher reports a missing folder.
        Err(error) => return error.kind() == std::io::ErrorKind::NotFound,
    };
    // SAFETY: geteuid has no preconditions and cannot fail.
    let own = metadata.uid() == unsafe { libc::geteuid() };
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let working_dir = std::env::current_dir().ok();
    own && metadata.is_dir()
        && metadata.mode() & 0o077 == 0
        && !profile
            .write_allow_roots()
            .into_iter()
            .chain(profile.writable_files.iter().map(PathBuf::as_path))
            .any(|path| path.starts_with(&resolved) || resolved.starts_with(path))
        && !home
            .iter()
            .chain(&working_dir)
            .chain(&profile.read_allow)
            .filter_map(|path| path.canonicalize().ok())
            .any(|path| path.starts_with(&resolved))
}

#[cfg(test)]
#[path = "../tests/session_env_tests.rs"]
mod tests;
