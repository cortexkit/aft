//! The real program as `gh` in a shell that got it only because a bot is
//! connected, beside the same `gh` without it.

use super::*;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::process::{Output, Stdio};

#[path = "automatic_targets.rs"]
mod targets;

struct Shell {
    root: tempfile::TempDir,
    /// A daemon that accepts a connection and never answers.
    _daemon: TcpListener,
}

impl Shell {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        for dir in ["home", "state", "shims", "bin", "config"] {
            fs::create_dir(root.path().join(dir)).unwrap();
        }
        let gh = root.path().join("bin/gh");
        fs::write(
            &gh,
            // The first part answers which name a repository has today: the same.
            "#!/bin/sh\ncase \"$*\" in \"api repos/\"*\" --hostname github.com --jq .full_name\")\n  echo \"${2#repos/}\"\n  exit 0\nesac\nprintf '%s|' \"$@\"\npwd\ncat\necho warning >&2\nexit 73\n",
        )
        .unwrap();
        fs::set_permissions(&gh, fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(aft_binary(), root.path().join("shims/gh")).unwrap();
        fs::write(
            root.path().join("state/gh-live-owners.json"),
            json!({"format_version":1,"generation":1,"repositories":{"example/project":"agent-one"}})
                .to_string(),
        )
        .unwrap();
        let connection = write_dead_connection_file(root.path());
        let daemon = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut info: Value = serde_json::from_slice(&fs::read(&connection).unwrap()).unwrap();
        info["endpoints"][0]["port"] = json!(daemon.local_addr().unwrap().port());
        fs::write(&connection, info.to_string()).unwrap();
        Self {
            root,
            _daemon: daemon,
        }
    }

    fn run(&self, path: &[&str], args: &[&str]) -> Output {
        let at = |name: &str| self.root.path().join(name);
        // The computer may have its own `gh`, so only the fake one that needs
        // `cat` gets the system's directories.
        let system = ["/usr/bin", "/bin"].map(PathBuf::from);
        let system = system.into_iter().filter(|_| path.contains(&"bin"));
        let path = path.iter().map(|dir| at(dir)).chain(system);
        let mut child = Command::new("/bin/sh")
            .env_clear()
            .args(["-c", "exec gh \"$@\"", "sh"])
            .args(args)
            .current_dir(at("home"))
            .env("HOME", at("home"))
            .env("XDG_CONFIG_HOME", at("config"))
            .env("PATH", std::env::join_paths(path).unwrap())
            .env("AFT_GH_SHIMS_DIR", at("shims"))
            .env("AFT_GH_SHIM_STATE_DIR", at("state"))
            .env("AFT_STORAGE_DIR", at("storage"))
            .env("AFT_GH_SHIM_AUTOMATIC", "1")
            .env("AFT_GH_SHIM_CONNECTION_FILE", at("subc-connection.json"))
            .env("AFT_GH_SHIM_TICKET", "11111111111111111111111111111111")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let _ = child.stdin.take().unwrap().write_all(b"from stdin\n");
        child.wait_with_output().unwrap()
    }
}

#[test]
fn without_a_bot_gh_behaves_as_if_the_shim_were_not_there() {
    let shell = Shell::new();
    for args in [
        &[
            "issue",
            "comment",
            "7",
            "-R",
            "example/other",
            "--body-file",
            "-",
        ][..],
        &["issue", "list", "--json", "number"],
        &["auth", "token"],
        &["--status"],
        &["some-extension", "a b", ""],
        &[],
    ] {
        let plain = shell.run(&["bin"], args);
        assert_eq!(plain.status.code(), Some(73));
        // The daemon doesn't answer, and nobody may wait for it. The limit only
        // has to be shorter than the shortest wait for a daemon. Such a wait
        // would come every time; a busy computer is slow only now and then.
        let mut took = Vec::new();
        while took.len() < 5 {
            let began = std::time::Instant::now();
            let with_shim = shell.run(&["shims", "bin"], args);
            took.push(began.elapsed());
            assert_eq!(with_shim, plain, "{args:?}");
            if took[took.len() - 1] < Duration::from_millis(1_500) {
                break;
            }
        }
        assert!(
            took[took.len() - 1] < Duration::from_millis(1_500),
            "{args:?}: {took:?}"
        );
    }
    // `sh` words its own message in its own way.
    let missing = shell.run(&["shims"], &["issue", "list"]);
    assert_eq!(missing.status.code(), Some(127));
    assert_eq!(missing.stderr, b"gh: command not found\n");
}

/// The daemon accepts the connection and never answers.
#[test]
fn a_read_in_a_bots_checkout_waits_for_no_daemon() {
    let shell = Shell::new();
    shell.checkout("bots", &[("origin", b"git@github.com:example/project.git")]);
    // A wait for the daemon would come every time, a busy computer's only now
    // and then.
    let mut took = Vec::new();
    for _ in 0..5 {
        let began = std::time::Instant::now();
        assert_eq!(shell.gh("bots", &[], &["issue", "list"]), 73);
        took.push(began.elapsed());
        if took[took.len() - 1] < Duration::from_millis(1_500) {
            return;
        }
    }
    panic!("{took:?}");
}

#[test]
fn with_a_bot_a_write_never_reaches_the_persons_gh_and_a_read_does() {
    let shell = Shell::new();
    let write = shell.run(
        &["shims", "bin"],
        &[
            "issue",
            "comment",
            "7",
            "-R",
            "example/project",
            "--body",
            "x",
        ],
    );
    assert_eq!(write.status.code(), Some(86), "{write:?}");
    assert!(write.stdout.is_empty(), "{write:?}");
    let read = &["issue", "list", "-R", "example/project"];
    let plain = shell.run(&["bin"], read);
    assert_eq!(shell.run(&["shims", "bin"], read).stdout, plain.stdout);
}
