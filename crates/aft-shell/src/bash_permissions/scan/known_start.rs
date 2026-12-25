//! The certain start of a path whose rest the shell fills in when the line
//! runs, such as `/srv/other` of `/srv/other/$FILE`.
//!
//! The scan asks nothing about such a start, because the rest can hold `..` and
//! lead away from it. Only a report tells about it, so outside a report these
//! functions do nothing.

use std::path::{Path, PathBuf};

use super::unreadable_paths::KnownVars;
use super::{
    cd_joined, expand_tilde_prefix, literal_path_target, resolve_physical, scan_report,
    unquoted_tilde_prefix, PathArgTarget, Reason,
};
use crate::access_policy::{AccessOperation, GrantKind};
use crate::bash_parse::{decode_literal_prefix, decode_literal_word};

/// Report the deepest folder that is certain in `word`, a shell word that a
/// command reads or writes as a path. `vars` tells which variables still have
/// the value that the line started with.
pub(super) fn report(word: &str, cwd: Option<&Path>, vars: KnownVars, operation: AccessOperation) {
    report_from(word, cwd, cwd, vars, operation);
}

/// [`report`] for a word that the command reads from the folder `base` when it
/// is relative, and not from the folder `cwd` of the shell.
pub(in crate::bash_permissions) fn report_from(
    word: &str,
    cwd: Option<&Path>,
    base: Option<&Path>,
    vars: KnownVars,
    operation: AccessOperation,
) {
    if let Some(folder) = certain_folder(word, cwd, vars) {
        report_folder(word, &folder, base, operation);
    }
}

/// [`report`] for the operand of `cd`. The shell shortens `link/..` as text
/// there, so a start that leads to another folder that way is not certain.
pub(super) fn entered(word: &str, cwd: Option<&Path>, vars: KnownVars, operation: AccessOperation) {
    let Some(folder) = certain_folder(word, cwd, vars) else {
        return;
    };
    let Some(joined) = cd_joined(&folder, cwd) else {
        return;
    };
    let shortened = super::super::normalize_path(&joined);
    if shortened.components().eq(joined.components())
        || resolve_physical(&shortened) == resolve_physical(&joined)
    {
        report_folder(word, &folder, cwd, operation);
    }
}

/// Report the folder `text`, the certain start of `word` after quote removal,
/// which `base` completes. The line isn't readable then, also when nothing in
/// it depends on the place, as in a `cd` at its end.
pub(in crate::bash_permissions) fn report_folder(
    word: &str,
    text: &str,
    base: Option<&Path>,
    operation: AccessOperation,
) {
    let places: Vec<PathBuf> = match literal_path_target(text, base) {
        PathArgTarget::Path(path) => vec![path],
        PathArgTarget::Paths(_, process) => process.into_iter().map(|place| place.path).collect(),
        _ => return,
    };
    for path in places {
        // Every absolute path starts at the root, so it says nothing.
        if path.parent().is_some() && !is_git_bash_root(&path) {
            scan_report::place(&path, operation, GrantKind::Subtree);
            scan_report::note(Reason::Dynamic, Some(word));
        }
    }
}

/// Git Bash shows its own installation folder as `/`.
#[cfg(windows)]
fn is_git_bash_root(path: &Path) -> bool {
    matches!(literal_path_target("/", None), PathArgTarget::Path(root)
        if super::super::normalize_path(&root) == super::super::normalize_path(path))
}

#[cfg(not(windows))]
fn is_git_bash_root(_path: &Path) -> bool {
    false
}

/// The folders at the start of `word` that no expansion can change, with a `/`
/// at the end. `None` when there are none, when the whole word is known, or
/// outside a report.
fn certain_folder(word: &str, cwd: Option<&Path>, vars: KnownVars) -> Option<String> {
    if !scan_report::active() || decode_literal_word(word).is_some() {
        return None;
    }
    folder_of(&start(word, cwd, vars)?)
}

pub(in crate::bash_permissions) fn folder_of(text: &str) -> Option<String> {
    Some(text[..=text.rfind('/')?].to_owned())
}

/// The text of `word` up to its first unknown character.
fn start(word: &str, cwd: Option<&Path>, vars: KnownVars) -> Option<String> {
    let home = || {
        let home = std::env::var("HOME").ok().filter(|_| vars.home)?;
        Path::new(&home).is_absolute().then_some(home)
    };
    if unquoted_tilde_prefix(word) {
        let (user, rest) = word.split_at(word.find('/')?);
        let folder = match user {
            "~" => home()?,
            _ => expand_tilde_prefix(user)?,
        };
        return Some(folder + &decode_literal_prefix(rest));
    }
    let (quote, unquoted) = match word.strip_prefix('"') {
        Some(rest) => ("\"", rest),
        None => ("", word),
    };
    for name in ["HOME", "PWD"] {
        let short = |text: &&str| {
            !text.starts_with(|next: char| next.is_ascii_alphanumeric() || next == '_')
        };
        let Some(rest) = unquoted
            .strip_prefix(&format!("${{{name}}}"))
            .or_else(|| unquoted.strip_prefix(&format!("${name}")).filter(short))
        else {
            continue;
        };
        let value = match name {
            "HOME" => home()?,
            _ => cwd.filter(|_| vars.home_and_pwd)?.to_str()?.to_owned(),
        };
        // Git Bash spells both values with `/`.
        #[cfg(windows)]
        let value = value.replace('\\', "/");
        // Without quotes the shell splits the value at blanks and reads
        // wildcards in it.
        let changes = |ch: char| ch.is_whitespace() || "*?[\\".contains(ch);
        if quote.is_empty() && value.contains(changes) {
            return None;
        }
        return Some(value + &decode_literal_prefix(&format!("{quote}{rest}")));
    }
    Some(decode_literal_prefix(word))
}
