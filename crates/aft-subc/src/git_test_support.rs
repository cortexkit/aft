//! Git commands for test fixtures that never read user, system or
//! command-scope Git config.
//!
//! Some tests point the process-wide `HOME`/`XDG_CONFIG_HOME` at a temporary
//! folder holding a `.gitconfig`, then delete it. A fixture `git` spawned by a
//! parallel test in that window inherits the temporary `HOME`; if the file
//! disappears after git checked it exists but before git opened it, git exits
//! with "unknown error occurred while reading the configuration files".
//! Fixture git therefore reads no global or system config at all, so the
//! process environment of other tests cannot reach it. Commits made through
//! these commands must pass their own `user.name`/`user.email`.

use std::process::Command;

/// A `git` command isolated from global, system and inherited command-scope
/// config. It starts no automatic maintenance: that goes on in the background
/// and can remove the folder of a worktree that the next command is adding.
pub fn git_command() -> Command {
    let mut command = Command::new("git");
    isolate_git_config(&mut command).args(["-c", "gc.auto=0", "-c", "maintenance.auto=false"]);
    command
}

/// Applies the same isolation to an already built `git` command. Only the
/// child's environment changes; the test process environment is untouched.
pub(crate) fn isolate_git_config(command: &mut Command) -> &mut Command {
    // Global and system config point at an empty file (`/dev/null`, or an
    // empty temporary file on Windows), and config passed down through
    // `git -c` or `GIT_CONFIG_COUNT` by the process running the tests is
    // dropped.
    command
        .envs(crate::test_env::hermetic_git_env())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_CONFIG_COUNT")
}

#[test]
fn fixture_git_ignores_home_system_and_command_scope_config() {
    let home = tempfile::tempdir().unwrap();
    let system = home.path().join("system.gitconfig");
    std::fs::write(
        home.path().join(".gitconfig"),
        "[fixture]\nfromHome = yes\n",
    )
    .unwrap();
    std::fs::write(&system, "[fixture]\nfromSystem = yes\n").unwrap();

    let read_config = |isolated| {
        let mut git = git_command();
        git.current_dir(home.path())
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env("XDG_CONFIG_HOME", home.path())
            .env_remove("GIT_CONFIG")
            .env_remove("GIT_CONFIG_GLOBAL")
            .env_remove("GIT_CONFIG_NOSYSTEM")
            .env("GIT_CONFIG_SYSTEM", &system)
            .env("GIT_CONFIG_PARAMETERS", "'fixture.fromParameters=yes'")
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "fixture.fromCount")
            .env("GIT_CONFIG_VALUE_0", "yes");
        if isolated {
            isolate_git_config(&mut git);
        }
        let output = git.args(["config", "--list"]).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8_lossy(&output.stdout).into_owned()
    };

    let control = read_config(false);
    let isolated = read_config(true);
    for key in ["fromhome", "fromsystem", "fromparameters", "fromcount"] {
        let entry = format!("fixture.{key}=yes");
        assert!(control.lines().any(|line| line == entry), "{control}");
        assert!(!isolated.lines().any(|line| line == entry), "{isolated}");
    }
}
