//! The messages here are recorded from the named programs, run with and
//! without the sandbox rule.

use super::*;

const BWRAP: &str = "sandbox-launch: signal_scope=same_command\nsandbox-launch: profile=standard backend=bwrap unenforced=[]\n";

fn bus(session: &[&str], system: bool) -> SessionBus {
    SessionBus {
        session: session.iter().map(Into::into).collect(),
        system,
    }
}

fn linux(message: &str, bus: SessionBus) -> bool {
    shown_on_linux(&format!("{BWRAP}{message}\n"), || bus)
}

#[test]
fn a_hidden_session_bus_is_recognized_only_where_one_exists() {
    let here = || bus(&["/run/user/1000/bus"], true);
    for message in [
        "Error connecting: Could not connect: No such file or directory",
        "Failed to connect to user scope bus via local transport: No such file or directory",
        "Failed to connect to bus: No such file or directory",
        "Failed to open connection to \"session\" message bus: Failed to connect to socket /run/user/1000/bus: No such file or directory",
    ] {
        assert!(linux(message, here()), "{message}");
        assert!(linux(&format!("building\r\n\u{1b}[31m{message}\u{1b}[0m\r"), here()), "{message}");
        // The computer has no session bus, so the sandbox hid nothing.
        assert!(!linux(message, bus(&[], true)), "{message}");
        // The text is part of another message.
        assert!(!linux(&format!("note: {message}"), here()), "{message}");
        // Without bubblewrap nothing is hidden.
        let fallback = format!("sandbox-launch: profile=standard backend=landlock unenforced=[app_launch]\n{message}\n");
        assert!(!shown_on_linux(&fallback, here), "{message}");
        assert!(!shown_on_linux(message, here), "{message}");
    }
}

#[test]
fn a_refused_abstract_socket_is_recognized() {
    for message in [
        "Error connecting: Could not connect: Operation not permitted",
        "Failed to open connection to \"session\" message bus: Failed to connect to socket /tmp/dbus-1: Operation not permitted",
    ] {
        assert!(linux(message, bus(&[], false)), "{message}");
    }
}

#[test]
fn linux_failures_with_another_cause_are_not_taken_for_a_refusal() {
    let here = || bus(&["/run/user/1000/bus"], true);
    for message in [
        "",
        "Error: GDBus.Error:org.freedesktop.DBus.Error.ServiceUnknown: The name org.freedesktop.systemd1 was not provided by any .service files",
        // The shell has no session variables. An approved escape has none either.
        "Failed to connect to user scope bus via local transport: $DBUS_SESSION_BUS_ADDRESS and $XDG_RUNTIME_DIR not defined (consider using --machine=<user>@.host --user to connect to bus of other user)",
        "Failed to open connection to \"session\" message bus: Unable to autolaunch a dbus-daemon without a $DISPLAY for X11",
        "Failed to connect to system scope bus via local transport: No such file or directory",
        "Failed to connect to system scope bus via local transport: Host is down",
        "Failed to open connection to \"session\" message bus: Failed to connect to socket /tmp/elsewhere: No such file or directory",
        "Error connecting: Could not connect: Connection refused",
        "xdg-open: no method available for opening 'https://example.invalid/'",
        "gio: https://example.invalid/: Operation not supported",
        "cat: /run/user/1000/bus: No such file or directory",
    ] {
        assert!(!linux(message, here()), "{message}");
    }
    // Older systemd doesn't say which bus is missing. Without a system bus on
    // this computer it can be that one.
    assert!(!linux(
        "Failed to connect to bus: No such file or directory",
        bus(&["/run/user/1000/bus"], false)
    ));
}
