//! Which local sockets a Linux command without bubblewrap may connect to.
//!
//! A local socket is a way out of the sandbox: the user's service manager and
//! many other programs start whatever they are asked to, without its limits.
//! bubblewrap hides such sockets. Without it, the launcher lets a command connect
//! only to the sockets in this list, and ignores the list where bubblewrap works.

use crate::sandbox_profile::{LocalSocketFolders, SandboxProfile};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// Folders of the system in which programs of every kind put their sockets.
/// `/run` holds the session of each user.
const SHARED_FOLDERS: [&str; 5] = ["/run", "/var/run", "/tmp", "/var/tmp", "/dev/shm"];

/// The project's folders, the task's own temporary folder, and the socket of a
/// worker's GitHub reads. Anything but a project may be missing. A project folder
/// that is gone stays in the list, so that the launcher refuses the launch.
///
/// A folder in which other programs keep their sockets is left out, even if it is
/// the project: the command runs, but reaches no socket there.
pub(super) fn reachable(profile: &SandboxProfile) -> Vec<PathBuf> {
    let mounts = profile.linux_mounts.as_ref();
    let none = LocalSocketFolders::default();
    let folders = mounts.map_or(&none, |mounts| &mounts.local_sockets);
    let runtime = mounts
        .and_then(|mounts| mounts.login_session.as_ref()?.runtime_dir.as_deref())
        .map(Path::new);
    let private = |folder: &Path| !holds_other_sockets(folder, folders.home.as_deref(), runtime);
    let mut entries: Vec<PathBuf> = folders
        .projects
        .iter()
        .filter(|project| private(project))
        .cloned()
        .collect();
    if profile.temp_dir.is_dir() && private(&profile.temp_dir) {
        entries.push(profile.temp_dir.clone());
    }
    entries.extend(
        mounts
            .and_then(|mounts| mounts.worker_read_broker_socket.clone())
            .filter(|socket| {
                std::fs::symlink_metadata(socket).is_ok_and(|file| file.file_type().is_socket())
            }),
    );
    entries
}

/// Whether other programs keep sockets in this folder: the home folder, a user's
/// session folder with everything in it, a folder in which every user may put
/// files, and every folder that contains one of these.
fn holds_other_sockets(folder: &Path, home: Option<&Path>, runtime: Option<&Path>) -> bool {
    let resolved = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let folder = &resolved(folder);
    let session = [
        Some(Path::new("/run")),
        runtime.filter(|path| path.is_absolute()),
    ];
    if session
        .into_iter()
        .flatten()
        .any(|session| folder.starts_with(resolved(session)))
    {
        return true;
    }
    SHARED_FOLDERS
        .into_iter()
        .map(Path::new)
        .chain(home)
        .chain(runtime)
        .any(|shared| resolved(shared).starts_with(folder))
        || std::fs::metadata(folder).is_ok_and(|metadata| {
            let mode = metadata.permissions().mode();
            // Such a folder is meant for files of several users.
            metadata.is_dir() && mode & 0o1002 == 0o1002
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox_profile::{LinuxMountPolicy, LoginSession};
    use std::os::unix::net::UnixListener;

    /// A folder in which nobody else puts sockets, unlike the shared temporary
    /// folder that `tempfile` uses.
    struct Fixture {
        root: PathBuf,
        _directory: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path().canonicalize().unwrap();
            for folder in ["home/project", "session/inside", "temp", "shared"] {
                std::fs::create_dir_all(root.join(folder)).unwrap();
            }
            std::fs::set_permissions(root.join("shared"), PermissionsExt::from_mode(0o1777))
                .unwrap();
            Self {
                root,
                _directory: directory,
            }
        }

        fn profile(&self, project: &Path) -> SandboxProfile {
            let mut profile = SandboxProfile::build(
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                self.root.join("temp"),
            )
            .unwrap();
            profile.linux_mounts = Some(LinuxMountPolicy {
                login_session: Some(LoginSession {
                    runtime_dir: Some(self.root.join("session").display().to_string()),
                    bus_address: None,
                }),
                local_sockets: LocalSocketFolders {
                    projects: vec![project.to_path_buf()],
                    home: Some(self.root.join("home")),
                },
                ..Default::default()
            });
            profile
        }
    }

    #[test]
    fn the_list_has_the_project_the_task_folder_and_an_existing_broker() {
        let fixture = Fixture::new();
        let project = fixture.root.join("home/project");
        let mut profile = fixture.profile(&project);
        let temp = profile.temp_dir.clone();
        assert_eq!(reachable(&profile), [project.clone(), temp.clone()]);

        let broker = fixture.root.join("b.sock");
        let set = |profile: &mut SandboxProfile, path: &Path| {
            profile
                .linux_mounts
                .as_mut()
                .unwrap()
                .worker_read_broker_socket = Some(path.into());
        };
        set(&mut profile, &broker);
        assert_eq!(reachable(&profile), [project.clone(), temp.clone()]);
        let _listener = UnixListener::bind(&broker).unwrap();
        assert_eq!(
            reachable(&profile),
            [project.clone(), temp.clone(), broker.clone()]
        );
        // A folder would open every socket in it.
        set(&mut profile, &fixture.root.join("home"));
        assert_eq!(reachable(&profile), [project.clone(), temp.clone()]);

        // The launcher must see a project folder that is gone, and refuse.
        std::fs::remove_dir(&project).unwrap();
        std::fs::remove_dir(&temp).unwrap();
        assert_eq!(reachable(&profile), [project]);

        profile.linux_mounts = None;
        assert_eq!(reachable(&profile), Vec::<PathBuf>::new());
    }

    #[test]
    fn a_folder_with_other_programs_sockets_is_never_listed() {
        let fixture = Fixture::new();
        for project in [
            fixture.root.clone(),
            fixture.root.join("home"),
            fixture.root.join("session"),
            fixture.root.join("session/inside"),
            fixture.root.join("shared"),
            "/".into(),
            "/run".into(),
            "/tmp".into(),
            "/var".into(),
            "/var/tmp".into(),
            "/run/user/4242/project".into(),
        ] {
            let mut profile = fixture.profile(&project);
            let temp = profile.temp_dir.clone();
            assert_eq!(reachable(&profile), [temp], "{}", project.display());
            profile.temp_dir = project.clone();
            assert_eq!(
                reachable(&profile),
                Vec::<PathBuf>::new(),
                "{}",
                project.display()
            );
        }
        // The same folder under another name.
        let link = fixture.root.join("link");
        std::os::unix::fs::symlink(fixture.root.join("home"), &link).unwrap();
        let profile = fixture.profile(&link);
        assert_eq!(reachable(&profile), [profile.temp_dir.clone()]);
        // One project in such a folder doesn't close another one.
        let mut profile = fixture.profile(&fixture.root.join("home"));
        let project = fixture.root.join("home/project");
        let mounts = profile.linux_mounts.as_mut().unwrap();
        mounts.local_sockets.projects.push(project.clone());
        assert_eq!(reachable(&profile), [project, profile.temp_dir.clone()]);
    }
}
