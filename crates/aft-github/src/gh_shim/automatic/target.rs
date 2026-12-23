//! Which repository `gh` itself would act on.
//!
//! In a checkout with several remotes the governed path reads `origin`, while
//! `gh` prefers the repository chosen with `gh repo set-default` and then the
//! remotes `upstream`, `github` and `origin`. The automatic mode leaves a
//! command alone or not, so it must follow `gh`: in a fork's checkout, a
//! comment goes to the original repository.

use super::*;

pub(super) enum Target {
    /// The command, or `GH_REPO`, names it.
    Named(String),
    /// Nothing names it, so `gh` takes it from the checkout.
    Checkout { gh: String, origin: Option<String> },
    /// Nothing on github.com can be told.
    Nothing,
}

pub(super) fn find(args: &[OsString], cwd: &Path, has_bot: &dyn Fn(&str) -> bool) -> Target {
    let target = TargetRepository::from_invocation(args);
    // A new repository or a fork isn't the one the command runs in, and its
    // name says nothing about a bot. Such a command follows the checkout.
    let on_account =
        invocation_verb(args).is_some_and(|tuple| ACCOUNT_WRITE_TUPLES.contains(&tuple.as_str()));
    if let Some(named) = target.named().filter(|_| !on_account) {
        return canonical_repository_key(named).map_or(Target::Nothing, Target::Named);
    }
    let remotes = remotes(cwd);
    let origin = remotes
        .iter()
        .find(|remote| remote.name == "origin")
        .map(|remote| remote.repository.clone());
    // Without any bot among them it doesn't matter which one `gh` takes.
    if !remotes.iter().any(|remote| has_bot(&remote.repository)) && !has_other_default(cwd) {
        return Target::Nothing;
    }
    match chosen(cwd, &remotes, has_bot) {
        Some(gh) => Target::Checkout { gh, origin },
        None => Target::Nothing,
    }
}

struct Remote {
    name: String,
    repository: String,
}

/// The github.com remotes in the order `gh` prefers them.
fn remotes(cwd: &Path) -> Vec<Remote> {
    let mut remotes: Vec<Remote> = Vec::new();
    for line in git(cwd, &["remote", "-v"]).lines() {
        let mut parts = line.split_whitespace();
        let (Some(name), Some(url)) = (parts.next(), parts.next()) else {
            continue;
        };
        let Some(repository) = canonical_repository_key(url) else {
            continue;
        };
        if !remotes.iter().any(|remote| remote.name == name) {
            remotes.push(Remote {
                name: name.to_string(),
                repository,
            });
        }
    }
    remotes.sort_by_key(|remote| match remote.name.to_ascii_lowercase().as_str() {
        "upstream" => 0,
        "github" => 1,
        "origin" => 2,
        _ => 3,
    });
    remotes
}

/// `gh repo set-default` stores `base` at the chosen remote, or the name of a
/// repository that is no remote.
fn defaults(cwd: &Path) -> Vec<(String, String)> {
    git(
        cwd,
        &["config", "--get-regexp", r"^remote\..*\.gh-resolved$"],
    )
    .lines()
    .filter_map(|line| {
        let (key, value) = line.split_once(' ')?;
        let name = key.strip_prefix("remote.")?.strip_suffix(".gh-resolved")?;
        Some((name.to_string(), value.trim().to_string()))
    })
    .collect()
}

fn has_other_default(cwd: &Path) -> bool {
    defaults(cwd).iter().any(|(_, value)| value != "base")
}

fn chosen(cwd: &Path, remotes: &[Remote], has_bot: &dyn Fn(&str) -> bool) -> Option<String> {
    let defaults = defaults(cwd);
    for remote in remotes {
        if let Some((_, value)) = defaults.iter().find(|(name, _)| *name == remote.name) {
            return match value.as_str() {
                "base" => Some(remote.repository.clone()),
                named => canonical_repository_key(named),
            };
        }
    }
    let first = &remotes.first()?.repository;
    if !has_bot(first) && std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        // In a terminal `gh` asks which one to use, so any of them can be it.
        if let Some(bot) = remotes.iter().find(|remote| has_bot(&remote.repository)) {
            return Some(bot.repository.clone());
        }
    }
    Some(first.clone())
}

fn git(cwd: &Path, args: &[&str]) -> String {
    use crate::process_spawn::CommandExt as _;
    if !crate::developer_tools::git_usable() {
        return String::new();
    }
    crate::effective_path::new_command("git")
        .build()
        .current_dir(cwd)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .output_locked()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .unwrap_or_default()
}
