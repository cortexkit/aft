use super::replace_folders;
use std::path::PathBuf;

#[test]
fn a_changed_registry_path_replaces_only_its_own_folders() {
    let folder = |name: &str| PathBuf::from(name);
    let path = std::env::join_paths(["shims", "Windows", "Old", "extra"]).unwrap();
    let before = ["Windows", "Old"].map(folder);
    let now = ["WINDOWS/", "New", "extra", "New"].map(folder);
    let changed = replace_folders(&path, &before, &now).unwrap();
    assert_eq!(
        std::env::split_paths(&changed).collect::<Vec<_>>(),
        ["shims", "Windows", "extra", "New"].map(folder)
    );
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
