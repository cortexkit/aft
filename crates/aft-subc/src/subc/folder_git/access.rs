use std::path::Path;

#[cfg(target_os = "macos")]
pub(in crate::subc) use macos::note_agent_open;

#[cfg(target_os = "macos")]
pub(super) fn not_opened(path: &Path) -> bool {
    macos::not_opened(path)
}

#[cfg(not(target_os = "macos"))]
pub(super) fn not_opened(_: &Path) -> bool {
    false
}

#[cfg(any(target_os = "macos", test))]
mod macos {
    use aft_base::{
        guarded_search, path_identity::lexical_normalize, path_resolution::path_starts_with,
    };
    use std::path::{Path, PathBuf};

    #[cfg(target_os = "macos")]
    use std::{
        collections::HashSet,
        sync::{LazyLock, Mutex, PoisonError},
    };

    #[cfg(target_os = "macos")]
    static AGENT_ROOTS: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Mutex::default);

    #[cfg(target_os = "macos")]
    pub(in crate::subc) fn note_agent_open(root: &Path) {
        AGENT_ROOTS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(usual_spelling(root));
    }

    #[cfg(target_os = "macos")]
    pub(super) fn not_opened(path: &Path) -> bool {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        if !is_protected(path, home.as_deref()) {
            return false;
        }
        let path = usual_spelling(path);
        if AGENT_ROOTS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|root| covers(root, &path))
        {
            return false;
        }
        !aft_engine::data_layer::bound_checkouts::newest_bound_checkouts()
            .iter()
            .any(|checkout| {
                covers(&usual_spelling(checkout.root()), &path)
                    && checkout.checkout().status_view().1.is_some()
            })
    }

    pub(super) fn covers(root: &Path, path: &Path) -> bool {
        path_starts_with(path, root, true)
    }

    pub(super) fn is_protected(path: &Path, home: Option<&Path>) -> bool {
        // Check the spelling before and after lexical normalization. A path
        // with `..` can still traverse a protected directory on the way out.
        let home = home.filter(|home| home.is_absolute()).map(usual_spelling);
        path.ancestors().any(|part| {
            let part = usual_spelling(part);
            covers(Path::new("/Volumes"), &part)
                || covers(Path::new("/.vol"), &part)
                || home.as_ref().is_some_and(|home| {
                    guarded_search::FOLDERS
                        .iter()
                        .any(|name| covers(&home.join(name), &part))
                })
        })
    }

    pub(super) fn usual_spelling(path: &Path) -> PathBuf {
        let mut path = lexical_normalize(path);
        while let Some(alias) = ["/System/Volumes/Data", "/.nofollow"]
            .into_iter()
            .map(Path::new)
            .find(|alias| covers(alias, &path))
        {
            path = Path::new("/").join(
                path.components()
                    .skip(alias.components().count())
                    .collect::<PathBuf>(),
            );
        }
        path
    }
}

#[cfg(test)]
mod tests {
    use super::macos::*;
    use std::path::Path;

    #[test]
    fn folder_git_protected_folders_are_classified_from_text() {
        let home = Some(Path::new("/Users/example"));
        for path in [
            "/Users/example/Documents/project",
            "/Users/example/DESKTOP/project",
            "/System/Volumes/Data/Users/example/Downloads",
            "/.nofollow/Users/example/Pictures/sub",
            "/Users/example/Documents/../project",
            "/Volumes/Work/project",
        ] {
            assert!(is_protected(Path::new(path), home), "{path}");
        }
        assert!(!is_protected(Path::new("/Users/example/project"), home));
        let root = usual_spelling(Path::new("/Users/example/Documents/project"));
        assert!(covers(
            &root,
            &usual_spelling(Path::new(
                "/System/Volumes/Data/Users/example/Documents/project/sub"
            ))
        ));
        assert!(!covers(
            &root,
            Path::new("/Users/example/Documents/project2")
        ));
    }
}
