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
    eligible_as_shown_with(path, home, directory_is_root_alias)
}

pub(super) fn eligible_as_shown_with(
    path: &Path,
    home: &Path,
    root_alias_check: impl Fn(&Path, &Path) -> Option<bool>,
) -> DirectoryScopeAnswer {
    use std::io::ErrorKind::NotFound;

    // Eligibility takes canonical paths. Don't offer a link as if its text
    // were a folder, or save a link's new target after the answer comes back.
    let resolved =
        aft_base::policy_path::try_policy_path(path).map_err(|_| "directory identity unknown")?;
    if !aft_base::policy_path::advertised_matches_resolved(path, &resolved)
        || home.starts_with(&resolved)
    {
        return Ok(false);
    }
    match std::fs::symlink_metadata(path) {
        Ok(entry) if entry.is_dir() => {
            probe_directory_scope_at_home(&resolved, home, root_alias_check)
        }
        Ok(_) => Ok(false),
        Err(error) if error.kind() == NotFound => {
            if resolved.as_os_str() != path.as_os_str() {
                return Ok(false);
            }
            for ancestor in path.ancestors().skip(1) {
                // A dangling link is an entry, not a missing path component.
                match std::fs::symlink_metadata(ancestor) {
                    Ok(entry) if entry.is_dir() => {
                        return missing_directory_is_narrow(path, home, ancestor, root_alias_check);
                    }
                    Ok(_) => return Ok(false),
                    Err(error) if error.kind() == NotFound => {}
                    Err(_) => return Err("directory metadata unavailable"),
                }
            }
            Err("existing directory ancestor unknown")
        }
        Err(_) => Err("directory metadata unavailable"),
    }
}

fn missing_directory_is_narrow(
    path: &Path,
    home: &Path,
    ancestor: &Path,
    root_alias_check: impl Fn(&Path, &Path) -> Option<bool>,
) -> DirectoryScopeAnswer {
    let resolved = aft_base::policy_path::try_policy_path(ancestor)
        .map_err(|_| "directory ancestor identity unknown")?;
    if resolved.as_os_str() != ancestor.as_os_str()
        || aft_base::path_identity::directory_is_system_tree(ancestor)
    {
        return Ok(false);
    }
    if aft_base::network_share::withheld(home)
        || !std::fs::metadata(home).is_ok_and(|entry| entry.is_dir())
    {
        return Err("home identity unknown");
    }
    // Measure breadth at the offered path, not at the existing ancestor:
    // home and volume-level folders may contain eligible missing children.
    let (volume, _) = crate::volume::volume_anchor(ancestor).ok_or("volume identity unknown")?;
    let volume =
        aft_base::policy_path::try_policy_path(&volume).map_err(|_| "volume identity unknown")?;
    if !directory_scope_is_narrow(path, home, &volume) {
        return Ok(false);
    }
    let root = ancestor.ancestors().last().unwrap_or(ancestor);
    if root_alias_check(ancestor, root).ok_or("root alias identity unknown or scan unavailable")?
        || (root != volume
            && root_alias_check(ancestor, &volume)
                .ok_or("volume alias identity unknown or scan unavailable")?)
    {
        return Ok(false);
    }
    Ok(true)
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
    fn missing_folder_scope_suggests_parent_unless_there_is_a_repository() {
        let sandbox = tempfile::tempdir().unwrap();
        let root = crate::policy_path::policy_path(sandbox.path());
        let home = root.join("home");
        std::fs::create_dir(&home).unwrap();
        let repo = home.join("papers");
        let parent = repo.join("letters/2026");
        let suggest = |path: &Path| head_folder_at_home(path, &home, |_, _| Some(false)).unwrap();

        assert_eq!(
            suggest(&parent),
            Some(parent.clone()),
            "all below home missing"
        );
        std::fs::create_dir(&repo).unwrap();
        assert_eq!(
            suggest(&parent),
            Some(parent.clone()),
            "some below home missing"
        );
        std::fs::create_dir(repo.join(".git")).unwrap();
        assert_eq!(suggest(&parent), Some(repo.clone()));
        assert_eq!(
            collect_paths(Some(&parent), &repo, &home, |path| {
                eligible_as_shown_with(path, &home, |_, _| Some(false))
            }),
            Some(vec![
                parent.clone(),
                parent.parent().unwrap().to_path_buf(),
                repo
            ])
        );

        let outside_home = root.join("other/letters");
        assert_eq!(suggest(&outside_home), Some(outside_home.clone()));
        assert_eq!(suggest(&home), None);
        let unknown_home = root.join("unknown-home");
        assert_eq!(
            eligible_as_shown_with(&outside_home, &unknown_home, |_, _| Some(false)),
            Err("home identity unknown")
        );
    }

    #[cfg(unix)]
    #[test]
    fn missing_folder_scope_refuses_links_and_system_trees() {
        use std::os::unix::fs::symlink;

        let sandbox = tempfile::tempdir().unwrap();
        let root = crate::policy_path::policy_path(sandbox.path());
        let home = root.join("home");
        std::fs::create_dir(&home).unwrap();
        let link = home.join("link");
        let real = home.join("real");
        symlink(&real, &link).unwrap();
        let eligible = |path: &Path| eligible_as_shown_with(path, &home, |_, _| Some(false));
        assert_eq!(eligible(&link), Ok(false), "dangling final component");
        assert_eq!(
            eligible(&link.join("missing")),
            Ok(false),
            "dangling ancestor"
        );
        std::fs::create_dir(&real).unwrap();
        assert_eq!(
            eligible(&link.join("missing")),
            Ok(false),
            "link in existing part"
        );

        let system = crate::policy_path::policy_path(Path::new("/etc"));
        let name = sandbox.path().file_name().unwrap();
        assert_eq!(eligible(&system.join(name)), Ok(false));
        assert_eq!(
            eligible_as_shown_with(&real.join("missing"), &home, |path, _| Some(path == real)),
            Ok(false),
            "existing ancestor is a root alias"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn missing_folder_scope_allows_second_level_but_not_root_level() {
        let sandbox = tempfile::tempdir().unwrap();
        let name = sandbox.path().file_name().unwrap();
        let home = crate::policy_path::policy_path(sandbox.path());
        let eligible = |path: &Path| eligible_as_shown_with(path, &home, |_, _| Some(false));
        let missing = Path::new("/tmp").join(name).with_extension("missing");
        assert_eq!(eligible(&missing), Ok(true));
        assert_eq!(eligible(&Path::new("/").join(name)), Ok(false));
    }

    #[cfg(unix)]
    #[test]
    fn folder_choice_recheck_allows_missing_or_real_folder_but_not_link() {
        use std::os::unix::fs::symlink;

        let sandbox = tempfile::tempdir().unwrap();
        let root = crate::policy_path::policy_path(sandbox.path());
        let folder = root.join("missing");
        // On a busy machine, one look at the disk can miss its time budget.
        let allowed = || (0..20).any(|_| recheck_folder_choice(&folder));
        assert!(allowed());
        std::fs::create_dir(&folder).unwrap();
        assert!(allowed());
        let target = root.join("target");
        std::fs::rename(&folder, &target).unwrap();
        symlink(&target, &folder).unwrap();
        assert!(!recheck_folder_choice(&folder));
    }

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
        for (file, home, volume, wide, narrow) in [
            (
                r"C:\Users\Alice\Work\Repo\x.rs",
                r"C:\Users\Alice",
                r"C:\",
                r"C:\Users\Alice\Work",
                r"C:\Users\Alice\Work\Repo",
            ),
            (
                r"\\server\share\Users\Work\Repo\x.rs",
                r"C:\Users\Alice",
                r"\\server\share\",
                r"\\server\share\Users\Work",
                r"\\server\share\Users\Work\Repo",
            ),
        ] {
            let actual = collect_paths(
                Path::new(file).parent(),
                Path::new(wide),
                Path::new(home),
                |path| {
                    Ok(directory_scope_is_narrow(
                        path,
                        Path::new(home),
                        Path::new(volume),
                    ))
                },
            );
            assert_eq!(
                actual,
                Some(vec![PathBuf::from(narrow), PathBuf::from(wide)])
            );
        }
    }
}
