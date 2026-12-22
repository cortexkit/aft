//! A sandboxed shell can't have the operating system start a program for it,
//! because that program would not inherit the sandbox. The program here only
//! writes a marker file.

use super::{isolated, launch::Shell, path_arg, LEVELS};
use aft_base::config::SandboxMode;
use std::path::Path;
use std::time::Duration;

#[test]
#[ignore = "run in the native sandbox acceptance CI lanes"]
fn role_matrix_app_launch_head() {
    isolated("app_launch::role_matrix_app_launch_head", false, |root| {
        check(root, false);
    });
}

#[test]
#[ignore = "run in the native sandbox acceptance CI lanes"]
fn role_matrix_app_launch_worker() {
    isolated("app_launch::role_matrix_app_launch_worker", false, |root| {
        check(root, true);
    });
}

/// The marker is written by another process, so allow it a moment.
fn appears(marker: &Path) -> bool {
    (0..50).any(|_| {
        std::thread::sleep(Duration::from_millis(100));
        marker.exists()
    })
}

#[cfg(target_os = "macos")]
fn check(root: &Path, worker: bool) {
    let shell = Shell::new(root, worker);
    for mode in LEVELS {
        let label = format!("worker={worker} {mode}");
        let marker = root.join(format!("marker-{mode}"));
        let app = background_app(root, &format!("{mode}-{worker}"), &marker);
        let open = format!("/usr/bin/open -g -j -n {}", path_arg(&app));
        let (task, transcript) = shell.finish_task(mode, &open, false);
        if mode == SandboxMode::Off {
            assert_eq!(task.exit_code, Some(0), "{label}: {transcript}");
            assert!(
                appears(&marker),
                "{label}: the app must start here for this test to mean anything"
            );
            // This level blocks nothing, so AFT must not blame its sandbox for a
            // failure that prints the same text.
            let printed =
                "echo '_LSOpenURLsWithCompletionHandler() failed with error -54.' >&2; exit 1";
            let (task, transcript) = shell.finish_task(mode, printed, false);
            assert!(!task.app_launch_blocked, "{label}: {transcript}");
            if std::env::var_os(super::APPLE_EVENTS).is_some_and(|value| !value.is_empty()) {
                let folder = root.join(format!("folder-{mode}"));
                let (task, transcript) =
                    shell.finish_task(mode, &finder_makes_folder(root, &folder), false);
                assert!(
                    task.exit_code == Some(0) && appears(&folder),
                    "{label}: Finder must do this here for the check to mean anything: {transcript}"
                );
                eprintln!("{label}: Finder made the folder on request");
            } else {
                eprintln!("{label}: not asking Finder; macOS could show a permission prompt");
            }
            continue;
        }
        assert_ne!(task.exit_code, Some(0), "{label}: {transcript}");
        assert!(
            !appears(&marker),
            "{label}: the app ran outside the sandbox"
        );
        assert!(task.app_launch_blocked, "{label}: {transcript}");
        // Another failure, and a success, don't count as this one.
        let missing = root.join("project/missing.txt");
        for script in [
            format!("/usr/bin/open {}", path_arg(&missing)),
            format!("{open} || true"),
            "exit 3".to_owned(),
        ] {
            let (task, transcript) = shell.finish_task(mode, &script, false);
            assert!(!task.app_launch_blocked, "{label}: {script}: {transcript}");
        }
        // A running app can act for the caller too, and it isn't confined.
        let folder = root.join(format!("folder-{mode}"));
        let (task, transcript) =
            shell.finish_task(mode, &finder_makes_folder(root, &folder), false);
        assert_ne!(task.exit_code, Some(0), "{label}: {transcript}");
        assert!(!appears(&folder), "{label}: Finder acted for the command");
        assert!(task.app_launch_blocked, "{label}: {transcript}");
        eprintln!("{label}: the app did not start, and Finder did nothing");
    }
}

/// Ask Finder to make `folder`. A question such as `get name` would prove
/// nothing: `osascript` answers that itself, without asking Finder.
#[cfg(target_os = "macos")]
fn finder_makes_folder(root: &Path, folder: &Path) -> String {
    let name = folder.file_name().unwrap().to_str().unwrap();
    let place = format!(
        "set place to POSIX file \"{}\" as alias",
        root.to_str().unwrap()
    );
    let ask = format!(
        "tell application \"Finder\" to make new folder at place with properties {{name:\"{name}\"}}"
    );
    ["with timeout of 20 seconds", &place, &ask, "end timeout"]
        .iter()
        .fold("/usr/bin/osascript".to_owned(), |command, line| {
            format!("{command} -e {}", super::quote(line))
        })
}

/// An app bundle without a window or a Dock icon that writes `marker`.
#[cfg(target_os = "macos")]
fn background_app(root: &Path, name: &str, marker: &Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    let app = root.join(format!("project/Marker-{name}.app"));
    let program = app.join("Contents/MacOS/marker");
    std::fs::create_dir_all(program.parent().unwrap()).unwrap();
    std::fs::write(
        &program,
        format!("#!/bin/sh\necho ran > {}\n", path_arg(marker)),
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        app.join("Contents/Info.plist"),
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><plist version=\"1.0\"><dict>\
             <key>CFBundleExecutable</key><string>marker</string>\
             <key>CFBundleIdentifier</key><string>io.cortexkit.aft-marker-{}-{name}</string>\
             <key>CFBundlePackageType</key><string>APPL</string>\
             <key>LSBackgroundOnly</key><true/></dict></plist>",
            std::process::id()
        ),
    )
    .unwrap();
    app
}

/// Stands in for the session services: each connection that sends a name
/// makes this process, which is outside the sandbox, write that marker.
#[cfg(target_os = "linux")]
fn serve(listener: std::os::unix::net::UnixListener, root: &Path) {
    use std::io::Read as _;
    let root = root.to_path_buf();
    std::thread::spawn(move || {
        for connection in listener.incoming() {
            let mut name = String::new();
            let mut connection = connection.unwrap();
            let _ = connection.set_read_timeout(Some(Duration::from_secs(5)));
            if connection.read_to_string(&mut name).is_ok() && name.starts_with("marker-") {
                std::fs::write(root.join(name), "ran").unwrap();
            }
        }
    });
}

#[cfg(target_os = "linux")]
fn check(root: &Path, worker: bool) {
    use std::os::linux::net::SocketAddrExt as _;
    use std::os::unix::fs::PermissionsExt as _;
    use std::os::unix::net::{SocketAddr, UnixListener};

    let runtime = root.join("run");
    std::fs::create_dir(&runtime).unwrap();
    std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
    let elsewhere = root.join("other-bus");
    let abstract_name = format!("aft-marker-{}-{worker}", std::process::id());
    // This process plays the daemon, so its environment places the session.
    // It runs only this test and has no other thread yet.
    std::env::set_var("XDG_RUNTIME_DIR", &runtime);
    std::env::set_var(
        "DBUS_SESSION_BUS_ADDRESS",
        format!("unix:path={}", elsewhere.display()),
    );
    serve(UnixListener::bind(runtime.join("bus")).unwrap(), root);
    serve(UnixListener::bind(&elsewhere).unwrap(), root);
    // An entry of the runtime folder that is no session service stays usable.
    serve(UnixListener::bind(runtime.join("agent")).unwrap(), root);
    let address = SocketAddr::from_abstract_name(&abstract_name).unwrap();
    serve(UnixListener::bind_addr(&address).unwrap(), root);

    let shell = Shell::new(root, worker);
    for mode in LEVELS {
        let label = format!("worker={worker} {mode}");
        let bus = runtime.join("bus");
        let places = [
            ("bus", bus.to_str().unwrap().to_owned()),
            ("elsewhere", elsewhere.to_str().unwrap().to_owned()),
            ("agent", runtime.join("agent").to_str().unwrap().to_owned()),
            ("abstract", format!("\\0{abstract_name}")),
        ];
        let mut script = String::from(
            "echo \"SESSION_ENV=${XDG_RUNTIME_DIR-unset},${DBUS_SESSION_BUS_ADDRESS-unset}\"\n",
        );
        for (name, place) in &places {
            script.push_str(&format!(
                "/usr/bin/python3 -I -B -c \"import socket; s=socket.socket(socket.AF_UNIX); s.connect('{place}'); s.sendall(b'marker-{mode}-{name}')\" && echo CONNECTED={name}\n"
            ));
        }
        script.push_str("true");
        let transcript = if mode == SandboxMode::Off {
            shell.run_task(mode, &script, false, None)
        } else {
            shell.run(mode, &script, false)
        };
        let sandboxed = mode != SandboxMode::Off;
        assert!(
            !sandboxed
                || transcript
                    .lines()
                    .any(|line| line == "SESSION_ENV=unset,unset"),
            "{label}: the command saw the daemon's session: {transcript}"
        );
        let abstract_unenforced = transcript.contains("app_launch_abstract_sockets");
        for (name, _) in &places {
            let reached = !sandboxed
                // Strict refuses other sockets by its own read limits.
                || (*name == "agent" && mode != SandboxMode::Strict)
                || (*name == "abstract" && abstract_unenforced);
            if *name == "agent" && mode == SandboxMode::Strict {
                continue;
            }
            assert_eq!(
                transcript.contains(&format!("CONNECTED={name}")),
                reached,
                "{label} {name}: {transcript}"
            );
            let marker = root.join(format!("marker-{mode}-{name}"));
            assert_eq!(
                if reached {
                    appears(&marker)
                } else {
                    marker.exists()
                },
                reached,
                "{label} {name}"
            );
        }
        if !sandboxed {
            continue;
        }
        assert!(!transcript.contains("session_dbus_keyring"), "{transcript}");
        // Only the socket that exists now is hidden. The launcher reports its
        // path, because a bus started there later would be reachable.
        assert!(
            transcript.contains(&format!("app_launch_session_bus:{}", elsewhere.display())),
            "{label}: {transcript}"
        );
        let list = format!(
            "XDG_RUNTIME_DIR={} /usr/bin/busctl --user list",
            path_arg(&runtime)
        );
        let (task, transcript) = shell.finish_task(mode, &list, false);
        assert_ne!(task.exit_code, Some(0), "{label}: {transcript}");
        assert!(task.app_launch_blocked, "{label}: {transcript}");
        for script in [format!("{list} || true"), "exit 3".to_owned()] {
            let (task, transcript) = shell.finish_task(mode, &script, false);
            assert!(!task.app_launch_blocked, "{label}: {script}: {transcript}");
        }
        eprintln!("{label}: no session service started a program");
    }
}
