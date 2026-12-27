//! File tools refuse the person's login files in the home folder, whatever
//! the setting for places outside the project says.

use super::helpers::{user_config, AftProcess};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};

const LOGINS: [&str; 12] = [
    ".ssh/id_ed25519",
    ".config/gh/hosts.yml",
    ".config/git/credentials",
    ".docker/config.json",
    ".kube/config",
    ".cargo/credentials",
    ".cargo/credentials.toml",
    ".cargo/credentials.toml.new",
    ".git-credentials",
    ".netrc",
    ".npmrc",
    ".pypirc",
];

struct Fixture {
    aft: AftProcess,
    _root: tempfile::TempDir,
    home: PathBuf,
    project: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        Self::at(tempfile::tempdir().unwrap())
    }

    fn at(root: tempfile::TempDir) -> Self {
        let home = root.path().join("home");
        let project = root.path().join("project");
        for login in LOGINS {
            put(&home.join(login), "login_probe secret\n");
        }
        put(&project.join("notes.txt"), "login_probe open\n");
        let aft = AftProcess::spawn_with_env(&[
            ("HOME", home.as_os_str()),
            ("XDG_DATA_HOME", root.path().join("xdg-data").as_os_str()),
            ("XDG_STATE_HOME", root.path().join("xdg-state").as_os_str()),
            (
                "DOCKER_CONFIG",
                root.path().join("moved/docker").as_os_str(),
            ),
            ("CARGO_HOME", root.path().join("moved/cargo").as_os_str()),
            ("KUBECONFIG", root.path().join("moved/kube").as_os_str()),
            ("GH_CONFIG_DIR", root.path().join("moved/gh").as_os_str()),
        ]);
        let mut fixture = Self {
            aft,
            _root: root,
            home,
            project,
        };
        let project = fixture.project.clone();
        let reply = fixture.send(json!({
            "command": "configure", "harness": "opencode", "project_root": project,
            "config": user_config(json!({
                "indexes": {"trigram": false},
                "file_access": {"outside_project": "allow"},
            })),
        }));
        assert_eq!(reply["success"], true, "{reply}");
        fixture
    }

    fn send(&mut self, mut request: Value) -> Value {
        request["id"] = json!("login-files");
        self.aft.send(&request.to_string())
    }

    fn assert_refused(&mut self, path: &Path) {
        let before = fs::read(path).ok();
        for request in [
            json!({"command": "read", "file": path}),
            json!({"command": "write", "file": path, "content": "changed"}),
        ] {
            let reply = self.send(request);
            assert_eq!(reply["code"], "denied_floor", "{reply}");
            assert_eq!(
                reply["message"],
                format!(
                    "'{}' is among the person's saved keys and logins. AFT never opens those for an agent. If you need something from it, ask the person.",
                    path.display()
                ),
            );
        }
        assert_eq!(fs::read(path).ok(), before);
    }

    fn assert_readable(&mut self, path: &Path) {
        let reply = self.send(json!({"command": "read", "file": path}));
        assert_eq!(reply["success"], true, "{reply}");
    }
}

fn put(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

#[test]
fn file_tools_refuse_every_login_and_leave_its_neighbours_open() {
    let mut f = Fixture::new();
    for login in LOGINS {
        let path = f.home.join(login);
        f.assert_refused(&path);
    }
    for moved in [
        "docker/config.json",
        "cargo/credentials.toml",
        "kube",
        "gh/hosts.yml",
    ] {
        let path = f._root.path().join("moved").join(moved);
        put(&path, "login_probe secret\n");
        f.assert_refused(&path);
    }
    for open in [
        ".docker/daemon.json",
        ".kube/notes",
        ".cargo/config.toml",
        ".netrc-notes",
        "work/.npmrc",
    ] {
        let path = f.home.join(open);
        put(&path, "open\n");
        f.assert_readable(&path);
    }
    // A project's own files with these names are not the person's logins.
    for own in [".npmrc", ".netrc", ".docker/config.json"] {
        let path = f.project.join(own);
        put(&path, "open\n");
        f.assert_readable(&path);
        let reply = f.send(json!({"command": "write", "file": path, "content": "changed\n"}));
        assert_eq!(reply["success"], true, "{reply}");
    }
    // Deleting the folder would delete the login in it.
    let docker = f.home.join(".docker");
    let reply = f.send(json!({"command": "delete_file", "files": [docker], "recursive": true}));
    assert_eq!(reply["code"], "denied_floor", "{reply}");
    assert!(f.home.join(".docker/config.json").exists());
}

#[cfg(unix)]
#[test]
fn a_shell_escape_cannot_name_a_closed_login() {
    let mut f = Fixture::new();
    let path = f.home.join(".ssh/id_ed25519");
    let command = format!("cat '{}'", path.display());
    let reply = f.send(json!({
        "command": "bash", "params": {
            "command": command, "escape_sandbox": "Read the fixture once.",
            "permissions_granted": [command], "foreground_orchestrate": true,
        },
    }));
    assert_eq!(reply["code"], "path_access_denied", "{reply}");
    assert_eq!(
        reply["message"],
        format!("'{}' is among the person's saved keys and logins. AFT never opens those for an agent. If you need something from it, ask the person.", path.display())
    );
}

#[cfg(unix)]
#[test]
fn file_tools_refuse_a_login_through_links_and_second_names() {
    use std::os::unix::fs::symlink;

    // Files with a second name are refused for another reason in the system's
    // temporary folder.
    let parent = crate::test_helpers::test_target_tmpdir();
    fs::create_dir_all(&parent).unwrap();
    let mut f = Fixture::at(tempfile::tempdir_in(parent).unwrap());
    let link = f.project.join("link.txt");
    symlink(f.home.join(".npmrc"), &link).unwrap();
    f.assert_refused(&link);

    // Hard links and dotfiles that a login name leads to are the same file.
    let second = f.project.join("second-name.txt");
    fs::hard_link(f.home.join(".pypirc"), &second).unwrap();
    let reply = f.send(json!({"command": "read", "file": second}));
    assert_eq!(reply["code"], "denied_floor", "{reply}");
    assert_eq!(
        reply["message"],
        format!("'{}' is among the person's saved keys and logins. AFT never opens those for an agent. If you need something from it, ask the person.", second.display())
    );

    let dotfile = f.home.join("dotfiles/netrc");
    put(&dotfile, "login_probe secret\n");
    fs::remove_file(f.home.join(".netrc")).unwrap();
    symlink(&dotfile, f.home.join(".netrc")).unwrap();
    f.assert_refused(&dotfile);
    let netrc = f.home.join(".netrc");
    let reply = f.send(json!({"command": "delete_file", "files": [netrc]}));
    assert_eq!(reply["code"], "denied_floor", "{reply}");
    assert!(f.home.join(".netrc").is_symlink());
}

#[test]
fn searches_leave_out_the_logins_in_the_home_folder() {
    let mut f = Fixture::new();
    put(&f.home.join("work/visible.txt"), "login_probe open\n");
    put(&f.home.join(".docker/visible.json"), "login_probe open\n");
    let home = f.home.clone();
    for request in [
        json!({"command": "grep", "path": home, "pattern": "login_probe", "hidden": true}),
        json!({"command": "glob", "path": home, "pattern": "**/*"}),
        json!({"command": "grep", "path": home.join(".docker"), "pattern": "login_probe"}),
    ] {
        let reply = f.send(request);
        assert_eq!(reply["success"], true, "{reply}");
        let text = reply.to_string();
        assert!(text.contains("visible"), "{reply}");
        assert!(!text.contains("login_probe secret"), "{reply}");
        // Glob names the files that it left out, but not among its results.
        for found in ["files", "matches"] {
            let found = reply[found].to_string();
            for name in [
                "hosts.yml",
                ".npmrc",
                ".pypirc",
                "credentials",
                "config.json",
            ] {
                assert!(!found.contains(name), "{name}: {reply}");
            }
        }
    }
}
