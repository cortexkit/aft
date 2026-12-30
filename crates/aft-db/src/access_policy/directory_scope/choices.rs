use super::*;

const MAX_CHOICES: usize = 8;

/// List eligible ancestors under one helper permit and one deadline. The
/// ordinary single suggestion remains usable if the extra probes time out.
pub fn file_folder_choices(
    file: &AccessGrant,
    suggested: &AccessGrant,
) -> Option<(Vec<PathBuf>, bool)> {
    if file.kind != GrantKind::File || suggested.kind != GrantKind::Subtree {
        return None;
    }
    let suggested = suggested.path.clone();
    let deadline = Instant::now() + directory_scope_probe_budget();
    let permit = DIRECTORY_SCOPE_PROBE_LIMITER.acquire_until(deadline)?;
    let choices = crate::bounded_io::run(&file.path, Some(deadline), move |file| {
        let _permit = permit;
        if aft_base::network_share::outside_allowance(&file)
            || aft_base::path_resolution::differs_per_process(&file)
        {
            return Ok(None);
        }
        let Some(home) = scope_home() else {
            return Ok(None);
        };
        let paths = collect_paths(file.parent(), &suggested, &home, |path| {
            if Instant::now() >= deadline {
                return Err("directory probe timed out");
            }
            eligible_as_shown(path, &home)
        });
        Ok(paths.map(|paths| {
            // The suggested repository may itself be the file's parent.
            let project = file.parent() != Some(&suggested)
                || std::fs::symlink_metadata(suggested.join(".git"))
                    .is_ok_and(|entry| entry.is_dir() || entry.is_file());
            (paths, project)
        }))
    })
    .ok()??;
    (Instant::now() < deadline).then_some(choices)
}

fn collect_paths(
    parent: Option<&Path>,
    suggested: &Path,
    home: &Path,
    mut eligible: impl FnMut(&Path) -> DirectoryScopeAnswer,
) -> Option<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for ancestor in parent?.ancestors() {
        if home.starts_with(ancestor) || ancestor.parent().is_none() {
            break;
        }
        if eligible(ancestor).ok()? {
            paths.push(ancestor.to_path_buf());
            if paths.len() > MAX_CHOICES {
                // Keep the first folder and the suggestion; make room for
                // the new widest folder by dropping the next narrowest.
                let remove = if paths[1] == suggested { 2 } else { 1 };
                paths.remove(remove);
            }
        }
    }
    (paths.len() >= 2 && paths.iter().any(|path| path == suggested)).then_some(paths)
}

fn eligible_as_shown(path: &Path, home: &Path) -> DirectoryScopeAnswer {
    // Eligibility takes canonical paths. Don't offer a link as if its text
    // were a folder, or save a link's new target after the answer comes back.
    let resolved =
        aft_base::policy_path::try_policy_path(path).map_err(|_| "directory identity unknown")?;
    if resolved != path
        || home.starts_with(&resolved)
        || !std::fs::metadata(&resolved).is_ok_and(|entry| entry.is_dir())
    {
        return Ok(false);
    }
    probe_directory_scope_at_home(&resolved, home, directory_is_root_alias)
}

/// Resolve the chosen folder again without reusing any eligibility result
/// from the filing. An unavailable probe or a path that changed cannot be saved.
pub fn recheck_folder_choice(folder: &Path) -> bool {
    let deadline = Instant::now() + directory_scope_probe_budget();
    let Some(permit) = DIRECTORY_SCOPE_PROBE_LIMITER.acquire_until(deadline) else {
        return false;
    };
    let checked = crate::bounded_io::run(folder, Some(deadline), move |folder| {
        let _permit = permit;
        Ok(scope_home().is_some_and(|home| eligible_as_shown(&folder, &home) == Ok(true)))
    });
    matches!(checked, Ok(true)) && Instant::now() < deadline
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn folder_choice_ancestors_obey_home_bound_and_keep_the_suggestion() {
        let home = Path::new("/home/alice");
        let cases: &[(&str, &str, &[&str])] = &[
            (
                "/home/alice/Work/Projects/repo/src/y.rs",
                "/home/alice/Work/Projects/repo",
                &[
                    "/home/alice/Work/Projects/repo/src",
                    "/home/alice/Work/Projects/repo",
                    "/home/alice/Work/Projects",
                    "/home/alice/Work",
                ],
            ),
            ("/home/alice/Work/y.rs", "/home/alice/Work", &[]),
            ("/home/alice/y.rs", "/home/alice", &[]),
            // A repository at home is never offered. The file's own folder
            // is still a valid suggestion when the home repository is skipped.
            ("/home/alice/Work/src/y.rs", "/home/alice", &[]),
            (
                "/home/alice/Work/src/y.rs",
                "/home/alice/Work/src",
                &["/home/alice/Work/src", "/home/alice/Work"],
            ),
            (
                "/data/jobs/team/src/y.rs",
                "/data/jobs/team",
                &["/data/jobs/team/src", "/data/jobs/team", "/data/jobs"],
            ),
            (
                "/home/alice/a/b/c/d/e/f/g/h/i/j/k/y.rs",
                "/home/alice/a/b/c/d/e/f/g/h/i/j",
                &[
                    "/home/alice/a/b/c/d/e/f/g/h/i/j/k",
                    "/home/alice/a/b/c/d/e/f/g/h/i/j",
                    "/home/alice/a/b/c/d/e/f",
                    "/home/alice/a/b/c/d/e",
                    "/home/alice/a/b/c/d",
                    "/home/alice/a/b/c",
                    "/home/alice/a/b",
                    "/home/alice/a",
                ],
            ),
        ];
        for &(file, suggested, expected) in cases {
            let actual = collect_paths(
                Path::new(file).parent(),
                Path::new(suggested),
                home,
                |dir| {
                    // In the outside-home case, only the eligibility check can
                    // exclude a root-level folder rather than the home boundary.
                    Ok(dir.parent().and_then(Path::parent).is_some())
                },
            );
            let expected: Vec<_> = expected.iter().map(PathBuf::from).collect();
            assert_eq!(
                actual,
                (!expected.is_empty()).then_some(expected),
                "{file} suggested {suggested}"
            );
        }
    }

    #[test]
    fn folder_choice_drops_a_partial_list_on_probe_error() {
        let base = std::env::current_dir().unwrap();
        let home = base.join("home");
        let parent = home.join("work/repo/src");
        let suggested = parent.parent().unwrap();
        assert_eq!(
            collect_paths(Some(&parent), suggested, &home, |path| {
                if path == home.join("work") {
                    Err("probe timed out")
                } else {
                    Ok(true)
                }
            }),
            None
        );
    }

    #[cfg(windows)]
    #[test]
    fn folder_choice_windows_drive_and_share_never_offer_the_volume() {
        for (file, home, wide, narrow) in [
            (
                r"C:\Users\Alice\Work\Repo\x.rs",
                r"C:\Users\Alice",
                r"C:\Users\Alice\Work",
                r"C:\Users\Alice\Work\Repo",
            ),
            (
                r"\\server\share\Users\Work\Repo\x.rs",
                r"C:\Users\Alice",
                r"\\server\share\Users\Work",
                r"\\server\share\Users\Work\Repo",
            ),
        ] {
            let actual = collect_paths(
                Path::new(file).parent(),
                Path::new(wide),
                Path::new(home),
                |path| Ok(path.parent().and_then(Path::parent).is_some()),
            );
            assert_eq!(
                actual,
                Some(vec![PathBuf::from(narrow), PathBuf::from(wide)])
            );
        }
    }
}
