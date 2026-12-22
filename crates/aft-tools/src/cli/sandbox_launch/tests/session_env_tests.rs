//! Which session folders and sockets AFT asks the shared launcher to hide.

use super::*;
use std::os::unix::fs::PermissionsExt as _;

fn session(runtime_dir: Option<&str>, bus_address: Option<&str>) -> LoginSession {
    LoginSession {
        runtime_dir: runtime_dir.map(str::to_string),
        bus_address: bus_address.map(str::to_string),
    }
}

#[test]
fn an_unsafe_runtime_folder_is_planned_as_single_sockets() {
    let daemon = session(Some("/srv/my run"), Some("unix:path=/tmp/dbus-a"));
    let own = OsString::from("unix:path=/tmp/dbus-b");
    let sockets = "unix:path=/srv/my%20run/bus;unix:path=/srv/my%20run/systemd/private";
    assert_eq!(
        planned_values(&daemon, Some(&own), |_| true),
        (
            Some("/srv/my run".into()),
            Some("unix:path=/tmp/dbus-a;unix:path=/tmp/dbus-b".into())
        )
    );
    assert_eq!(
        planned_values(&daemon, None, |_| false),
        (
            None,
            Some(format!("unix:path=/tmp/dbus-a;{sockets}").into())
        )
    );
    // The same address twice is planned once, and a relative folder is ignored
    // as the XDG base directory specification asks.
    assert_eq!(
        planned_values(
            &session(Some("run"), Some("unix:path=/tmp/dbus-b")),
            Some(&own),
            |_| true
        ),
        (None, Some("unix:path=/tmp/dbus-b".into()))
    );
    assert_eq!(
        planned_values(&LoginSession::default(), None, |_| true),
        (None, None)
    );
}

#[test]
fn only_a_private_folder_apart_from_the_work_is_replaced() {
    let base = tempfile::tempdir().unwrap();
    let root = base.path().canonicalize().unwrap();
    let folder = |name: &str, mode| {
        let path = root.join(name);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path
    };
    let runtime = folder("runtime", 0o700);
    let shared = folder("shared", 0o755);
    let above = folder("above", 0o700);
    let project = folder("above/project", 0o700);
    let inside = folder("above/project/run", 0o700);
    let temp = folder("temp", 0o700);
    let profile = SandboxProfile::build(
        vec![project.clone()],
        vec![],
        vec![],
        vec![],
        vec![],
        vec![],
        vec![],
        temp.clone(),
    )
    .unwrap();
    assert!(replaceable(&runtime, &profile));
    assert!(replaceable(&root.join("absent"), &profile));
    for refused in [&shared, &above, &project, &inside, &temp] {
        assert!(!replaceable(refused, &profile), "{}", refused.display());
    }
    assert!(!replaceable(Path::new("/tmp"), &profile));
    // A link counts as the folder it leads to.
    let link = root.join("link");
    std::os::unix::fs::symlink(&project, &link).unwrap();
    assert!(!replaceable(&link, &profile));
}
