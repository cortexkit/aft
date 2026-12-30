//! Names macOS protects from incidental visits during a recursive search.

use std::path::{Path, PathBuf};

use crate::path_identity::lexical_normalize;
use crate::path_resolution::FOLD_CASE;

// Apple documents Files and Folders, protected app containers, and protected
// data such as Mail, Messages, Safari and Home. Removable and network volumes
// are deliberately not listed: projects can live on them.
pub const FOLDERS: &[&str] = &[
    "Desktop",
    "Documents",
    "Downloads",
    "Pictures",
    "Music",
    "Movies",
    "Library/Mobile Documents",
    "Library/CloudStorage",
    "Library/Calendars",
    "Library/Reminders",
    "Library/Application Support/AddressBook",
    "Library/Containers",
    "Library/Group Containers",
    "Library/Messages",
    "Library/Mail",
    "Library/Safari",
    "Library/HomeKit",
];

/// A guarded path, with a home-relative label for reporting.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Folder {
    pub name: &'static str,
    pub path: PathBuf,
}

impl Folder {
    pub fn contains(&self, path: &Path) -> bool {
        at_or_below(path, &self.path)
    }
}

fn at_or_below(path: &Path, root: &Path) -> bool {
    let mut parts = path.components();
    root.components().all(|expected| {
        parts.next().is_some_and(|actual| {
            if actual == expected || !FOLD_CASE {
                return actual == expected;
            }
            let actual = actual.as_os_str().as_encoded_bytes();
            let expected = expected.as_os_str().as_encoded_bytes();
            actual.eq_ignore_ascii_case(expected)
                || (!(actual.is_ascii() && expected.is_ascii())
                    && std::str::from_utf8(actual)
                        .ok()
                        .zip(std::str::from_utf8(expected).ok())
                        .is_some_and(|(actual, expected)| {
                            actual.to_lowercase() == expected.to_lowercase()
                        }))
        })
    })
}

/// Keeps explicitly named starts open, even when another start covers them.
/// Inputs are absolute, with symlinks already resolved where applicable. No
/// filesystem checks are needed, including when a guarded folder is missing.
pub fn omitted(home: &Path, starts: &[PathBuf]) -> Vec<Folder> {
    if !home.is_absolute() {
        return Vec::new();
    }
    let home = lexical_normalize(home);
    let starts: Vec<_> = starts
        .iter()
        .filter(|start| start.is_absolute())
        .map(|start| lexical_normalize(start))
        .collect();
    FOLDERS
        .iter()
        .filter_map(|&name| {
            let folder = Folder {
                name,
                path: home.join(name),
            };
            if starts.iter().any(|start| folder.contains(start)) {
                return None;
            }
            starts
                .iter()
                .any(|start| {
                    folder.path.components().count() > start.components().count()
                        && at_or_below(&folder.path, start)
                })
                .then_some(folder)
        })
        .collect()
}

/// `HOME` is the user's selected home, not the account database's default.
#[cfg(target_os = "macos")]
pub fn home() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    home.is_absolute()
        .then(|| crate::path_resolution::resolve(&home, false))
        .flatten()
}

pub fn notice(folders: &[Folder]) -> Option<String> {
    let (names, label, pronoun) = match folders {
        [] => return None,
        [a] => (a.name.to_owned(), "folder", "it"),
        [a, b] => (format!("{} and {}", a.name, b.name), "folders", "one"),
        [a, b, c] => (
            format!("{}, {} and {}", a.name, b.name, c.name),
            "folders",
            "one",
        ),
        [a, b, c, d] => (
            format!("{}, {}, {} and {}", a.name, b.name, c.name, d.name),
            "folders",
            "one",
        ),
        [a, b, c, more @ ..] => (
            format!("{}, {}, {} and {} more", a.name, b.name, c.name, more.len()),
            "folders",
            "one",
        ),
    };
    Some(format!(
        "AFT: this search skips {names} {label} that macOS guards. To search {pronoun}, name it."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guarded_search_only_omits_strict_descendants_that_no_start_names() {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().canonicalize().unwrap();
        let home = parent.join("Günter's Home");
        let docs = home.join("Documents");
        let result = |starts: &[PathBuf]| {
            omitted(&home, starts)
                .into_iter()
                .map(|folder| folder.name)
                .collect::<Vec<_>>()
        };
        let root = parent.ancestors().last().unwrap().to_path_buf();

        for start in [
            &home,
            &parent,
            &root,
            &home.join("project/.."),
            &home.join("Library/.."),
        ] {
            assert_eq!(result(std::slice::from_ref(start)), FOLDERS);
        }
        assert_eq!(result(&[home.join("Library")]), &FOLDERS[6..]);
        for start in [&docs, &docs.join("project"), &home.join("project")] {
            assert!(result(std::slice::from_ref(start)).is_empty());
        }
        assert!(!docs.exists());
        for named in [docs, home.join("Documents/project")] {
            let omitted = result(&[home.clone(), named]);
            assert_eq!(omitted.len(), FOLDERS.len() - 1);
            assert!(!omitted.contains(&"Documents"));
        }
    }

    #[test]
    fn guarded_search_link_to_home_has_the_same_omissions() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let alias = temp.path().join("alias");
        std::fs::create_dir(&home).unwrap();
        crate::test_links::link_dir(&home, &alias).unwrap();
        let home = crate::path_resolution::resolve(&home, false).unwrap();
        let start = crate::path_resolution::resolve(&alias, false).unwrap();

        assert_eq!(omitted(&home, &[start]).len(), FOLDERS.len());
    }

    #[test]
    fn guarded_search_notice_counts_the_folders_it_does_not_name() {
        let folders: Vec<_> = ["Desktop", "Documents", "Downloads", "Pictures", "Music"]
            .into_iter()
            .map(|name| Folder {
                name,
                path: name.into(),
            })
            .collect();
        assert_eq!(notice(&[]), None);
        assert_eq!(
            notice(&folders).as_deref(),
            Some("AFT: this search skips Desktop, Documents, Downloads and 2 more folders that macOS guards. To search one, name it.")
        );
        assert_eq!(
            notice(&folders[..4]).as_deref(),
            Some("AFT: this search skips Desktop, Documents, Downloads and Pictures folders that macOS guards. To search one, name it.")
        );
    }
}
