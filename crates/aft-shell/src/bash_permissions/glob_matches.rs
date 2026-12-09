//! The files a path pattern matches now, for the scan's folder check.
//!
//! A pattern's matches all start with its fixed part, which the scan checks
//! like a plain path. A match that is a symlink can still lead elsewhere:
//! with `lnk -> ../other`, `cp rc l*/` copies into `../other`. So the scan
//! lists the folder the way bash expands the pattern and checks every match
//! that may go through a symlink: one whose matched name is a symlink, or
//! one that continues past the matched name with a component the listing
//! didn't check. The listing is bounded; past the bound the matches are
//! unknown.

use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

/// Folder entries read for one pattern.
const MAX_ENTRIES: usize = 20_000;
/// Paths kept while walking one pattern.
const MAX_PATHS: usize = 2_000;
/// Wall time for one pattern.
const DEADLINE: Duration = Duration::from_millis(250);

/// The matches of the absolute pattern `pattern` that may lead through a
/// symlink, or `None` when the listing passes its bounds or a folder can't
/// be read for a reason other than not existing.
pub(super) fn linked_matches(pattern: &Path) -> Option<Vec<PathBuf>> {
    let started = Instant::now();
    let mut entries = 0;
    // Each path with whether a symlink or an unchecked name led to it.
    let mut paths = vec![(PathBuf::new(), false)];
    let mut globbed = false;
    let components: Vec<Component<'_>> = pattern.components().collect();
    for (index, component) in components.iter().enumerate() {
        let last = index + 1 == components.len();
        let text = match component {
            Component::Normal(name) => name.to_str()?,
            other => {
                for (path, _) in &mut paths {
                    path.push(other.as_os_str());
                }
                continue;
            }
        };
        if !text.contains(['*', '?', '[']) {
            // A fixed name after a pattern isn't looked up, so it may be a
            // symlink too.
            for (path, linked) in &mut paths {
                path.push(text);
                *linked |= globbed;
            }
            continue;
        }
        globbed = true;
        let mut next = Vec::new();
        for (folder, linked) in paths {
            // A match of the components so far that isn't a folder (or
            // doesn't exist) has no names below it.
            if !folder.is_dir() {
                continue;
            }
            let listing = std::fs::read_dir(&folder).ok()?;
            for entry in listing {
                entries += 1;
                if entries > MAX_ENTRIES || started.elapsed() > DEADLINE {
                    return None;
                }
                let entry = entry.ok()?;
                let name = entry.file_name();
                // A name that isn't UTF-8 can't be compared here, so it
                // counts as a match.
                let matched = name
                    .to_str()
                    .is_none_or(|name| component_matches(text, name));
                if !matched {
                    continue;
                }
                let symlink = entry.file_type().ok()?.is_symlink();
                // A last name that isn't a symlink stays in its folder.
                if last && !(linked || symlink) {
                    continue;
                }
                next.push((folder.join(&name), linked || symlink));
                if next.len() > MAX_PATHS {
                    return None;
                }
            }
        }
        paths = next;
    }
    Some(
        paths
            .into_iter()
            .filter(|(_, linked)| *linked)
            .map(|(path, _)| path)
            .collect(),
    )
}

/// Whether bash's filename expansion can match `name` with the pattern
/// `component`. A name starting with `.` needs the pattern to start with a
/// `.` (or, to stay on the safe side, a bracket expression). Every bracket
/// expression counts as matching any one character, so the result may
/// include names bash wouldn't match, never the other way round.
fn component_matches(component: &str, name: &str) -> bool {
    if name.starts_with('.') && !component.starts_with(['.', '[']) {
        return false;
    }
    let name: Vec<char> = name.chars().collect();
    matches(&tokens(component), &name)
}

enum Token {
    /// `*`: any run of characters.
    Run,
    /// `?` or a bracket expression: any one character.
    One,
    Char(char),
}

fn tokens(pattern: &str) -> Vec<Token> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut out = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        match chars[index] {
            '*' => out.push(Token::Run),
            '?' => out.push(Token::One),
            // `]` right after `[` is part of the set, so the search for the
            // closing one starts one further.
            '[' => match chars[index + 1..].iter().skip(1).position(|&ch| ch == ']') {
                Some(close) => {
                    out.push(Token::One);
                    index += close + 2;
                }
                None => out.push(Token::Char('[')),
            },
            ch => out.push(Token::Char(ch)),
        }
        index += 1;
    }
    out
}

/// Wildcard matching with the usual backtrack to the last `*`, so the time
/// stays proportional to the pattern times the name.
fn matches(pattern: &[Token], name: &[char]) -> bool {
    let (mut p, mut n) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while n < name.len() {
        match pattern.get(p) {
            Some(Token::Run) => {
                star = Some((p, n));
                p += 1;
            }
            Some(Token::One) => {
                p += 1;
                n += 1;
            }
            Some(Token::Char(ch)) if *ch == name[n] => {
                p += 1;
                n += 1;
            }
            _ => match star {
                Some((star_p, star_n)) => {
                    p = star_p + 1;
                    n = star_n + 1;
                    star = Some((star_p, star_n + 1));
                }
                None => return false,
            },
        }
    }
    pattern[p..].iter().all(|token| matches!(token, Token::Run))
}

#[cfg(test)]
mod tests {
    use super::component_matches;

    #[test]
    fn components_match_the_way_bash_expands_them() {
        for (pattern, name) in [
            ("l*", "lnk"),
            ("[l]nk", "lnk"),
            ("*k", "lnk"),
            ("ln?", "lnk"),
            ("?nk", "änk"),
            (".*", ".hidden"),
            ("[.]x", ".x"),
        ] {
            assert!(component_matches(pattern, name), "{pattern} {name}");
        }
        for (pattern, name) in [("*", ".hidden"), ("l*", "other"), ("?", "ab")] {
            assert!(!component_matches(pattern, name), "{pattern} {name}");
        }
    }
}
