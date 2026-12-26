//! Which repository `gh` itself would take from the checkout.
//!
//! In a checkout with several remotes the governed path reads `origin`, while
//! `gh` prefers the repository chosen with `gh repo set-default` and then the
//! remotes `upstream`, `github` and `origin`. The automatic mode leaves a
//! command alone or not, so it must follow `gh`: in a fork's checkout, a
//! comment goes to the original repository.

use super::super::repo_scope::{address, repository_path_key, Address};
use super::named::last_two;
use super::*;

#[derive(Debug, Eq, PartialEq)]
pub(super) enum Checkout {
    /// `gh` takes this repository.
    Of { gh: String, origin: Option<String> },
    /// `gh` may take this repository, which has a bot: a remote has its name on
    /// a host that can be an SSH alias for github.com.
    Maybe(String),
    /// There is a checkout, but git can't read it.
    Unreadable,
    /// No checkout, or none of github.com.
    None,
}

/// A repository as a remote or a stored choice names it.
#[derive(Clone)]
enum Named {
    GitHub(String),
    /// On an unknown host, with the repository its last two parts would name.
    OtherHost(Option<String>),
}

impl Named {
    /// A stored choice, which is `owner/name` with or without a host.
    fn choice(value: &str) -> Option<Self> {
        match address(value) {
            Address::OtherHost(path) => Some(Self::OtherHost(last_two(path))),
            _ => canonical_repository_key(value).map(Self::GitHub),
        }
    }

    /// The address of a remote. A folder on this computer is no github.com
    /// repository, although it can look like `owner/name`.
    fn remote(url: &str) -> Self {
        match address(url) {
            Address::GitHub(path) => {
                let path = aft_base::percent_decode::percent_decode(path);
                path.as_deref()
                    .and_then(repository_path_key)
                    .map_or(Self::OtherHost(None), Self::GitHub)
            }
            Address::OtherHost(path) | Address::Path(path) => Self::OtherHost(last_two(path)),
        }
    }
}

struct Remote {
    name: String,
    repository: Named,
}

pub(super) fn checkout(cwd: &Path, has_bot: &dyn Fn(&str) -> bool) -> Checkout {
    let Some(remotes) = remotes(cwd) else {
        return if inside_a_checkout(cwd) {
            Checkout::Unreadable
        } else {
            Checkout::None
        };
    };
    let Some(defaults) = defaults(cwd) else {
        return Checkout::Unreadable;
    };
    // The stored choice comes first. `gh` ignores a remote whose host it
    // doesn't know, so behind such a remote the next one can count.
    let mut candidates = Vec::new();
    for remote in &remotes {
        let Some((_, value)) = defaults.iter().find(|(name, _)| *name == remote.name) else {
            continue;
        };
        let chosen = match value.as_str() {
            "base" => Some(remote.repository.clone()),
            named => Named::choice(named),
        };
        match (chosen, &remote.repository) {
            (None, _) => return Checkout::Unreadable,
            (Some(Named::GitHub(repository)), Named::OtherHost(_)) => {
                candidates.push(Named::OtherHost(Some(repository)));
            }
            (Some(chosen), _) => candidates.push(chosen),
        }
    }
    let chosen = candidates.len();
    candidates.extend(remotes.iter().map(|remote| remote.repository.clone()));
    let origin = remotes
        .iter()
        .find(|remote| remote.name == "origin")
        .and_then(|remote| match &remote.repository {
            Named::GitHub(repository) => Some(repository.clone()),
            Named::OtherHost(_) => None,
        });
    let mut first = None;
    for (index, candidate) in candidates.into_iter().enumerate() {
        match candidate {
            Named::OtherHost(Some(like)) if has_bot(&like) => return Checkout::Maybe(like),
            Named::OtherHost(_) => {}
            Named::GitHub(gh) => {
                // In a terminal `gh` asks which remote to use when none was
                // chosen, so any of them can be it.
                let asks = index >= chosen
                    && std::io::IsTerminal::is_terminal(&std::io::stdin())
                    && !has_bot(&gh);
                if !asks {
                    return Checkout::Of { gh, origin };
                }
                first.get_or_insert(gh);
            }
        }
    }
    first.map_or(Checkout::None, |gh| Checkout::Of { gh, origin })
}

/// The remotes in the order `gh` prefers them, or `None` when git fails.
fn remotes(cwd: &Path) -> Option<Vec<Remote>> {
    let mut remotes: Vec<Remote> = Vec::new();
    for line in git(cwd, &["remote", "-v"])?.lines() {
        let Some((name, url)) = line.split_once('\t') else {
            continue;
        };
        // A partial clone adds its filter behind the kind.
        let end = [" (fetch)", " (push)"]
            .iter()
            .find_map(|kind| url.rfind(kind));
        let repository = Named::remote(&url[..end.unwrap_or(url.len())]);
        match remotes.iter_mut().find(|remote| remote.name == name) {
            None => remotes.push(Remote {
                name: name.to_string(),
                repository,
            }),
            // `gh` uses the push address when the other one isn't github.com.
            Some(remote) => {
                if matches!(
                    (&remote.repository, &repository),
                    (Named::OtherHost(_), Named::GitHub(_))
                ) {
                    remote.repository = repository;
                }
            }
        }
    }
    remotes.sort_by_key(|remote| match remote.name.to_ascii_lowercase().as_str() {
        "upstream" => 0,
        "github" => 1,
        "origin" => 2,
        _ => 3,
    });
    Some(remotes)
}

/// `gh repo set-default` stores `base` at the chosen remote, or the name of a
/// repository that is no remote.
fn defaults(cwd: &Path) -> Option<Vec<(String, String)>> {
    let stored = git(
        cwd,
        &["config", "--get-regexp", r"^remote\..*\.gh-resolved$"],
    )?;
    Some(
        stored
            .lines()
            .filter_map(|line| {
                let (key, value) = line.split_once(".gh-resolved ")?;
                let name = key.strip_prefix("remote.")?;
                Some((name.to_string(), value.trim().to_string()))
            })
            .collect(),
    )
}

fn inside_a_checkout(cwd: &Path) -> bool {
    std::env::var_os("GIT_DIR").is_some()
        || cwd
            .ancestors()
            .any(|dir| dir.join(".git").symlink_metadata().is_ok())
}

/// What git prints, or `None` when it fails. That a setting doesn't exist (exit
/// code 1) is an empty answer.
fn git(cwd: &Path, args: &[&str]) -> Option<String> {
    #[cfg(test)]
    if let Some(url) = ORIGIN_FOR_TEST.with_borrow(|origin| {
        let (folder, url) = origin.as_ref()?;
        (folder == cwd).then(|| url.clone())
    }) {
        return Some(match args {
            ["remote", "-v"] => format!("origin\t{url} (fetch)\norigin\t{url} (push)\n"),
            _ => String::new(),
        });
    }
    use crate::process_spawn::CommandExt as _;
    if !crate::developer_tools::git_usable() {
        return None;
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
        .filter(|output| matches!(output.status.code(), Some(0 | 1)))
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
thread_local! {
    /// A folder and the address of its only remote, for a test that reads
    /// thousands of addresses and would start git several times for each.
    pub(in crate::gh_shim) static ORIGIN_FOR_TEST: std::cell::RefCell<Option<(std::path::PathBuf, String)>> =
        const { std::cell::RefCell::new(None) };
}
