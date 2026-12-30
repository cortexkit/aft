use crate::asked_programs::{Location, LocationBase, LoginPlace, PROGRAMS};
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

fn paths(
    location: Location,
    homes: &[&Path],
    roots: &[PathBuf],
    getenv: &impl Fn(&str) -> Option<OsString>,
) -> Vec<PathBuf> {
    let paths: Vec<_> = match location.base {
        LocationBase::Home => homes.iter().map(|home| home.join(location.path)).collect(),
        _ => roots
            .iter()
            .map(PathBuf::as_path)
            .chain(std::iter::once(Path::new("")))
            .flat_map(|root| location.paths(Path::new(""), root, getenv))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect(),
    };
    paths
        .into_iter()
        .filter(|path| path.is_absolute())
        .collect()
}

/// Saved logins named in the program table. The user can authorize a shell to
/// use them; they are not added to the list forbidden even outside a sandbox.
pub fn program_login_paths(
    homes: &[&Path],
    roots: &[PathBuf],
    getenv: impl Fn(&str) -> Option<OsString>,
) -> BTreeSet<PathBuf> {
    PROGRAMS
        .iter()
        .flat_map(|program| program.own_logins)
        .flat_map(|place| program_login_place_paths(place, homes, roots, &getenv))
        .collect()
}

/// Resolve one table entry by the same rules as the full login floor.
pub fn program_login_place_paths(
    place: &LoginPlace,
    homes: &[&Path],
    roots: &[PathBuf],
    getenv: &impl Fn(&str) -> Option<OsString>,
) -> Vec<PathBuf> {
    place
        .locations()
        .flat_map(|location| paths(location, homes, roots, getenv))
        .collect()
}

#[cfg(unix)]
mod services;
#[cfg(unix)]
pub use services::program_service_groups;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        login_files::{closed_to_escapes, LoginFloor},
        policy_path::PolicyPaths,
    };

    #[test]
    fn program_logins_are_file_tool_denies_but_not_escape_denies() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let root = dir.path().join("project");
        let roots = [root.clone()];
        let user_env = [
            ("XDG_CONFIG_HOME".to_owned(), "operator-config".to_owned()),
            ("VERCEL_TOKEN".to_owned(), "not-a-path".to_owned()),
        ]
        .into();
        let mut resolved = PolicyPaths::default();
        let floor = LoginFloor::load(&home, &roots, &mut resolved, &user_env);
        for program in PROGRAMS {
            for login in program.own_logins {
                assert!(
                    login.source.starts_with("https://"),
                    "{}: {:?}",
                    program.primary.name,
                    login.default
                );
                let path = home.join(login.default.path);
                assert!(
                    floor.holding(&resolved.resolve(&path)).is_some(),
                    "{}: {path:?}",
                    program.primary.name
                );
            }
        }
        let glab = root.join("operator-config/glab-cli/config.yml");
        assert!(floor.holding(&resolved.resolve(&glab)).is_some());
        assert!(!closed_to_escapes(&home, |_| None).any(|deny| glab.starts_with(deny)));
        for ordinary in [
            ".m2/settings.xml",
            ".gradle/gradle.properties",
            ".composer/config.json",
            ".nuget/NuGet/NuGet.Config",
            ".bundle/config",
            ".docker/daemon.json",
        ] {
            assert!(
                floor
                    .holding(&resolved.resolve(&home.join(ordinary)))
                    .is_none(),
                "{ordinary}"
            );
        }
    }
}
