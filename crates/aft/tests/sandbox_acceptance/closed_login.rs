//! A program that finds no login because the sandbox closes them says that
//! nobody is logged in. The `gh` here is a stand-in that reads the login file
//! where the real one does and prints the real one's message.

use super::{isolated, launch::Shell, path_arg, LEVELS};
use aft_base::config::SandboxMode;
use aft_engine::bash_background::closed_login::{can_ask_scope, NOTICE, WAY_OUT};
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

#[test]
#[ignore = "run in the native sandbox acceptance CI lanes"]
fn role_matrix_closed_login_head() {
    isolated(
        "closed_login::role_matrix_closed_login_head",
        false,
        |root| check(root, false),
    );
}

#[test]
#[ignore = "run in the native sandbox acceptance CI lanes"]
fn role_matrix_closed_login_worker() {
    isolated(
        "closed_login::role_matrix_closed_login_worker",
        false,
        |root| check(root, true),
    );
}

/// Landlock closes the login files too where bubblewrap can't run.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "run only where the stock bubblewrap namespace probe fails"]
fn stock_landlock_fallback_closed_login_head() {
    isolated(
        "closed_login::stock_landlock_fallback_closed_login_head",
        false,
        |root| check(root, false),
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "run only where the stock bubblewrap namespace probe fails"]
fn stock_landlock_fallback_closed_login_worker() {
    isolated(
        "closed_login::stock_landlock_fallback_closed_login_worker",
        false,
        |root| check(root, true),
    );
}

const GH: &str = r#"#!/bin/sh
if /bin/cat "$HOME/.config/gh/hosts.yml" 2>/dev/null | /usr/bin/grep -q oauth_token; then
    echo "Showing 1 of 1 open issue"
else
    echo "To get started with GitHub CLI, please run:  gh auth login" >&2
    echo "Alternatively, populate the GH_TOKEN environment variable with a GitHub API authentication token." >&2
    exit 4
fi
"#;

fn check(root: &Path, worker: bool) {
    let gh = root.join("project/gh");
    std::fs::write(&gh, GH).unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let list = format!("{} issue list", path_arg(&gh));
    let hosts = root.join("home/.config/gh/hosts.yml");
    std::fs::create_dir_all(hosts.parent().unwrap()).unwrap();
    let token = root.join("home/.cargo/credentials.toml");
    std::fs::create_dir_all(token.parent().unwrap()).unwrap();
    std::fs::write(&token, "[registry]\ntoken = \"disposable\"\n").unwrap();
    let ssh_config = root.join("home/.ssh/config");
    std::fs::create_dir_all(ssh_config.parent().unwrap()).unwrap();
    std::fs::write(&ssh_config, "Host disposable-alias\n  HostName localhost\n").unwrap();
    std::fs::create_dir(root.join("home/.aws")).unwrap();
    std::fs::write(root.join("home/.aws/credentials"), "disposable\n").unwrap();
    std::fs::write(root.join("home/.netrc"), "disposable\n").unwrap();
    std::os::unix::fs::symlink(&ssh_config, root.join("project/through-link")).unwrap();
    let shell = Shell::new(root, worker);
    let notice = NOTICE.replace("{program}", "gh");
    for mode in LEVELS {
        let label = format!("worker={worker} {mode}");
        std::fs::write(&hosts, "github.com:\n    oauth_token: disposable\n").unwrap();
        check_places(root, &shell, mode, worker);
        let (task, transcript) = shell.finish_task(mode, &list, false);
        if mode == SandboxMode::Off {
            assert_eq!(task.exit_code, Some(0), "{label}: {transcript}");
            assert!(transcript.contains("Showing 1 of 1"), "{label}");
            assert_eq!(task.missed_login, None, "{label}");
            // The login is open here, so another cause made the message.
            let printed =
                "echo 'To get started with GitHub CLI, please run:  gh auth login'; exit 4";
            let (task, _) = shell.finish_task(mode, printed, false);
            assert_eq!(task.missed_login, None, "{label}");
            std::fs::remove_file(&hosts).unwrap();
            let (task, transcript) = shell.finish_task(mode, &list, false);
            assert_eq!(task.exit_code, Some(4), "{label}: {transcript}");
            assert_eq!(task.missed_login, None, "{label}");
            eprintln!("{label}: gh found the login");
            continue;
        }
        assert_eq!(task.exit_code, Some(4), "{label}: {transcript}");
        let missed = task.missed_login.expect(&label);
        assert_eq!(missed.notice(), notice, "{label}");
        {
            let _offered = can_ask_scope(true);
            let (task, _) = shell.finish_task(mode, &list, false);
            assert_eq!(
                task.missed_login.expect(&label).notice(),
                format!("{notice} {WAY_OUT}"),
                "{label}"
            );
        }
        let (task, _) = shell.finish_task(mode, &format!("{list} || true"), false);
        assert_eq!(task.missed_login, None, "{label}: the command succeeded");
        std::fs::remove_file(&hosts).unwrap();
        let (task, _) = shell.finish_task(mode, &list, false);
        assert_eq!(
            task.missed_login.is_some(),
            // `gh` can have its login in the keychain there.
            cfg!(target_os = "macos"),
            "{label}: no login file"
        );
        // The sandbox has a rule of its own for Cargo's login file: it closes
        // every name in that folder that starts with `credentials`. With
        // bubblewrap, a closed file is there and empty.
        let cargo = format!(
            "/usr/bin/grep -q disposable {} 2>/dev/null && echo CARGO_LOGIN_OPEN; \
             echo 'error: no token found, please run `cargo login`' >&2; exit 101",
            path_arg(&token)
        );
        let (task, transcript) = shell.finish_task(mode, &cargo, false);
        assert!(
            !transcript.contains("CARGO_LOGIN_OPEN"),
            "{label}: {transcript}"
        );
        assert_eq!(
            task.missed_login.map(|missed| missed.notice()),
            Some(NOTICE.replace("{program}", "cargo")),
            "{label}: {transcript}"
        );
        eprintln!("{label}: gh found no login, and AFT said why");
    }
}

fn check_places(root: &Path, shell: &Shell, mode: SandboxMode, worker: bool) {
    let probe = root.join("project/read-login");
    std::fs::write(&probe, "#!/bin/sh\nexec /bin/cat \"$HOME/.ssh/config\"\n").unwrap();
    std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o755)).unwrap();
    let ssh = root.join("project/ssh");
    std::fs::write(&ssh, "#!/bin/sh\necho \"ssh: Could not resolve hostname $1: Name or service not known\" >&2\nexit 255\n").unwrap();
    std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let _offered = can_ask_scope(!worker);
    let cases = [
        ("ls ~/.ssh".into(), Some("~/.ssh")),
        ("cat \"$HOME/.ssh/config\"".into(), Some("~/.ssh")),
        ("cat through-link".into(), Some("~/.ssh")),
        ("test -f ~/.aws/credentials || true".into(), Some("~/.aws")),
        ("head ~/.netrc 2>/dev/null".into(), Some("~/.netrc")),
        ("cat ~/.netrc".into(), Some("~/.netrc")),
        (path_arg(&probe), Some("~/.ssh")),
        (
            format!("{} disposable-alias", path_arg(&ssh)),
            Some("~/.ssh"),
        ),
        (format!("{} disposable.example", path_arg(&ssh)), None),
        ("echo 'a note about ~/.ssh/config'".into(), None),
        ("grep -F '~/.ssh/config' /dev/null".into(), None),
        ("git commit -m 'a note about ~/.ssh/config'".into(), None),
        (
            "cat <<'EOF' > notes\na note about ~/.ssh/config\nEOF".into(),
            None,
        ),
    ];
    for (command, place) in cases {
        let (task, transcript) = shell.finish_task(mode, &command, false);
        let expected = place.filter(|_| mode != SandboxMode::Off).map(|place| {
            let mut line = format!("AFT's sandbox keeps {place} closed to this shell, so its files look as if they weren't there.");
            if !worker {
                line.push_str(" A program that needs them can run with escape_sandbox. Only the person can read the files themselves.");
            }
            line
        });
        assert_eq!(
            task.missed_login.map(|missed| missed.notice()),
            expected,
            "worker={worker} {mode}: {command}\n{transcript}"
        );
        assert!(
            !transcript.contains("closed to this shell"),
            "the notice leaked into saved output: {transcript}"
        );
    }
}
