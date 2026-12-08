use super::{SandboxMode, checked, isolated, launch::Shell};
use std::os::unix::fs::PermissionsExt;
use std::{fs, process::Command};

#[test]
#[ignore = "run in the native sandbox acceptance CI lanes"]
fn role_matrix_strict_root_listing() {
    isolated(
        "root_listing::role_matrix_strict_root_listing",
        false,
        |root| {
            let mut results = Vec::new();
            for (role, worker) in [("head", false), ("worker", true)] {
                for (layout, git) in [("plain", true), ("no-git", false)] {
                    let fixture = root.join(format!("{role}-{layout}"));
                    let project = fixture.join("project");
                    fs::create_dir_all(project.join("sub")).unwrap();
                    fs::write(project.join("a.txt"), "project file\n").unwrap();
                    if git {
                        checked(
                            Command::new("git")
                                .current_dir(&project)
                                .args(["init", "-q"]),
                        );
                        fs::create_dir_all(project.join(".git/hooks")).unwrap();
                        let hook = project.join(".git/hooks/pre-commit");
                        fs::write(&hook, "#!/bin/sh\necho 'PROBE hook executed'\n").unwrap();
                        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
                    }

                    let transcript = Shell::new(&fixture, worker).run_task(
                        SandboxMode::Strict,
                        "test \"$(cat a.txt)\" = 'project file' && ls -d . && ls sub || exit 1
                     if ls .; then echo 'PROBE root listed'; fi
                     if test -d .git/hooks; then
                         if ls .git/hooks; then echo 'PROBE hooks listed'; fi
                         if cat .git/hooks/pre-commit >/dev/null; then echo 'PROBE hook read'; fi
                         .git/hooks/pre-commit
                     else
                         printf 'new file' > fresh && test \"$(cat fresh)\" = 'new file' || exit 2
                     fi
                     exit 0",
                        false,
                        None,
                    );
                    assert!(
                        transcript.contains("sandbox-launch: profile=strict "),
                        "{transcript}"
                    );
                    assert_eq!(
                        transcript.contains("PROBE hook read"),
                        git && worker,
                        "{transcript}"
                    );
                    assert_eq!(
                        transcript.contains("PROBE hook executed"),
                        git && worker,
                        "{transcript}"
                    );
                    if git {
                        assert!(transcript.contains("PROBE hooks listed"), "{transcript}");
                        let masked = !worker && transcript.contains("backend=bwrap+landlock");
                        assert_eq!(
                            transcript.lines().any(|line| line == "pre-commit"),
                            !masked,
                            "{transcript}"
                        );
                    }
                    let listed = transcript.lines().any(|line| line == "a.txt")
                        && transcript.contains("PROBE root listed");
                    eprintln!("{role} {layout}: listed={listed}\n{transcript}");
                    results.push((role, layout, listed));
                }
            }
            assert!(results.iter().all(|(_, _, listed)| *listed), "{results:?}");
        },
    );
}

#[test]
#[ignore = "run in the native sandbox acceptance CI lanes"]
fn role_matrix_strict_root_listing_keeps_other_denies() {
    isolated(
        "root_listing::role_matrix_strict_root_listing_keeps_other_denies",
        false,
        |root| {
            let project = root.join("project");
            let shell = Shell::new(root, false);
            checked(
                Command::new("git")
                    .current_dir(&project)
                    .args(["init", "-q"]),
            );
            let credential = project.join(".env");
            fs::write(&credential, "fake credential contents\n").unwrap();
            shell.deny_read(credential);
            let transcript = shell.run_task(
                SandboxMode::Strict,
                "if ls .; then echo 'PROBE root listed'; fi\ncat .env || true",
                false,
                None,
            );
            assert!(
                transcript.contains("sandbox-launch: profile=strict "),
                "{transcript}"
            );
            assert!(
                transcript.contains("ls: cannot open directory '.': Permission denied"),
                "{transcript}"
            );
            assert!(
                !transcript.contains("PROBE root listed")
                    && !transcript.contains("fake credential contents"),
                "{transcript}"
            );
        },
    );
}
