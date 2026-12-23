//! `gh auth git-credential`, which `gh auth setup-git` makes git call to sign
//! in for a fetch or a push.
//!
//! It prints the person's token, so an agent must not call it. For git it has
//! to work: signing in to git is not what the shim governs.

use super::*;

pub(super) fn asked_by_git(args: &[OsString]) -> bool {
    let words: Vec<_> = args.iter().filter_map(|arg| arg.to_str()).collect();
    matches!(
        words.as_slice(),
        ["auth", "git-credential", "get" | "store" | "erase"]
    ) && words.len() == args.len()
        && git_is_the_caller(bypass_audit::ancestors().into_iter())
}

/// Git starts a helper itself or through one shell.
fn git_is_the_caller(ancestors: impl Iterator<Item = String>) -> bool {
    // Windows names a program with its ending, `git.exe`.
    let mut ancestors = ancestors.map(|name| {
        let name = name.to_ascii_lowercase();
        name.strip_suffix(".exe").map_or(name.clone(), String::from)
    });
    let is_git = |name: &str| name == "git" || name.starts_with("git-");
    match ancestors.next() {
        Some(parent) if is_git(&parent) => true,
        Some(parent) if matches!(parent.as_str(), "sh" | "bash" | "dash" | "zsh" | "busybox") => {
            ancestors.next().is_some_and(|caller| is_git(&caller))
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_git_may_ask_for_the_credentials() {
        let called = |names: &[&str]| git_is_the_caller(names.iter().map(ToString::to_string));
        assert!(called(&["git-remote-http", "git"]));
        assert!(called(&["sh", "git"]));
        assert!(called(&["git-remote-https.exe", "git.exe"]));
        assert!(called(&["sh.exe", "Git.EXE"]));
        assert!(!called(&["sh", "aft"]));
        assert!(!called(&["zsh", "zsh", "git"]));
        assert!(!called(&["legit"]));
        assert!(!called(&["bash.exe", "pwsh.exe"]));
        assert!(!called(&["git.cmd"]));
        assert!(!called(&[]));
    }
}
