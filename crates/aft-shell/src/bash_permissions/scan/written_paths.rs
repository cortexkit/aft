//! Paths written anywhere in a command's text, for a head's one-time run
//! outside the sandbox.
//!
//! The argument collector reads each shell word as one path. A program can
//! also read a path written inside a word: in a code string
//! (`python3 -c 'open("/home/me/.ssh/id_rsa")'`), after `file:`, in a list
//! joined by `,` or `:` (`java -cp lib:/secret`), or in an environment value.
//! This module finds such path text without interpreting the program. A
//! variable other than the home folder, a glob, or a path the command computes
//! is not expanded; the approval card shows it as written.

use std::collections::BTreeSet;

use super::escape_arguments::{expand_short_names, join_bash_path, resolve_bash_path};
use super::{scan_limit, AccessGrant, AccessOperation, GrantKind, Path};

/// Stands in for a home-folder spelling while the text is split, so that the
/// braces and colon inside `${HOME}` or `$env:USERPROFILE` are not split.
const HOME_MARK: char = '\u{E000}';

/// Spellings of the home folder that Bash or PowerShell expands, recognized
/// only before a path separator. Matched without case.
const HOME_SPELLINGS: &[&str] = &[
    "${env:USERPROFILE}",
    "$env:USERPROFILE",
    "${env:HOME}",
    "$env:HOME",
    "${HOME}",
    "$HOME",
];

/// Read checks for every path written in `text`, resolved against `cwd` when
/// relative and following existing links. Each one is checked as
/// a single file or folder: a word part that names a folder holding a
/// protected path is not refused, so that text such as `a / b` in a code
/// string does not stand for the filesystem root.
///
/// When reading `text` takes too long, any path may be in it: the answer is
/// then the whole disk.
pub fn written_path_targets(text: &str, cwd: Option<&Path>) -> Vec<AccessGrant> {
    let (targets, stopped) = scan_limit::within(text, || find_targets(text, cwd));
    if stopped {
        return vec![AccessGrant {
            path: std::path::MAIN_SEPARATOR_STR.into(),
            operation: AccessOperation::Read,
            kind: GrantKind::Subtree,
        }];
    }
    targets
}

/// File spellings for project settings notes, not for permission checks. Keep
/// relative patterns even when the path as written doesn't exist on disk.
pub fn project_note_paths(text: &str, cwd: &Path) -> Vec<std::path::PathBuf> {
    let find = || {
        let home = std::env::home_dir().filter(|home| home.is_absolute());
        collect_written_paths(text, home.as_deref().and_then(Path::to_str), false)
            .into_iter()
            .filter(|text| !skipped(text))
            .filter_map(|text| join_bash_path(&text, Some(cwd)))
            .collect()
    };
    let (paths, stopped) = scan_limit::within(text, find);
    if stopped {
        Vec::new()
    } else {
        paths
    }
}

/// Every relative path written in `text`, for text whose working folder nobody
/// knows. Any word can be one. [`written_path_targets`] reads the absolute
/// paths and those in the home folder in any case.
pub fn relative_written_paths(text: &str) -> BTreeSet<String> {
    let find = || {
        let mut written = written_paths(text, None);
        written.retain(|path| {
            let drive = path.as_bytes().get(1) == Some(&b':');
            !path.starts_with('/') && !(cfg!(windows) && (path.starts_with('\\') || drive))
        });
        written
    };
    // A text that takes too long already counts as naming the whole disk.
    scan_limit::within(text, find).0
}

fn find_targets(text: &str, cwd: Option<&Path>) -> Vec<AccessGrant> {
    let home = std::env::home_dir().filter(|home| home.is_absolute());
    let mut targets = Vec::new();
    for written in written_paths(text, home.as_deref().and_then(Path::to_str)) {
        if skipped(&written) {
            continue;
        }
        if let Some(path) = resolve_bash_path(&written, cwd) {
            targets.push(AccessGrant {
                path: expand_short_names(path),
                operation: AccessOperation::Read,
                kind: GrantKind::File,
            });
        }
    }
    targets
}

/// The first setting in `text` that points a program at a credential or
/// trust file: a Bash assignment `NAME=` at the start of a word (a prefix,
/// `env NAME=…`, `export NAME=…`) or a PowerShell environment item `env:NAME`.
pub fn assigned_credential_env_name(text: &str) -> Option<String> {
    fn name_at(text: &str) -> Option<(String, &str)> {
        let length = text
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
            .count();
        let name = &text[..length];
        (!name.is_empty() && aft_base::bash_env::points_to_credential_file(name))
            .then(|| (name.to_owned(), &text[length..]))
    }
    let mut previous = None;
    for (at, c) in text.char_indices() {
        let rest = &text[at..];
        let word_start =
            previous.is_none_or(|p: char| p.is_whitespace() || "'\"`;&|(){}".contains(p));
        if word_start {
            if let Some((name, after)) = name_at(rest) {
                if after.starts_with('=') {
                    return Some(name);
                }
            }
        }
        let name_start = previous.is_none_or(|p: char| !p.is_ascii_alphanumeric() && p != '_');
        if name_start {
            if let Some((name, _)) = strip_prefix_ignore_case(rest, "env:").and_then(name_at) {
                return Some(name);
            }
        }
        previous = Some(c);
    }
    None
}

/// Every piece of `text` that may be a path, with the home folder spelled out.
/// The pieces come from two splits: at quotes and line breaks only, which
/// keeps a quoted path with spaces whole, and also at spaces, brackets and
/// list separators. Colon-joined parts, `file:` URLs and doubled backslashes
/// (as written in many code strings) add more readings.
fn written_paths(text: &str, home: Option<&str>) -> BTreeSet<String> {
    collect_written_paths(text, home, true)
}

fn collect_written_paths(text: &str, home: Option<&str>, split_lists: bool) -> BTreeSet<String> {
    let marked = mark_home(text);
    let mut found = BTreeSet::new();
    for fine in [false, true] {
        for piece in pieces(&marked, fine, split_lists) {
            readings(piece, &mut found, split_lists);
        }
    }
    found
        .into_iter()
        .filter_map(|written| {
            if !written.contains(HOME_MARK) {
                Some(written)
            } else {
                home.map(|home| written.replace(HOME_MARK, home))
            }
        })
        .collect()
}

fn mark_home(text: &str) -> String {
    let mut marked = String::with_capacity(text.len());
    let mut previous = None;
    let mut rest = text;
    'text: while let Some(c) = rest.chars().next() {
        let separated = |after: &str| after.starts_with(['/', '\\']);
        let word_start = previous.is_none_or(|p| boundary(p, true, true) || matches!(p, ':' | '='));
        if c == '~' && word_start && separated(&rest[1..]) {
            marked.push(HOME_MARK);
            rest = &rest[1..];
            previous = Some(HOME_MARK);
            continue;
        }
        if c == '$' {
            for spelling in HOME_SPELLINGS {
                if let Some(after) =
                    strip_prefix_ignore_case(rest, spelling).filter(|after| separated(after))
                {
                    marked.push(HOME_MARK);
                    rest = after;
                    previous = Some(HOME_MARK);
                    continue 'text;
                }
            }
        }
        marked.push(c);
        rest = &rest[c.len_utf8()..];
        previous = Some(c);
    }
    marked
}

/// Split at quotes and line breaks; fine splitting adds spaces and separators.
/// Bracket and brace splitting helps read lists but would break glob classes
/// and braced variables in project settings paths.
/// A backslash before a split character escapes it in many languages, so it
/// splits as well.
fn pieces(text: &str, fine: bool, split_lists: bool) -> Vec<&str> {
    let mut found = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        let splits = if c == '\\' {
            chars
                .peek()
                .is_some_and(|&(_, next)| boundary(next, fine, split_lists))
        } else {
            boundary(c, fine, split_lists)
        };
        if splits {
            if start < at {
                found.push(&text[start..at]);
            }
            start = at + c.len_utf8();
        }
    }
    if start < text.len() {
        found.push(&text[start..]);
    }
    found
}

fn boundary(c: char, fine: bool, split_lists: bool) -> bool {
    let list_boundary = split_lists && "[]{}".contains(c);
    matches!(c, '\'' | '"' | '`' | '\n' | '\r')
        || (fine && (c.is_whitespace() || "()<>,;|&=@".contains(c) || list_boundary))
}

fn readings(piece: &str, found: &mut BTreeSet<String>, split_lists: bool) {
    let mut add = |text: &str| {
        if !text.is_empty() {
            found.insert(text.to_owned());
            if text.contains("\\\\") {
                found.insert(text.replace("\\\\", "\\"));
            }
        }
    };
    add(piece);
    for (at, _) in piece.match_indices(':') {
        if scan_limit::expired() {
            return;
        }
        // `get` refuses a start inside a multi-byte character.
        let Some((scheme_start, scheme)) = at
            .checked_sub(4)
            .and_then(|start| Some((start, piece.get(start..at)?)))
        else {
            continue;
        };
        let before = piece[..scheme_start].chars().next_back();
        if scheme.eq_ignore_ascii_case("file") && before.is_none_or(|c| !c.is_ascii_alphanumeric())
        {
            if let Some(path) = file_url_path(&piece[at + 1..]) {
                add(&path);
            }
        }
    }
    if split_lists && piece.contains(':') {
        for part in colon_parts(piece) {
            add(part);
        }
    }
}

/// Split a colon-joined list, keeping a Windows drive letter (`C:\`, `C:/`)
/// with its path.
fn colon_parts(text: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    for (at, _) in text.match_indices(':') {
        let part = &text[start..at];
        let drive = part.len() == 1
            && part.as_bytes()[0].is_ascii_alphabetic()
            && text[at + 1..].starts_with(['/', '\\']);
        if drive {
            continue;
        }
        parts.push(part);
        start = at + 1;
    }
    parts.push(&text[start..]);
    parts
}

/// The local path after `file:`, read leniently: an authority other than
/// `localhost` names another machine, a query or fragment ends the path, and
/// percent escapes are decoded when they are valid.
fn file_url_path(rest: &str) -> Option<String> {
    let path = match rest.strip_prefix("//") {
        Some(authority_and_path) => {
            let slash = authority_and_path.find('/')?;
            let (host, path) = authority_and_path.split_at(slash);
            if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
                return None;
            }
            path
        }
        None => rest,
    };
    let path = path.split(['?', '#']).next().unwrap_or_default();
    let decoded = aft_base::percent_decode::percent_decode(path).unwrap_or_else(|| path.to_owned());
    // A Windows file URL writes the drive after a slash: `file:///C:/x`.
    if cfg!(windows) {
        let bytes = decoded.as_bytes();
        if bytes.len() > 2 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':'
        {
            return Some(decoded[1..].to_owned());
        }
    }
    Some(decoded)
}

/// On Windows, a path starting with two separators names a network share;
/// resolving it would contact that machine. A URL's `//host` reaches here
/// once its scheme is split off.
fn skipped(text: &str) -> bool {
    cfg!(windows) && (text.starts_with("//") || text.starts_with("\\\\"))
}

fn strip_prefix_ignore_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    text.get(..prefix.len())
        .filter(|head| head.eq_ignore_ascii_case(prefix))
        .map(|_| &text[prefix.len()..])
}

#[cfg(test)]
#[path = "written_paths_tests.rs"]
mod tests;
