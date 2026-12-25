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
    let shell = Shell::new(root, worker);
    let notice = NOTICE.replace("{program}", "gh");
    for mode in LEVELS {
        let label = format!("worker={worker} {mode}");
        std::fs::write(&hosts, "github.com:\n    oauth_token: disposable\n").unwrap();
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
