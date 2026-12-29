//! Preserve the administrator-owner exception Git applies outside an AppContainer.

use aft_base::pinned_dir::{WindowsAdminMembership as Membership, WindowsFileOwner as Owner};
use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::io;
use std::path::Path;

#[cfg(windows)]
#[path = "git_safe_directory_windows.rs"]
mod windows;
#[cfg(windows)]
pub(crate) use windows::add;

const SAFE_DIRECTORY: &str = "safe.directory";

fn git_path(path: &Path) -> Option<String> {
    let path_text = path.to_str()?;
    if path_text.contains(['\0', '*'])
        || aft_base::network_share::share_in_text(path_text).is_some()
    {
        return None;
    }
    let dos = aft_base::windows_path::windows_consent_path_text(path_text)?;
    match dos.as_bytes() {
        [drive, b':', b'\\', ..] if drive.is_ascii_alphabetic() => Some(dos.replace('\\', "/")),
        _ => None,
    }
}

fn nearest_marker<T>(
    project_root: &Path,
    mut inspect: impl FnMut(&Path) -> io::Result<T>,
) -> Option<(&Path, T)> {
    git_path(project_root)?;
    for folder in project_root.ancestors() {
        match inspect(&folder.join(".git")) {
            Ok(marker) => return Some((folder, marker)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    None
}

// Match Git's read_gitfile_raw spelling, not a whitespace-trimmed path:
// spaces after the prefix can be part of a relative directory name.
fn gitfile_target(contents: &str) -> Option<&Path> {
    let target = contents
        .strip_prefix("gitdir: ")?
        .trim_end_matches(['\r', '\n']);
    (!target.is_empty() && !target.contains('\0')).then(|| Path::new(target))
}

struct Owners {
    worktree: Owner,
    git_dir: Owner,
    git_file: Option<Owner>,
}

fn safe_directory(worktree: &Path, membership: Membership, owners: Owners) -> Option<String> {
    // Git's setup.c::ensure_valid_ownership checks the worktree and Git
    // directory, plus the .git file when it points to the Git directory.
    // safe.directory bypasses all of those checks, so never add it if even
    // one of the checked paths would fail the host's ownership check.
    // One of them belonging to the administrators is enough to need it: a
    // `git init` from an elevated terminal leaves the folder to its person.
    let checked = [Some(owners.worktree), Some(owners.git_dir), owners.git_file];
    if membership == Membership::Neither
        || checked.contains(&Some(Owner::Other))
        || !checked.contains(&Some(Owner::Administrators))
    {
        return None;
    }
    git_path(worktree)
}

fn append_setting(environment: &mut BTreeMap<OsString, OsString>, worktree: &str) -> Option<()> {
    let mut numbered = HashMap::new();
    for (name, value) in environment.iter() {
        let Some(name) = name.to_str() else { continue };
        let upper = name.to_ascii_uppercase();
        if (upper == "GIT_CONFIG_COUNT"
            || upper.starts_with("GIT_CONFIG_KEY_")
            || upper.starts_with("GIT_CONFIG_VALUE_"))
            && numbered.insert(upper, (name, value)).is_some()
        {
            // Windows ignores name case. There is no unambiguous entry to update.
            return None;
        }
    }
    let get = |name: &str| numbered.get(name).map(|(_, value)| value.as_os_str());
    let count = crate::agent_child_env::git_config_count_with(numbered.len(), get)?;
    let mut already_set = false;
    for index in 0..count {
        let key = get(&format!("GIT_CONFIG_KEY_{index}"))?.to_str()?;
        if !valid_config_key(key) {
            return None;
        }
        if key.eq_ignore_ascii_case(SAFE_DIRECTORY) {
            let value = get(&format!("GIT_CONFIG_VALUE_{index}"))?;
            if value.is_empty() {
                already_set = false;
            } else if value == worktree {
                already_set = true;
            }
        }
    }
    if already_set {
        return Some(());
    }
    let key = format!("GIT_CONFIG_KEY_{count}");
    let value = format!("GIT_CONFIG_VALUE_{count}");
    if count + 1 >= i32::MAX as usize || get(&key).is_some() || get(&value).is_some() {
        return None;
    }
    let count_name = OsString::from(
        numbered
            .get("GIT_CONFIG_COUNT")
            .map_or("GIT_CONFIG_COUNT", |(name, _)| name),
    );
    environment.insert(count_name, (count + 1).to_string().into());
    environment.insert(key.into(), SAFE_DIRECTORY.into());
    environment.insert(value.into(), worktree.into());
    Some(())
}

fn valid_config_key(key: &str) -> bool {
    let Some((section, variable)) = key.split_once('.') else {
        return false;
    };
    let variable = variable.rsplit('.').next().unwrap_or_default();
    let key_char = |c: u8| c.is_ascii_alphanumeric() || c == b'-';
    !section.is_empty()
        && section.bytes().all(key_char)
        && variable
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphabetic)
        && variable.bytes().all(key_char)
        && !key.contains(['\0', '\n'])
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORKTREE: &str = "D:/Arbeit/Projekt Äpfel & Öl";

    fn env(entries: &[(&str, &str)]) -> BTreeMap<OsString, OsString> {
        entries
            .iter()
            .map(|&(key, value)| (key.into(), value.into()))
            .collect()
    }

    #[test]
    fn mxc_safe_directory_requires_the_right_owners_and_enabled_membership() {
        use Membership::{Current, Linked, Neither};
        use Owner::{Administrators as Admin, CurrentUser as User, Other};
        for (membership, worktree, git_dir, git_file, accepted) in [
            (Current, Admin, Admin, None, true),
            (Current, Admin, User, None, true),
            (Linked, Admin, Admin, None, true),
            (Neither, Admin, Admin, None, false),
            (Current, User, Admin, None, true),
            (Linked, User, User, Some(Admin), true),
            (Neither, User, Admin, None, false),
            (Current, User, User, None, false),
            (Current, Other, User, None, false),
            (Current, Admin, Other, None, false),
            (Linked, Admin, User, Some(Admin), true),
            (Linked, Admin, Admin, Some(User), true),
            (Linked, Admin, User, Some(Other), false),
            (Linked, Admin, Other, Some(User), false),
        ] {
            let owners = Owners {
                worktree,
                git_dir,
                git_file,
            };
            assert_eq!(
                safe_directory(
                    Path::new(r"\\?\d:\Arbeit\Projekt Äpfel & Öl"),
                    membership,
                    owners
                )
                .as_deref(),
                accepted.then_some(WORKTREE),
                "{membership:?}, {worktree:?}, {git_dir:?}, {git_file:?}"
            );
        }
    }

    #[test]
    fn mxc_safe_directory_uses_the_nearest_worktree_not_the_project_subfolder() {
        let parent = Path::new("D:/Arbeit");
        let checkout = parent.join("Projekt Äpfel & Öl");
        let project = checkout.join("src").join("inner");
        let (found, gitfile) = nearest_marker(&project, |path| {
            if path == checkout.join(".git") {
                Ok("gitdir: D:/Arbeit/main/.git/worktrees/Äpfel & Öl\r\n")
            } else if path == parent.join(".git") {
                panic!("searched past the nearest marker");
            } else {
                Err(io::ErrorKind::NotFound.into())
            }
        })
        .unwrap();
        assert_eq!(
            gitfile_target(gitfile),
            Some(Path::new("D:/Arbeit/main/.git/worktrees/Äpfel & Öl"))
        );
        assert_eq!(
            gitfile_target("gitdir: ../main/.git/worktrees/Äpfel & Öl\n"),
            Some(Path::new("../main/.git/worktrees/Äpfel & Öl"))
        );
        assert_eq!(gitfile_target("gitdir: \r\n"), None);
        assert_eq!(git_path(found).as_deref(), Some(WORKTREE));
    }

    #[test]
    fn mxc_safe_directory_does_not_probe_network_paths_or_skip_unreadable_markers() {
        for path in [
            r"\\server\share\repo",
            r"\\?\UNC\server\share\repo",
            "//wsl$/Ubuntu/repo",
        ] {
            let found = nearest_marker::<()>(Path::new(path), |_| panic!("probed {path}"));
            assert!(found.is_none());
        }
        assert!(
            nearest_marker::<()>(Path::new(WORKTREE), |_| Err(io::ErrorKind::NotFound.into()))
                .is_none()
        );
        let project = Path::new(WORKTREE);
        assert!(nearest_marker::<()>(project, |path| {
            assert_eq!(path, project.join(".git"));
            Err(io::ErrorKind::PermissionDenied.into())
        })
        .is_none());
        assert!(git_path(Path::new("D:/wild/*")).is_none());
    }

    #[test]
    fn mxc_safe_directory_appends_after_existing_entries_only_once() {
        let mut environment = env(&[
            ("git_config_count", "2"),
            ("Git_Config_Key_0", "core.hooksPath"),
            ("Git_Config_Value_0", "D:/custom hooks"),
            ("GIT_CONFIG_KEY_1", "credential.helper"),
            ("GIT_CONFIG_VALUE_1", ""),
            ("OTHER", "unrelated & unchanged"),
        ]);
        let mut expected = environment.clone();
        expected.extend(env(&[
            ("git_config_count", "3"),
            ("GIT_CONFIG_KEY_2", "safe.directory"),
            ("GIT_CONFIG_VALUE_2", WORKTREE),
        ]));
        assert_eq!(append_setting(&mut environment, WORKTREE), Some(()));
        assert_eq!(environment, expected);
        assert_eq!(append_setting(&mut environment, WORKTREE), Some(()));
        assert_eq!(environment, expected);
    }

    #[test]
    fn mxc_safe_directory_leaves_malformed_entries_alone() {
        for entries in [
            env(&[("GIT_CONFIG_COUNT", "garbage")]),
            env(&[
                ("GIT_CONFIG_COUNT", "1"),
                ("GIT_CONFIG_KEY_0", "core.hooksPath"),
            ]),
            env(&[
                ("GIT_CONFIG_COUNT", "1"),
                ("GIT_CONFIG_KEY_0", "badkey"),
                ("GIT_CONFIG_VALUE_0", "bad"),
            ]),
            env(&[("GIT_CONFIG_COUNT", "0"), ("git_config_count", "0")]),
            env(&[
                ("GiT_Config_Key_0", "http.proxy"),
                ("GIT_CONFIG_VALUE_0", "keep"),
            ]),
        ] {
            let mut environment = entries.clone();
            assert_eq!(append_setting(&mut environment, WORKTREE), None);
            assert_eq!(environment, entries);
        }
    }
}
