use super::{checked, isolated, launch::Shell, SandboxMode};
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
                        fs::write(project.join(".git/hooks/pre-commit"), "hook contents\n")
                            .unwrap();
                    }

                    let transcript = Shell::new(&fixture, worker).run_task(
                        SandboxMode::Strict,
                        "test \"$(cat a.txt)\" = 'project file' && ls -d . && ls sub || exit 1
                     if ls .; then echo 'PROBE root listed'; fi
                     if test -d .git/hooks; then
                         if cat .git/hooks/pre-commit; then echo 'PROBE hook read'; fi
                     fi",
                        false,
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
