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
//!
//! The check before a sandbox escape compares paths with protected files,
//! which may lie in the pattern's own folder: `~/.s*` matches `~/.ssh`. So
//! while it collects its targets, every match is returned. Of more plain
//! matches than the listing keeps, their whole folder is returned instead.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use super::scan::ProcessPath;

/// Folder entries read for one pattern.
const MAX_ENTRIES: usize = 20_000;
/// Paths kept while walking one pattern.
const MAX_PATHS: usize = 2_000;
/// Wall time for one pattern.
const DEADLINE: Duration = Duration::from_millis(250);
/// Folder entries read, folders opened and matches kept for all the
/// patterns of one scan together, in every working folder it may use.
const SCAN_ENTRIES: usize = 40_000;
/// Wall time for listing all the patterns of one scan.
const SCAN_DEADLINE: Duration = Duration::from_millis(500);

/// The matches of a pattern that the caller must check, or `None` when
/// the listing stops before its end, and the process folders found by then
/// that the pattern goes on in.
type Matches = (Option<Vec<PathBuf>>, Vec<ProcessPath>);

/// What is left for listing patterns in the scan running on this thread.
struct Budget {
    entries: usize,
    deadline: Instant,
    /// Each pattern's result, so a pattern written many times, or checked
    /// from several working folders that give the same path, is listed once.
    listed: HashMap<PathBuf, Matches>,
}

thread_local! {
    static BUDGET: RefCell<Option<Budget>> = const { RefCell::new(None) };
    #[cfg(all(test, unix))]
    static FROZEN_NOW: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
}

fn now() -> Instant {
    #[cfg(all(test, unix))]
    if let Some(now) = FROZEN_NOW.with(std::cell::Cell::get) {
        return now;
    }
    Instant::now()
}

/// Freeze the listing clock on this thread so only the entry limits apply.
#[cfg(all(test, unix))]
pub(super) fn with_frozen_clock<T>(run: impl FnOnce() -> T) -> T {
    struct Restore(Option<Instant>);
    impl Drop for Restore {
        fn drop(&mut self) {
            FROZEN_NOW.set(self.0);
        }
    }
    let _restore = Restore(FROZEN_NOW.replace(Some(now())));
    run()
}

/// Runs one scan with a fresh listing budget shared by all its patterns. A
/// scan nested in one already running shares that one's budget. Once it is
/// spent, every further pattern is unknown, which asks like a path in an
/// unknown directory.
pub(super) fn with_scan_budget<T>(scan: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            if self.0 {
                BUDGET.with(|budget| *budget.borrow_mut() = None);
            }
        }
    }
    let fresh = BUDGET.with(|budget| {
        let mut budget = budget.borrow_mut();
        if budget.is_some() {
            return false;
        }
        *budget = Some(Budget {
            entries: SCAN_ENTRIES,
            deadline: now() + SCAN_DEADLINE,
            listed: HashMap::new(),
        });
        true
    });
    let _restore = Restore(fresh);
    scan()
}

/// The matches of `pattern` in the physical path `folder` that may lead
/// through a symlink (for a sandbox escape, every match), or `None` when the
/// listing passes its bounds (its own,
/// or what is left of the scan's budget) or a folder can't be read for a
/// reason other than not existing.
pub(super) fn linked_matches(folder: &Path, pattern: &str) -> Matches {
    let place = folder.join(pattern);
    let started = now();
    let mut scan_left = usize::MAX;
    let mut deadline = started + DEADLINE;
    let budgeted = BUDGET.with(|budget| {
        let budget = budget.borrow();
        let budget = budget.as_ref()?;
        Some((
            budget.listed.get(&place).cloned(),
            budget.entries,
            budget.deadline,
        ))
    });
    if let Some((listed, entries, scan_deadline)) = budgeted {
        if let Some((links, process)) = listed {
            // The caller resolves every match again for this word, which
            // counts against the budget as on the first listing.
            let count = links.as_ref().map_or(0, Vec::len);
            if count > entries || now() > scan_deadline {
                return (None, process);
            }
            BUDGET.with(|budget| {
                if let Some(budget) = budget.borrow_mut().as_mut() {
                    budget.entries -= count;
                }
            });
            return (links, process);
        }
        scan_left = entries;
        deadline = deadline.min(scan_deadline);
    }
    let mut used = 0;
    let mut process = Vec::new();
    let links = list(
        folder,
        pattern,
        scan_left,
        deadline,
        &mut used,
        &mut process,
    );
    let result = (links, process);
    BUDGET.with(|budget| {
        if let Some(budget) = budget.borrow_mut().as_mut() {
            budget.entries = budget.entries.saturating_sub(used);
            budget.listed.insert(place, result.clone());
        }
    });
    result
}

/// [`linked_matches`] within [`MAX_ENTRIES`] entries read for this pattern,
/// `scan_left` of the scan's budget (folders opened, entries read and
/// matches returned, counted in `used`) and `deadline`.
fn list(
    folder: &Path,
    pattern: &str,
    scan_left: usize,
    deadline: Instant,
    used: &mut usize,
    process: &mut Vec<ProcessPath>,
) -> Option<Vec<PathBuf>> {
    let mut entries = 0;
    let mut spend = |count: usize, entry: bool| {
        *used += count;
        if entry {
            entries += count;
        }
        entries <= MAX_ENTRIES && *used <= scan_left && now() <= deadline
    };
    if !spend(0, false) {
        return None;
    }
    let all = super::scan::capturing_omitted_targets();
    // Each path with whether a symlink or an unchecked name led to it.
    let mut paths = vec![(folder.to_owned(), false)];
    let mut globbed = false;
    // The folders whose plain matches were too many to return.
    let mut whole = Vec::new();
    let components: Vec<Component<'_>> = Path::new(pattern).components().collect();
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
        let mut searched = Vec::new();
        for (folder, linked) in paths {
            // Opening a folder counts against the scan's budget.
            if !spend(1, false) {
                return None;
            }
            // The shell finds other files in a process folder, so nothing is
            // listed there. Only a link leads to one: the other folders are
            // physical paths, as the one the pattern starts in is.
            let place = if linked {
                match super::scan::resolve_physical(&folder) {
                    Some(folder) => ProcessPath::in_proc(&folder, text),
                    // The final `/` stands for everything in the folder.
                    None => ProcessPath::of(&folder.join("")),
                }
            } else {
                ProcessPath::in_proc(&folder, text)
            };
            if let Some(place) = place {
                process.push(place);
                continue;
            }
            // A match of the components so far that isn't a folder (or
            // doesn't exist) has no names below it.
            if !folder.is_dir() {
                continue;
            }
            let listing = std::fs::read_dir(&folder).ok()?;
            if last && all {
                searched.push(folder.clone());
            }
            for entry in listing {
                if !spend(1, true) {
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
                if last && !(linked || symlink || (all && whole.is_empty())) {
                    continue;
                }
                next.push((folder.join(&name), linked || symlink));
                if next.len() > MAX_PATHS && last && all && whole.is_empty() {
                    next.retain(|(_, linked)| *linked);
                    whole.push(folder.clone());
                }
                if next.len() > MAX_PATHS {
                    return None;
                }
            }
        }
        if !whole.is_empty() {
            whole = searched;
        }
        paths = next;
    }
    for folder in &whole {
        use crate::access_policy::{AccessOperation::*, GrantKind::Subtree};
        // The caller may count each match as one file, and here the matches
        // stand for everything in the folder.
        super::scan::record_omitted_target(folder, Read, Subtree);
        super::scan::record_omitted_target(folder, Write, Subtree);
    }
    let linked: Vec<PathBuf> = paths
        .into_iter()
        .filter(|(_, linked)| *linked || all)
        .map(|(path, _)| path)
        .chain(whole)
        .collect();
    // The caller resolves every match it gets, which counts too.
    spend(linked.len(), false).then_some(linked)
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
    while index < chars.len() && !super::scan_limit::expired() {
        match chars[index] {
            '*' => out.push(Token::Run),
            '?' => out.push(Token::One),
            '[' => match bracket_len(&chars[index..]) {
                Some(len) => {
                    out.push(Token::One);
                    index += len - 1;
                }
                None => out.push(Token::Char('[')),
            },
            ch => out.push(Token::Char(ch)),
        }
        index += 1;
    }
    out
}

/// The length of the bracket expression at the start of `chars` (which
/// starts with `[`), up to and including its closing `]`; `None` when it
/// has none, and bash reads the `[` as itself. A `]` first in the set (after
/// an optional `!` or `^`) belongs to the set, and so does every `]` inside
/// a class `[:alpha:]`, an equivalence class `[=a=]` or a collating symbol
/// `[.a.]`.
fn bracket_len(chars: &[char]) -> Option<usize> {
    let mut index = 1;
    if matches!(chars.get(index), Some('!' | '^')) {
        index += 1;
    }
    if chars.get(index) == Some(&']') {
        index += 1;
    }
    while index < chars.len() {
        match chars[index] {
            ']' => return Some(index + 1),
            '\\' => index += 2,
            '[' if matches!(chars.get(index + 1), Some(':' | '=' | '.')) => {
                if super::scan_limit::expired() {
                    return None;
                }
                let kind = chars[index + 1];
                let close = chars[index + 2..]
                    .windows(2)
                    .position(|pair| pair[0] == kind && pair[1] == ']');
                match close {
                    Some(close) => index += close + 4,
                    // An unclosed class is read as plain characters.
                    None => index += 1,
                }
            }
            _ => index += 1,
        }
    }
    None
}

/// Whether the pattern `component` can match the name of a process folder in
/// `/proc`: a number, `self` or `thread-self`.
pub(super) fn matches_process(component: &str) -> bool {
    let number = tokens(component)
        .iter()
        .all(|token| !matches!(token, Token::Char(ch) if !ch.is_ascii_digit()));
    number
        || ["self", "thread-self"]
            .iter()
            .any(|name| component_matches(component, name))
}

/// Whether the glob pattern `component` can match the name `..`, which
/// bash matches only with a pattern that starts with a literal `.`. Every
/// bracket expression counts as matching any one character.
pub(super) fn matches_dot_dot(component: &str) -> bool {
    component.starts_with('.') && matches(&tokens(component), &['.', '.'])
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
