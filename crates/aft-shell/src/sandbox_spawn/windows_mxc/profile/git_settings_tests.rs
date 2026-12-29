use super::{add, settings_files};
use crate::sandbox_profile::SandboxProfile;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// Git with a home folder of its own, as a person's computer has it.
fn git(home: &Path, root: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .env("HOME", home)
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("GIT_CONFIG_GLOBAL")
        .output()
        .unwrap()
}

fn repository(home: &Path, root: &Path) {
    fs::create_dir_all(root).unwrap();
    assert!(git(home, root, &["init", "-q"]).status.success());
}

/// The resolved path as Git takes it, without Windows' verbatim prefix.
fn plain(path: &Path) -> PathBuf {
    unprefixed(&path.canonicalize().unwrap())
}

fn unprefixed(path: &Path) -> PathBuf {
    #[cfg(windows)]
    return aft_base::windows_path::normalize_windows_path(path);
    #[cfg(not(windows))]
    path.to_path_buf()
}

/// The profile's own resolved paths keep the verbatim prefix; the launcher
/// removes it from its request.
fn has(paths: &[PathBuf], path: &Path) -> bool {
    paths.iter().any(|listed| unprefixed(listed) == path)
}

/// Git spells the paths with `/` also on Windows.
fn slashes(path: &Path) -> String {
    path.to_str().unwrap().replace('\\', "/")
}

fn profile(temp: &Path) -> SandboxProfile {
    let none = Vec::new;
    SandboxProfile::build(
        none(),
        none(),
        none(),
        none(),
        none(),
        none(),
        none(),
        temp.to_path_buf(),
    )
    .unwrap()
}

#[test]
fn mxc_profile_git_settings_name_every_file_that_git_reads_in_the_home_folder() {
    let fixture = tempfile::tempdir().unwrap();
    let base = plain(fixture.path());
    let (home, root) = (base.join("Jörg Müller"), base.join("Projekt Äpfel & Öl"));
    fs::create_dir_all(home.join(".config/git")).unwrap();
    repository(&home, &root);
    let work = base.join("work.gitconfig");
    fs::write(&work, "[user]\n\temail = work@example.invalid\n").unwrap();
    // Git opens an included file without settings, and doesn't list it.
    fs::write(home.join("empty.gitconfig"), "# nothing yet\n").unwrap();
    for name in ["here.gitconfig", "elsewhere.gitconfig"] {
        fs::write(home.join(name), "[user]\n\tname = t\n").unwrap();
    }
    fs::write(
        home.join(".gitconfig"),
        format!(
            "[include]\n\tpath = {}\n\tpath = ~/empty.gitconfig\n\
             [includeIf \"gitdir:{}/**\"]\n\tpath = here.gitconfig\n\
             [includeIf \"gitdir:{}/**\"]\n\tpath = elsewhere.gitconfig\n\
             [core]\n\texcludesFile = ~/my-ignore\n",
            slashes(&work),
            slashes(&root),
            slashes(&base.join("other project")),
        ),
    )
    .unwrap();

    let files = settings_files(&|args| Some(git(&home, &root, args)));

    for expected in [
        home.join(".gitconfig"),
        home.join("my-ignore"),
        home.join("empty.gitconfig"),
        home.join("here.gitconfig"),
        home.join(".config/git/config"),
        home.join(".config/git/ignore"),
        home.join(".config/git/attributes"),
        work,
    ] {
        let expected = slashes(&expected);
        assert!(
            files.iter().any(|path| slashes(path) == expected),
            "{expected} is missing in {:?}",
            files
        );
    }
    let elsewhere = slashes(&home.join("elsewhere.gitconfig"));
    assert!(
        files.iter().all(|path| slashes(path) != elsewhere),
        "its condition doesn't hold here"
    );
    // Git's own password file lies beside its settings.
    assert!(files
        .iter()
        .all(|path| !slashes(path).ends_with("credentials") && !path.is_dir()));
}

#[test]
fn mxc_profile_git_settings_survive_a_git_that_answers_nothing() {
    assert!(settings_files(&|_| None).is_empty());
}

#[test]
fn mxc_profile_git_settings_survive_an_include_of_an_unknown_account() {
    let fixture = tempfile::tempdir().unwrap();
    let home = plain(fixture.path());
    fs::write(home.join("empty.gitconfig"), "").unwrap();
    fs::write(
        home.join(".gitconfig"),
        "[include]\n\tpath = empty.gitconfig\n\
         [includeIf \"gitdir:/nowhere/**\"]\n\tpath = ~no-such-account/settings\n",
    )
    .unwrap();
    let files = settings_files(&|args| Some(git(&home, &home, args)));
    let expected = slashes(&home.join("empty.gitconfig"));
    assert!(
        files.iter().any(|path| slashes(path) == expected),
        "{files:?}"
    );
}

#[test]
fn mxc_profile_git_settings_can_lie_in_a_file_of_the_persons_choice() {
    let fixture = tempfile::tempdir().unwrap();
    let home = plain(fixture.path());
    let global = home.join("dotfiles/settings");
    fs::create_dir(home.join("dotfiles")).unwrap();
    fs::write(&global, "[core]\n\tattributesFile = ~/my-attributes\n").unwrap();
    let files = settings_files(&|args| {
        Command::new("git")
            .arg("-C")
            .arg(&home)
            .args(args)
            .env("HOME", &home)
            .env("GIT_CONFIG_GLOBAL", &global)
            .output()
            .ok()
    });
    for expected in [global.clone(), home.join("my-attributes")] {
        let expected = slashes(&expected);
        assert!(
            files.iter().any(|path| slashes(path) == expected),
            "{expected} is missing in {files:?}"
        );
    }
}

#[test]
fn mxc_profile_git_settings_are_found_before_there_is_a_repository() {
    let fixture = tempfile::tempdir().unwrap();
    let home = plain(fixture.path());
    let folder = home.join("new project");
    fs::create_dir(&folder).unwrap();
    fs::write(home.join(".gitconfig"), "").unwrap();
    let files = settings_files(&|args| Some(git(&home, &folder, args)));
    let expected = slashes(&home.join(".gitconfig"));
    assert!(
        files.iter().any(|path| slashes(path) == expected),
        "{files:?}"
    );
}

#[test]
fn mxc_profile_makes_the_worktree_settings_readable_once_git_asks_for_them() {
    let fixture = tempfile::tempdir().unwrap();
    let base = plain(fixture.path());
    let root = base.join("project");
    repository(&base, &root);
    let own = root.join(".git/config.worktree");
    let build = || {
        let mut profile = profile(&base);
        add(&mut profile, &root, std::slice::from_ref(&root), true).unwrap();
        profile
    };

    let before = build();
    assert!(has(&before.write_deny, &own));
    assert!(!own.exists(), "Git doesn't read the file yet");

    let set = |value| {
        let args = ["config", "extensions.worktreeConfig", value];
        assert!(git(&base, &root, &args).status.success());
    };
    for off in ["false", "0"] {
        set(off);
        build();
        assert!(!own.exists(), "{off}");
    }
    // Any other number means true to Git, like the word.
    set("2");
    build();
    assert!(own.exists());
    fs::remove_file(&own).unwrap();
    set("true");
    let after = build();
    assert_eq!(fs::read(&own).unwrap(), b"");
    assert!(has(&after.write_deny, &own));
    assert!(has(&after.data_policy.read_allow, &own));

    fs::write(&own, "[core]\n\tsparseCheckout = true\n").unwrap();
    build();
    assert_ne!(fs::read(&own).unwrap(), b"", "a person's file stays");
}

#[test]
fn mxc_profile_lets_a_linked_checkout_look_up_the_shared_head() {
    let fixture = tempfile::tempdir().unwrap();
    let base = plain(fixture.path());
    let (main, linked) = (base.join("main"), base.join("linked"));
    repository(&base, &main);
    for args in [
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "-qm",
            "first",
            "--allow-empty",
        ][..],
        &["worktree", "add", "-qb", "task", "../linked"],
    ] {
        assert!(git(&base, &main, args).status.success());
    }
    let mut profile = profile(&base);
    let roots: Vec<PathBuf> = vec![linked.clone()];
    add(&mut profile, &linked, &roots, true).unwrap();
    let head = main.join(".git/HEAD");
    assert!(has(&profile.data_policy.read_allow, &head));
    assert!(!has(&profile.data_policy.write_allow, &head));
    assert!(has(&profile.data_policy.deny, &main));
}
