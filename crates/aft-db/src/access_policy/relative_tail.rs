//! Protected places that a relative path names although nobody knows the
//! folder it starts from, such as `../.ssh/id_ed25519` after `source x`.

use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

use super::{AccessOperation, AccessPolicy, FloorRule};
use crate::access_policy::GrantKind;

impl AccessPolicy {
    /// The protected place that `written` names or lies in, when some folder
    /// exists from which it does: the start of the relative path is then the
    /// end of the protected path. `spelled` holds protected places as the
    /// person writes them, because this policy keeps only the places that
    /// their links lead to.
    ///
    /// A path that starts inside the protected folder (`id_ed25519` alone)
    /// doesn't tell where it lies, and an everyday name that a protected path
    /// also ends with (`gcloud`, `aft/src`) isn't enough. Neither is found.
    pub fn place_named_by_tail(&self, spelled: &[PathBuf], written: &Path) -> Option<PathBuf> {
        let names = names_below_unknown_folder(written)?;
        let known = self
            .absolute_floor
            .iter()
            .chain(&self.private_stores.deny)
            .chain(&self.saved_outputs)
            .map(|place| (place, self.describe_floor(place).rule));
        // Every place in `spelled` is a login, or the person protects it by a
        // setting.
        let spelled = spelled
            .iter()
            .map(|place| (place, FloorRule::CredentialPath));
        for (place, rule) in known.chain(spelled) {
            let ending: Vec<&OsStr> = normal_names(place).collect();
            for shared in 1..=names.len().min(ending.len()) {
                let (start, below) = names.split_at(shared);
                if !start
                    .iter()
                    .zip(&ending[ending.len() - shared..])
                    .all(|(left, right)| same_name(left, right))
                    || !tells_a_place(start, rule)
                {
                    continue;
                }
                let mut named = place.clone();
                named.extend(below);
                let resolved = aft_base::policy_path::canonicalize_lenient(&named)
                    .map(|path| crate::path_identity::normalize_path(&path));
                // The policy decides, so its exceptions inside a protected
                // folder (a project that lies in one) stay open.
                if let Some(protected) = std::iter::once(named).chain(resolved).find(|path| {
                    self.capability_floor(AccessOperation::Read, GrantKind::File, path)
                        .is_some()
                }) {
                    return Some(protected);
                }
            }
        }
        None
    }
}

/// The names of a relative path after its leading `..`, which lead to a
/// folder that nobody knows. `None` for an absolute path and for one that
/// names nothing below that folder.
fn names_below_unknown_folder(written: &Path) -> Option<Vec<&OsStr>> {
    let mut names = Vec::new();
    for component in written.components() {
        match component {
            Component::Normal(name) => names.push(name),
            Component::ParentDir => {
                names.pop();
            }
            Component::CurDir => {}
            Component::Prefix(_) | Component::RootDir => return None,
        }
    }
    (!names.is_empty()).then_some(names)
}

fn normal_names(path: &Path) -> impl Iterator<Item = &OsStr> {
    path.components().filter_map(|component| match component {
        Component::Normal(name) => Some(name),
        _ => None,
    })
}

/// Whether the shared names can hardly belong to another place: one is hidden
/// (`.ssh`), or at least two match a login or a place that the person protects by a
/// setting.
fn tells_a_place(shared: &[&OsStr], rule: FloorRule) -> bool {
    shared
        .iter()
        .any(|name| name.as_encoded_bytes().starts_with(b"."))
        || (shared.len() > 1
            && matches!(
                rule,
                FloorRule::CredentialPath | FloorRule::ConfiguredReadDeny
            ))
}

fn same_name(left: &OsStr, right: &OsStr) -> bool {
    if cfg!(any(target_os = "macos", windows)) {
        left.to_string_lossy().to_lowercase() == right.to_string_lossy().to_lowercase()
    } else {
        left == right
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[test]
    fn a_relative_path_is_compared_with_the_end_of_protected_places() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let home = root.join("home");
        let project = root.join("work/app");
        std::fs::create_dir_all(&project).unwrap();
        let mut config = Config::default();
        config.sandbox.read_deny = vec![root.join("vault/private/key")];
        let policy =
            AccessPolicy::from_config(&config, &root.join("storage"), vec![project], &home);
        let named = |written: &str| policy.place_named_by_tail(&[], Path::new(written));
        for written in [
            ".ssh",
            "../.ssh/id_ed25519",
            "./.ssh/id_ed25519",
            "other/../../.aws/credentials",
            "home/.ssh/config",
            ".config/gcloud/credentials.db",
            "private/key",
            "../private/key",
        ] {
            assert!(named(written).is_some(), "{written}");
        }
        for written in [
            // Another place, whatever folder the path starts from.
            "fixtures/.ssh/id_ed25519",
            ".sshd/config",
            ".config/gh/hosts.yml",
            ".ssh/../README.md",
            // Everyday names that a protected path ends with.
            "key",
            "gcloud",
            "build",
            "..",
            ".",
            "",
            // The folder of an absolute path is known.
            "/other/.ssh/id_ed25519",
        ] {
            assert_eq!(named(written), None, "{written}");
        }
    }

    /// The policy knows a linked login folder only by the place it leads to.
    #[cfg(unix)]
    #[test]
    fn a_linked_place_is_found_under_the_name_the_person_uses() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        std::fs::create_dir(home.join("logins")).unwrap();
        std::os::unix::fs::symlink("logins", home.join(".ssh")).unwrap();
        let policy =
            AccessPolicy::from_config(&Config::default(), &home.join("storage"), vec![], &home);
        let written = Path::new("../.ssh/id_ed25519");
        assert_eq!(
            policy.place_named_by_tail(&[home.join(".ssh")], written),
            Some(home.join("logins/id_ed25519"))
        );
    }
}
