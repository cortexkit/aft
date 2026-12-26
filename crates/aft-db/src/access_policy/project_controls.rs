//! Names consumed outside the sandbox by Git, editors, agents or shells. File
//! tools refuse to change them for workers and for every request that is
//! confined to the project, such as one of a connected app or of an agent on
//! another computer.

use std::{
    collections::HashSet,
    fs, io,
    path::{Path, PathBuf},
};

use crate::config::SandboxMode;

pub const GIT_ENTRY: &str = ".git";
pub const GIT_INFO: &str = "info";
const GIT_CONTROLS: [&str; 3] = ["config", "config.worktree", "hooks"];
const AFT_CONTROLS: [&str; 2] = [".cortexkit/aft.jsonc", ".cortexkit/aft/filters"];
pub const EXECUTION_CONTROLS: &[&str] = &[
    ".mcp.json",
    ".vscode",
    ".idea",
    ".claude/commands",
    ".claude/agents",
    ".claude/settings.json",
    ".claude/settings.local.json",
    ".cursor",
    ".zed",
    ".opencode",
    "opencode.json",
    "opencode.jsonc",
    ".pi",
    ".codex",
    ".github/copilot-instructions.md",
    ".bashrc",
    ".bash_profile",
    ".profile",
    ".zshrc",
    ".zshenv",
    ".envrc",
    ".zprofile",
    ".gitconfig",
    ".gitmodules",
    ".ripgreprc",
];

/// How many entries of the listed control folders a sandbox launch takes in. It has to
/// close or save each one, so it stops far below the file tools' limit.
pub const MAX_CONTROL_ENTRIES: usize = 4096;
/// How many entries of the control folders of one checkout a file tool's check
/// for links may visit.
/// Folders of agent settings can hold installed packages with many thousand
/// files, and ordinary files beside them must stay writable.
pub const MAX_CHECKED_ENTRIES: usize = 65_536;
pub const MAX_CONTROL_DEPTH: usize = 32;

pub fn enabled(mode: SandboxMode) -> bool {
    matches!(mode, SandboxMode::Standard | SandboxMode::Strict)
}

pub fn git_controls(dir: &Path) -> [PathBuf; 3] {
    GIT_CONTROLS.map(|name| dir.join(name))
}

pub fn aft_controls(root: &Path) -> [PathBuf; 2] {
    AFT_CONTROLS.map(|name| root.join(name))
}

/// A worktree's `.git` file redirects Git to its metadata directory. An ordinary
/// `.git` directory is not itself on the list: Git still needs its index and refs.
pub fn is_git_pointer(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|metadata| !metadata.is_dir())
}

pub fn listed_paths(root: &Path) -> impl Iterator<Item = PathBuf> + '_ {
    let git = root.join(GIT_ENTRY);
    aft_controls(root)
        .into_iter()
        .chain(git_controls(&git))
        .chain([git.join(GIT_INFO)])
        .chain(EXECUTION_CONTROLS.iter().map(|name| root.join(name)))
        .chain(is_git_pointer(&git).then_some(git))
}

fn starts_with(path: &Path, prefix: &Path) -> bool {
    if cfg!(any(target_os = "macos", windows)) {
        let mut path = path.components();
        prefix.components().all(|expected| {
            path.next().is_some_and(|actual| {
                actual
                    .as_os_str()
                    .as_encoded_bytes()
                    .eq_ignore_ascii_case(expected.as_os_str().as_encoded_bytes())
            })
        })
    } else {
        path.starts_with(prefix)
    }
}

fn overlaps(path: &Path, control: &Path, tree: bool) -> bool {
    starts_with(path, control) || (tree && starts_with(control, path))
}

/// Why the check for links could not tell whether a write is safe.
#[derive(Debug)]
pub(super) enum Unverified {
    /// The controls hold more than [`MAX_CHECKED_ENTRIES`] entries, and this
    /// one holds the most of those that were visited.
    TooLarge(PathBuf),
    Io(io::Error),
}

impl From<io::Error> for Unverified {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// A control can be reached through a link, or be a link itself.
/// An exact file grant makes the write a candidate for the link check without
/// adding another root to scan for controls.
pub(super) fn protects_write(
    roots: &[&Path],
    exact_file_grant: bool,
    spelled: &Path,
    identity: &Path,
    tree: bool,
) -> Result<bool, Unverified> {
    // A catalog subtree grant can name an existing file. It can still be a
    // control's link target, but it does not contain its own control paths.
    let checkouts = roots
        .iter()
        .copied()
        .filter(|root| !fs::metadata(root).is_ok_and(|meta| !meta.is_dir()))
        .collect::<Vec<_>>();
    if checkouts
        .iter()
        .flat_map(|root| listed_paths(root))
        .any(|control| overlaps(spelled, &control, tree) || overlaps(identity, &control, tree))
    {
        return Ok(true);
    }
    if !exact_file_grant && !roots.iter().any(|root| overlaps(identity, root, tree)) {
        return Ok(false);
    }
    for root in checkouts {
        let mut walk = LinkWalk {
            identity,
            tree,
            visited: HashSet::new(),
            remaining: Some(MAX_CHECKED_ENTRIES),
        };
        let mut before = MAX_CHECKED_ENTRIES;
        let mut largest = (0, PathBuf::new());
        for control in listed_paths(root) {
            let found = walk.inspect(
                root,
                control.strip_prefix(root).expect("control under root"),
                0,
            );
            let left = walk.remaining.unwrap_or(0);
            if before - left > largest.0 {
                largest = (before - left, control);
            }
            before = left;
            match found {
                Ok(true) => return Ok(true),
                Ok(false) => {}
                Err(_) if walk.remaining.is_none() => {
                    return Err(Unverified::TooLarge(largest.1));
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(false)
}

struct LinkWalk<'a> {
    identity: &'a Path,
    tree: bool,
    visited: HashSet<PathBuf>,
    /// How many more entries the walk may visit. `None` after it went over.
    remaining: Option<usize>,
}

impl LinkWalk<'_> {
    fn spend_entries(&mut self, count: usize) -> io::Result<()> {
        self.remaining = self.remaining.and_then(|left| left.checked_sub(count));
        match self.remaining {
            Some(_) => Ok(()),
            None => Err(io::ErrorKind::ArgumentListTooLong.into()),
        }
    }

    fn inspect(&mut self, parent: &Path, relative: &Path, depth: usize) -> io::Result<bool> {
        if depth > MAX_CONTROL_DEPTH {
            return Err(io::ErrorKind::ArgumentListTooLong.into());
        }
        let mut path = parent.to_path_buf();
        let mut parts = relative.components();
        while let Some(part) = parts.next() {
            self.spend_entries(1)?;
            path.push(part);
            match path.symlink_metadata() {
                Ok(meta) if meta.is_symlink() => {
                    path.extend(parts);
                    let resolved = aft_base::policy_path::resolve_read_path(&path)?;
                    self.spend_entries(resolved.links.len().saturating_sub(1))?;
                    let depth = depth + resolved.links.len();
                    if depth > MAX_CONTROL_DEPTH {
                        return Err(io::ErrorKind::ArgumentListTooLong.into());
                    }
                    let target = aft_base::path_identity::normalize_path(&resolved.target);
                    if overlaps(self.identity, &target, self.tree)
                        || resolved
                            .links
                            .iter()
                            .any(|link| overlaps(self.identity, link, self.tree))
                    {
                        return Ok(true);
                    }
                    if !resolved.canonical {
                        // The resolver can return a lexical target for an absent
                        // path. An inaccessible path is not a confirmed absence.
                        return match fs::metadata(&path) {
                            Err(error)
                                if matches!(
                                    error.kind(),
                                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                                ) =>
                            {
                                Ok(false)
                            }
                            Err(error) => Err(error),
                            Ok(_) => Err(io::ErrorKind::Other.into()),
                        };
                    }
                    // The launcher refuses links through ungranted paths it
                    // cannot mount safely. File tools can inspect an external
                    // directory to find links back into a writable checkout.
                    return if fs::metadata(&resolved.target)?.is_dir() {
                        self.descend(&target, depth)
                    } else {
                        Ok(false)
                    };
                }
                Ok(meta) if !meta.is_dir() => return Ok(false),
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(error) => return Err(error),
            }
        }
        self.descend(&path, depth)
    }

    fn descend(&mut self, path: &Path, depth: usize) -> io::Result<bool> {
        if self.visited.contains(path) {
            return Ok(false);
        }
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            // The listing already tells what is neither a link nor a folder.
            // Most entries are plain files, so this saves most of the work.
            if entry
                .file_type()
                .is_ok_and(|kind| !kind.is_symlink() && !kind.is_dir())
            {
                self.spend_entries(1)?;
                continue;
            }
            if self.inspect(path, Path::new(&entry.file_name()), depth + 1)? {
                return Ok(true);
            }
        }
        // Only reuse completed walks. A cycle must exhaust a walk limit,
        // not look like a directory already checked for control targets.
        self.visited.insert(path.to_owned());
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn protects(root: &Path, spelled: &Path, identity: &Path, tree: bool) -> bool {
        protects_write(&[root], false, spelled, identity, tree).unwrap()
    }

    #[test]
    fn project_controls_match_names_not_prefixes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for path in [
            ".git/config",
            ".git/hooks/pre-commit",
            ".git/info/attributes",
            ".cortexkit/aft/filters/rules.txt",
            ".vscode/tasks.json",
            ".claude/settings.local.json",
            ".gitmodules",
        ] {
            assert!(
                protects(root, &root.join(path), &root.join(path), false),
                "{path}"
            );
        }
        for path in [
            ".git/index",
            ".github/workflows/ci.yml",
            ".vscode-backup/tasks.json",
            "src/.mcp.json",
            ".cortexkit/aft/tasks.rs",
        ] {
            assert!(
                !protects(root, &root.join(path), &root.join(path), false),
                "{path}"
            );
        }
        let path = root.join(".VsCode/tasks.json");
        assert_eq!(
            protects(root, &path, &path, false),
            cfg!(any(target_os = "macos", windows))
        );
        let path = root.join(".claude");
        assert!(protects(root, &path, &path, true));
    }

    #[cfg(unix)]
    #[test]
    fn project_controls_match_both_link_names_and_targets() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let control = root.join(".mcp.json");
        let target = root.join("ordinary.txt");
        std::os::unix::fs::symlink("ordinary.txt", &control).unwrap();
        assert!(protects(&root, &control, &target, false));
        assert!(protects(&root, &target, &target, false));
        fs::create_dir(root.join(".vscode")).unwrap();
        let nested = root.join(".vscode/tasks.json");
        let nested_target = root.join("embedded.json");
        std::os::unix::fs::symlink("../embedded.json", &nested).unwrap();
        assert!(protects(&root, &nested_target, &nested_target, false));
        let pointer = root.join(".git");
        std::fs::write(&pointer, "gitdir: ../git\n").unwrap();
        assert!(protects(&root, &pointer, &pointer, false));
    }

    #[cfg(unix)]
    #[test]
    fn project_controls_file_grant_can_be_a_target_but_not_a_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let root = base.join("project");
        fs::create_dir(&root).unwrap();
        let file = base.join("ordinary.txt");
        fs::write(&file, "content").unwrap();
        let roots = [root.as_path(), file.as_path()];

        assert!(!protects_write(&roots, false, &file, &file, true).unwrap());
        std::os::unix::fs::symlink(&file, root.join(".mcp.json")).unwrap();
        assert!(protects_write(&roots, false, &file, &file, true).unwrap());
    }

    #[test]
    fn project_controls_do_not_admit_a_write_after_an_incomplete_walk() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let deep = (0..=MAX_CONTROL_DEPTH).fold(root.join(".vscode"), |path, _| path.join("dir"));
        fs::create_dir_all(deep).unwrap();
        let ordinary = root.join("ordinary.txt");
        let error = protects_write(&[root], false, &ordinary, &ordinary, false).unwrap_err();
        assert!(matches!(error, Unverified::Io(error)
            if error.kind() == io::ErrorKind::ArgumentListTooLong));
    }

    #[cfg(unix)]
    #[test]
    fn project_controls_refuse_unverified_external_walks() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let root = base.join("project");
        let external = base.join("external");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&external).unwrap();
        symlink(&external, root.join(".vscode")).unwrap();
        let ordinary = root.join("ordinary.txt");
        let write = || protects_write(&[&root], false, &ordinary, &ordinary, false);

        let cycle = external.join("cycle");
        symlink(".", &cycle).unwrap();
        assert!(matches!(write(), Err(Unverified::Io(error))
            if error.kind() == io::ErrorKind::ArgumentListTooLong));
        fs::remove_file(cycle).unwrap();

        // Agent settings with installed packages, far above what a sandbox
        // launch takes in, don't stop writes to other files.
        for index in 0..=MAX_CONTROL_ENTRIES * 2 {
            fs::write(external.join(index.to_string()), []).unwrap();
        }
        assert!(!write().unwrap());

        let spare = 100;
        for index in 0..MAX_CHECKED_ENTRIES - spare {
            fs::write(external.join(index.to_string()), []).unwrap();
        }
        assert!(!write().unwrap());
        // The refusal names the large folder, not the small one that goes
        // over the limit after it.
        let small = root.join(".zed");
        fs::create_dir(&small).unwrap();
        for index in 0..spare {
            fs::write(small.join(index.to_string()), []).unwrap();
        }
        assert!(matches!(write(), Err(Unverified::TooLarge(folder))
            if folder == root.join(".vscode")));
    }
}
