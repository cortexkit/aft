use super::{fill_in_profile, replace_folders};
use std::path::PathBuf;

/// `path` after the registry changed from `before` to `now`, with `:` between
/// the folders.
fn replaced(path: &str, before: &str, now: &str) -> String {
    let folders = |text: &str| text.split(':').map(PathBuf::from).collect::<Vec<_>>();
    let path = std::env::join_paths(folders(path)).unwrap();
    let changed = replace_folders(&path, &folders(before), &folders(now)).unwrap();
    std::env::split_paths(&changed)
        .map(|folder| folder.to_str().unwrap().to_owned())
        .collect::<Vec<_>>()
        .join(":")
}

#[test]
fn a_changed_registry_path_replaces_only_its_own_folders() {
    assert_eq!(
        replaced(
            "shims:Windows:Old:extra",
            "Windows:Old",
            "WINDOWS/:New:extra:New"
        ),
        "shims:Windows:New:extra"
    );
}

/// The first folder with a program of a name wins, so the order counts.
#[test]
fn a_new_or_moved_folder_gets_its_place_of_the_registry() {
    for (before, now, expected) in [
        // An installer that puts itself first, in the middle, or last.
        ("A:B", "New:A:B", "shims:New:A:B:extra"),
        ("A:B", "A:New:B", "shims:A:New:B:extra"),
        ("A:B", "A:B:New", "shims:A:B:New:extra"),
        ("A:B", "B:A", "shims:B:A:extra"),
        ("A:B", "B:New:A", "shims:B:New:A:extra"),
        ("A:B", "New", "shims:New:extra"),
        ("A:B", "A:B", "shims:A:B:extra"),
    ] {
        assert_eq!(replaced("shims:A:B:extra", before, now), expected, "{now}");
    }
    // At AFT's start nothing is known of before. Only missing folders are added.
    assert_eq!(
        replaced("shims:A:B", "", "A:Git:b:Last"),
        "shims:A:Git:B:Last"
    );
    // What started AFT put `B` first. A new folder doesn't change that.
    assert_eq!(replaced("B:shims:A", "A:B", "A:B:New"), "B:shims:A:New");
}

#[cfg(windows)]
#[test]
fn the_registry_path_is_read_with_its_variables_filled_in() {
    let read = super::windows::RegistryPath::read().unwrap();
    let text = format!("{read:?}").to_lowercase();
    assert!(text.contains("system32"), "{text}");
    assert!(!text.contains("%systemroot%"), "{text}");
}

#[cfg(unix)]
mod start_files {
    use super::super::{reread, Source, StartFiles};
    use crate::effective_path::tests::{write_executable_shim, EnvVarGuard};
    use std::ffi::{OsStr, OsString};
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn every_usual_start_file_of_the_shell_counts() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let zdotdir = dir.path().join("zdotdir");
        let config = dir.path().join("config");
        for (shell, moved, files) in [
            (
                "/bin/zsh",
                false,
                [".zshrc", ".zshenv", ".config/zsh/.zprofile"],
            ),
            ("/bin/bash", false, [".bashrc", ".bash_profile", ".profile"]),
            (
                "/usr/bin/fish",
                false,
                [
                    ".config/fish/config.fish",
                    ".config/fish/conf.d/tools.fish",
                    ".config/fish/fish_variables",
                ],
            ),
            (
                "/bin/zsh",
                true,
                ["../zdotdir/.zshrc", "../config/zsh/.zshrc", ".zshenv"],
            ),
        ] {
            let start = StartFiles::with_environment(Path::new(shell), |name| match name {
                "HOME" => Some(home.clone().into()),
                "ZDOTDIR" if moved => Some(zdotdir.clone().into()),
                "XDG_CONFIG_HOME" if moved => Some(config.clone().into()),
                _ => None,
            });
            for file in files {
                let mut seen = start.stamp();
                assert_eq!(seen, start.stamp());
                for text in ["one", "longer"] {
                    write(&home.join(file), text);
                    let now = start.stamp();
                    assert_ne!(now, seen, "{shell}: {file}");
                    seen = now;
                }
                std::fs::remove_file(home.join(file)).unwrap();
                assert_ne!(start.stamp(), seen, "{shell}: {file} removed");
            }
        }
        let system = format!(
            "{:?}",
            StartFiles::with_environment(Path::new("/bin/zsh"), |_| None).stamp()
        );
        for file in [
            "/etc/paths",
            "/etc/paths.d",
            "/etc/profile",
            "/etc/environment",
        ] {
            assert!(system.contains(&format!("{file:?}")), "{system}");
        }
    }

    #[test]
    fn the_path_is_read_again_only_after_a_change_and_a_failed_read_keeps_the_old_one() {
        let _lock = crate::test_env::process_env_lock();
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let shell = dir.path().join("bash");
        let reads = dir.path().join("reads");
        let bashrc = home.join(".bashrc");
        write(&bashrc, "PATH=\"$PATH:/first/tools\"\n");
        write_executable_shim(
            &shell,
            &format!(
                "#!/bin/sh\nprintf x >> '{}'\n. '{}'\neval \"$2\"\n",
                reads.display(),
                bashrc.display()
            ),
        );
        let _candidates =
            EnvVarGuard::set("AFT_TEST_LOGIN_SHELL_CANDIDATES", shell.to_str().unwrap());
        let _path = EnvVarGuard::set("PATH", "/usr/bin:/bin:/first/tools");
        let files = StartFiles::with_environment(&shell, |name| {
            (name == "HOME").then(|| home.clone().into())
        });
        let mut source = Source {
            seen: files.stamp(),
            files,
            inherited: "/usr/bin:/removed/shims:/bin".into(),
            cache_path: dir.path().join("effective-path.json"),
        };
        let count = || std::fs::read_to_string(&reads).unwrap_or_default().len();

        assert_eq!(reread(&mut source), None);
        assert_eq!(count(), 0, "nothing changed, so no shell runs");

        write(&bashrc, "PATH=\"$PATH:/second/tools/longer\"\n");
        let path = reread(&mut source).expect("the changed file is read");
        let folders: Vec<PathBuf> = std::env::split_paths(&path).collect();
        assert_eq!(
            folders[..3],
            ["/usr/bin", "/bin", "/second/tools/longer"].map(PathBuf::from)
        );
        // The folder of the first read is gone with its line.
        assert!(!folders.contains(&PathBuf::from("/first/tools")));
        assert_eq!(count(), 1);
        assert!(source.cache_path.exists());

        for broken in ["exit 1\n", "PATH=\n"] {
            let before = count();
            write(&bashrc, broken);
            assert_eq!(reread(&mut source), None, "{broken}");
            assert_eq!(count(), before + 1);
            // A failure isn't repeated until the next change.
            assert_eq!(reread(&mut source), None);
            assert_eq!(count(), before + 1);
        }
    }

    #[test]
    fn a_hanging_start_file_gives_no_path_within_the_time_limit() {
        let _lock = crate::test_env::process_env_lock();
        let dir = tempfile::tempdir().unwrap();
        let shell = dir.path().join("bash");
        write_executable_shim(&shell, "#!/bin/sh\nsleep 60\n");
        let _candidates =
            EnvVarGuard::set("AFT_TEST_LOGIN_SHELL_CANDIDATES", shell.to_str().unwrap());
        let source = Source {
            files: StartFiles::with_environment(&shell, |_| None),
            seen: Vec::new(),
            inherited: OsString::new(),
            cache_path: dir.path().join("effective-path.json"),
        };
        let started = std::time::Instant::now();
        let read = source.read_from(OsStr::new("/usr/bin"), &[], Duration::from_millis(200));
        assert_eq!(read, None);
        assert!(started.elapsed() < Duration::from_secs(30));
        assert!(!source.cache_path.exists());
    }
}

#[test]
fn the_profile_folder_is_filled_in_when_no_variable_names_it() {
    let fill = |path: &str, profile: Option<&str>| {
        fill_in_profile(path.into(), || profile.map(Into::into))
            .into_string()
            .unwrap()
    };
    let apps = r"\AppData\Local\Microsoft\WindowsApps";
    let path = format!(r"C:\Tools;%USERPROFILE%{apps};%UserProfile%\bin");
    let person = Some(r"C:\Users\Ayşe");
    assert_eq!(
        fill(&path, person),
        format!(r"C:\Tools;C:\Users\Ayşe{apps};C:\Users\Ayşe\bin")
    );
    assert_eq!(fill(&path, None), path);
    let other = r"C:\Tools;%SystemRoot%\system32";
    assert_eq!(fill(other, person), other);
}
