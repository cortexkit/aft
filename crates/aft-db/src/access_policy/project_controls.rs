//! Names consumed outside the worker sandbox by Git, editors, agents or shells.

use std::path::{Path, PathBuf};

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

pub const MAX_CONTROL_ENTRIES: usize = 4096;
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

/// Match a location as spelled and as resolved. Resolve the listed names too:
/// writing directly to a symlink target still changes what the editor reads.
pub fn protects_write(root: &Path, spelled: &Path, identity: &Path, tree: bool) -> bool {
    listed_paths(root).any(|control| {
        overlaps(spelled, &control, tree)
            || overlaps(identity, &control, tree)
            || canonical_link_target(root, &control).is_some_and(|target| {
                starts_with(&target, root) && overlaps(identity, &target, tree)
            })
    })
}

fn canonical_link_target(root: &Path, control: &Path) -> Option<PathBuf> {
    let mut entry = root.to_path_buf();
    for part in control.strip_prefix(root).ok()?.components() {
        entry.push(part);
        if entry.symlink_metadata().ok()?.is_symlink() {
            return aft_base::policy_path::try_policy_path(control).ok();
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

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
                protects_write(root, &root.join(path), &root.join(path), false),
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
                !protects_write(root, &root.join(path), &root.join(path), false),
                "{path}"
            );
        }
        let path = root.join(".VsCode/tasks.json");
        assert_eq!(
            protects_write(root, &path, &path, false),
            cfg!(any(target_os = "macos", windows))
        );
        let path = root.join(".claude");
        assert!(protects_write(root, &path, &path, true));
    }

    #[cfg(unix)]
    #[test]
    fn project_controls_match_both_link_names_and_targets() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let control = root.join(".mcp.json");
        let target = root.join("ordinary.txt");
        std::os::unix::fs::symlink("ordinary.txt", &control).unwrap();
        assert!(protects_write(&root, &control, &target, false));
        assert!(protects_write(&root, &target, &target, false));
        let pointer = root.join(".git");
        std::fs::write(&pointer, "gitdir: ../git\n").unwrap();
        assert!(protects_write(&root, &pointer, &pointer, false));
    }
}
