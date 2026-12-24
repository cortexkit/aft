//! What bash makes of one argument word: quotes removed, then braces, `~/`
//! and wildcards expanded against the folders on disk now.

use std::path::{Path, PathBuf};

use super::braces;

/// Names read from folders for one line.
const MAX_ENTRIES: usize = 20_000;
/// Words made for one line.
pub(super) const MAX_WORDS: usize = 4_000;

/// What to do where the scan can't tell what bash will do.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Reading {
    /// Give no answer for the word.
    Exact,
    /// Count every name that may match, and leave out what can't be read.
    Possible,
}

pub(super) struct Setting<'a> {
    /// The folder relative words start in, when known.
    pub cwd: Option<&'a Path>,
    /// The values of `~` and `$HOME`, and of `$PWD`, when known.
    pub home: Option<&'a str>,
    pub pwd: Option<&'a str>,
    /// Whether the shell expands braces.
    pub braces: bool,
    pub reading: Reading,
}

/// The words made of one word.
#[derive(Default)]
pub(super) struct Found {
    pub words: Vec<String>,
    /// One pattern matched several names. Bash sorts them by the language
    /// settings, so their order here may differ from the one it uses.
    pub unordered: bool,
    /// The physical folders whose names decided the words, and the places of
    /// those that don't exist.
    pub folders: Vec<PathBuf>,
    /// The physical places of the matches that aren't links.
    pub matched: Vec<PathBuf>,
}

/// What is left for the words of one line.
pub(super) struct Budget {
    entries: usize,
    words: usize,
    /// Whether a word holds more braces than the scan reads.
    pub(super) too_deep: bool,
}

impl Budget {
    pub(super) fn new() -> Self {
        Self {
            entries: MAX_ENTRIES,
            words: MAX_WORDS,
            too_deep: false,
        }
    }

    /// Whether another folder entry may be read.
    pub(super) fn entry(&mut self) -> Option<()> {
        self.entries = self.entries.checked_sub(1)?;
        Some(())
    }

    /// Whether `count` more words may be made.
    pub(super) fn words(&mut self, count: usize) -> Option<()> {
        self.words = self.words.checked_sub(count)?;
        Some(())
    }
}

#[derive(Clone, Copy)]
pub(super) struct Ch {
    pub(super) c: char,
    pub(super) quoted: bool,
}

/// An unquoted character that stands for any text, also for none. No word
/// holds it itself.
pub(super) const ANY: char = '\0';

impl Ch {
    /// Whether this is `c` with its special meaning.
    pub(super) fn is(self, c: char) -> bool {
        self.c == c && !self.quoted
    }

    pub(super) fn wild(self) -> bool {
        !self.quoted && matches!(self.c, '*' | '?' | '[' | ANY)
    }
}

pub(super) fn quoted(text: &str) -> impl Iterator<Item = Ch> + '_ {
    text.chars().map(|c| Ch { c, quoted: true })
}

pub(super) fn text(word: &[Ch]) -> String {
    word.iter().map(|ch| ch.c).collect()
}

/// The words bash makes of `raw`; `None` when the scan can't tell.
pub(super) fn expand(raw: &str, setting: &Setting<'_>, budget: &mut Budget) -> Option<Found> {
    let raws = if setting.braces {
        braces::spread(raw, budget)?
    } else if braces::any(raw) {
        // Shells disagree about braces here.
        return None;
    } else {
        vec![raw.to_owned()]
    };
    let mut found = Found::default();
    for raw in raws {
        let word = tilde(&raw, unquote(&raw, setting)?, setting)?;
        if word.iter().any(|ch| ch.wild()) {
            matches(&word, setting, budget, &mut found)?;
        } else {
            found.words.push(text(&word));
        }
    }
    budget.words(found.words.len())?;
    Some(found)
}

/// The characters of `raw` without its quotes, with `$HOME` and `$PWD`
/// replaced. `None` for any other expansion.
fn unquote(raw: &str, setting: &Setting<'_>) -> Option<Vec<Ch>> {
    if raw.starts_with('#') {
        return None;
    }
    let mut out = Vec::new();
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' => loop {
                match chars.next()? {
                    '\'' => break,
                    c => out.push(Ch { c, quoted: true }),
                }
            },
            '"' => loop {
                match chars.next()? {
                    '"' => break,
                    '`' => return None,
                    '$' => out.extend(quoted(variable(&mut chars, setting)?)),
                    '\\' => match chars.next()? {
                        '\n' => {}
                        c @ ('$' | '`' | '"' | '\\') => out.push(Ch { c, quoted: true }),
                        c => out.extend([
                            Ch {
                                c: '\\',
                                quoted: true,
                            },
                            Ch { c, quoted: true },
                        ]),
                    },
                    c => out.push(Ch { c, quoted: true }),
                }
            },
            '\\' => match chars.next()? {
                '\n' => {}
                c => out.push(Ch { c, quoted: true }),
            },
            '$' => {
                let value = variable(&mut chars, setting)?;
                // Bash splits an unquoted value and looks for wildcards in it.
                if !plain(value) {
                    return None;
                }
                out.extend(quoted(value));
            }
            '`' | '<' | '>' | '|' | '&' | ';' | '(' | ')' => return None,
            c if c.is_whitespace() => return None,
            c => out.push(Ch { c, quoted: false }),
        }
    }
    Some(out)
}

/// Whether an unquoted variable with this value stays the one word it is.
pub(super) fn plain(value: &str) -> bool {
    !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_alphanumeric() || "/._-+@%:=".contains(c))
}

/// The value of the variable whose `$` was just read.
fn variable<'a>(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    setting: &Setting<'a>,
) -> Option<&'a str> {
    let braced = chars.next_if_eq(&'{').is_some();
    let mut name = String::new();
    while let Some(c) = chars.next_if(|c| c.is_ascii_alphanumeric() || *c == '_') {
        name.push(c);
    }
    if braced {
        chars.next_if_eq(&'}')?;
    }
    match name.as_str() {
        "HOME" => setting.home,
        "PWD" => setting.pwd,
        _ => None,
    }
}

/// Replace a leading `~` or `~/`. `None` for another user's folder, for the
/// folders of the directory stack, and for a `~` after `=` or `:`, which
/// shells treat differently.
fn tilde(raw: &str, word: Vec<Ch>, setting: &Setting<'_>) -> Option<Vec<Ch>> {
    if word
        .windows(2)
        .any(|pair| matches!(pair[0].c, '=' | ':') && pair[1].is('~'))
    {
        return None;
    }
    if !word.first().is_some_and(|ch| ch.is('~')) {
        return Some(word);
    }
    // Any quote beside the `~` keeps it, also one around nothing.
    let after = raw.trim_start_matches("\\\n").strip_prefix('~');
    if after.is_none_or(|after| after.starts_with(['"', '\''])) {
        return Some(word);
    }
    if !word.get(1).is_none_or(|ch| ch.is('/')) {
        return None;
    }
    let home = setting.home?;
    Some(quoted(home).chain(word[1..].iter().copied()).collect())
}

/// Add the names that the pattern `word` matches, or the pattern itself when
/// it matches none.
pub(super) fn matches(
    word: &[Ch],
    setting: &Setting<'_>,
    budget: &mut Budget,
    found: &mut Found,
) -> Option<()> {
    let exact = setting.reading == Reading::Exact;
    let mut paths = vec![String::new()];
    let mut listed = false;
    let parts: Vec<&[Ch]> = word.split(|ch| ch.c == '/').collect();
    for (index, part) in parts.iter().enumerate() {
        let last = index + 1 == parts.len();
        if part.iter().any(|ch| ch.wild()) {
            listed = true;
            // Bash reads `[^a]` as `[!a]`, but dash doesn't. A setting without
            // braces stands for `sh`, which may be either.
            let negates = |pair: &[Ch]| pair[0].is('[') && pair[1].is('^');
            if exact && !setting.braces && part.windows(2).any(negates) {
                return None;
            }
            let pattern = Pattern::new(part);
            // Bash before 5.2 also gives `.` and `..`.
            if exact
                && [".", ".."]
                    .iter()
                    .any(|name| pattern.matches(name) != Match::No)
            {
                return None;
            }
            let mut next = Vec::new();
            for path in &paths {
                let names = names(path, &pattern, last, setting, budget, found)?;
                next.extend(names.into_iter().map(|name| format!("{path}{name}")));
                if next.len() > MAX_WORDS {
                    return None;
                }
            }
            paths = next;
        } else {
            let name = text(part);
            let mut next = Vec::new();
            for mut path in paths {
                path.push_str(&name);
                // After a pattern, bash keeps only the names that exist.
                if listed {
                    let place = absolute(&path, setting.cwd)?;
                    if exact && own_place(&place) {
                        return None;
                    }
                    if let Some(folder) = place.parent() {
                        let folder = super::super::resolve_on_disk(folder);
                        if !found.folders.contains(&folder) {
                            found.folders.push(folder);
                        }
                    }
                    let kept = if last && !name.is_empty() {
                        place.symlink_metadata().is_ok()
                    } else {
                        place.is_dir()
                    };
                    if !kept {
                        continue;
                    }
                }
                next.push(path);
            }
            paths = next;
        }
        if !last {
            paths.iter_mut().for_each(|path| path.push('/'));
        }
    }
    if paths.is_empty() && exact {
        paths.push(text(word));
    }
    paths.sort_unstable();
    found.unordered |= paths.len() > 1;
    found.words.extend(paths);
    Some(())
}

fn absolute(path: &str, cwd: Option<&Path>) -> Option<PathBuf> {
    if path.starts_with('/') {
        Some(path.into())
    } else {
        Some(cwd?.join(path))
    }
}

/// The physical places of the links that `path` runs through. Moving one of
/// them, or a folder above it, changes where `path` leads.
pub(super) fn links_on_the_way(path: &Path) -> Vec<PathBuf> {
    /// More links than the system follows in one path.
    const MAX_LINKS: usize = 40;
    let names = |path: &Path| -> Vec<_> {
        path.components()
            .rev()
            .map(|name| name.as_os_str().to_owned())
            .collect()
    };
    let mut links = Vec::new();
    let mut at = PathBuf::new();
    let mut pending = names(path);
    while let Some(name) = pending.pop() {
        if name == ".." {
            at.pop();
            continue;
        }
        at.push(name);
        if links.len() == MAX_LINKS {
            break;
        }
        if let Ok(target) = std::fs::read_link(&at) {
            links.push(at.clone());
            at.pop();
            pending.extend(names(&target));
        }
    }
    links
}

/// Whether `path` leads to a folder that is another one for each process, or
/// goes by a file's number, where names may not show up in their folder.
pub(super) fn own_place(path: &Path) -> bool {
    aft_base::path_resolution::reaches_own_process(path)
        || aft_base::path_aliases::unknown_place_on_the_way(path).is_some()
        || std::fs::canonicalize(path)
            .is_ok_and(|path| path.starts_with("/proc") || path.starts_with("/dev"))
}

/// The names in the folder written as `path` that `pattern` matches.
fn names(
    path: &str,
    pattern: &Pattern,
    last: bool,
    setting: &Setting<'_>,
    budget: &mut Budget,
    found: &mut Found,
) -> Option<Vec<String>> {
    use std::io::ErrorKind::{NotADirectory, NotFound};

    let unknown = || (setting.reading == Reading::Possible).then(Vec::new);
    let Some(folder) = absolute(path, setting.cwd) else {
        return unknown();
    };
    if own_place(&folder) {
        return unknown();
    }
    found.folders.extend(links_on_the_way(&folder));
    let folder = match std::fs::canonicalize(&folder) {
        Ok(folder) => folder,
        Err(error) if matches!(error.kind(), NotFound | NotADirectory) => {
            // An earlier command may still make it.
            found.folders.push(super::super::resolve_on_disk(&folder));
            return Some(Vec::new());
        }
        Err(_) => return unknown(),
    };
    let entries = match std::fs::read_dir(&folder) {
        Ok(entries) => entries,
        Err(error) if error.kind() == NotADirectory => return Some(Vec::new()),
        Err(_) => return unknown(),
    };
    let mut names = Vec::new();
    for entry in entries {
        budget.entry()?;
        let (Ok(name), Ok(kind)) = entry
            .map(|entry| (entry.file_name().into_string(), entry.file_type()))
            .ok()?
        else {
            match setting.reading {
                Reading::Exact => return None,
                Reading::Possible => continue,
            }
        };
        match pattern.matches(&name) {
            Match::No => continue,
            Match::Unsure if setting.reading == Reading::Exact => return None,
            Match::Unsure | Match::Yes => {}
        }
        if last && !kind.is_symlink() {
            found.matched.push(folder.join(&name));
        }
        names.push(name);
    }
    found.folders.push(folder);
    Some(names)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Match {
    Yes,
    No,
    /// It depends on the shell's language settings.
    Unsure,
}

impl Match {
    fn of(yes: bool) -> Self {
        if yes {
            Match::Yes
        } else {
            Match::No
        }
    }
}

enum Token {
    /// `*`
    Run,
    /// `?`
    One,
    /// `[…]`
    Set(Set),
    Char(char),
}

#[derive(Default)]
struct Set {
    negated: bool,
    single: Vec<char>,
    ranges: Vec<(char, char)>,
    /// Character classes and the like.
    unsure: bool,
}

/// A wildcard pattern for one name.
pub(super) struct Pattern {
    /// `None` when it can't be read, such as an unclosed `[`.
    tokens: Option<Vec<Token>>,
    /// Whether a leading `.` must be written out.
    guards_dot: bool,
}

impl Pattern {
    fn new(part: &[Ch]) -> Self {
        Self {
            tokens: tokens(part),
            guards_dot: !part.first().is_some_and(|ch| ch.is(ANY)),
        }
    }

    /// The pattern `text` of `find -name`, which gets it without quotes.
    pub(super) fn of_find(text: &str) -> Self {
        let part: Vec<_> = text.chars().map(|c| Ch { c, quoted: false }).collect();
        Self {
            tokens: tokens(&part).filter(|_| !text.contains('\\')),
            guards_dot: false,
        }
    }

    pub(super) fn matches(&self, name: &str) -> Match {
        let Some(tokens) = &self.tokens else {
            return Match::Unsure;
        };
        if self.guards_dot && name.starts_with('.') {
            match tokens.first() {
                Some(Token::Char('.')) => {}
                _ => return Match::No,
            }
        }
        // Some builds of bash for macOS take `e` and an accent for `é`.
        let one_letter = |token: &Token| match token {
            Token::Char(c) => !c.is_ascii(),
            Token::One | Token::Set(_) => true,
            Token::Run => false,
        };
        if cfg!(target_os = "macos") && !name.is_ascii() && tokens.iter().any(one_letter) {
            return Match::Unsure;
        }
        let name: Vec<char> = name.chars().collect();
        match (walk(tokens, &name, false), walk(tokens, &name, true)) {
            (true, _) => Match::Yes,
            (false, false) => Match::No,
            (false, true) => Match::Unsure,
        }
    }
}

fn tokens(part: &[Ch]) -> Option<Vec<Token>> {
    let mut out = Vec::new();
    let mut index = 0;
    while let Some(ch) = part.get(index) {
        index += 1;
        if !ch.wild() {
            out.push(Token::Char(ch.c));
            continue;
        }
        if ch.c != '[' {
            out.push(if ch.c == '?' { Token::One } else { Token::Run });
            continue;
        }
        let mut set = Set::default();
        if part.get(index).is_some_and(|ch| ch.is('!') || ch.is('^')) {
            set.negated = true;
            index += 1;
        }
        let first = index;
        loop {
            let ch = *part.get(index)?;
            index += 1;
            if ch.is(']') && index > first + 1 {
                break;
            }
            let class = ch.is('[') && part.get(index).is_some_and(|ch| ":=.".contains(ch.c));
            if class || ch.is(ANY) {
                set.unsure = true;
            }
            let end = part.get(index + 1).filter(|end| !end.is(']'));
            match (part.get(index), end) {
                (Some(dash), Some(end)) if dash.is('-') => {
                    set.ranges.push((ch.c, end.c));
                    index += 2;
                }
                _ => set.single.push(ch.c),
            }
        }
        // A class ends with its own `]`, which may be read as the set's end
        // here. The whole pattern is unknown then.
        if set.unsure {
            return None;
        }
        out.push(Token::Set(set));
    }
    Some(out)
}

impl Set {
    fn matches(&self, c: char) -> Match {
        let ascii = |c: &char| c.is_ascii();
        if !(c.is_ascii()
            && self.single.iter().all(ascii)
            && self
                .ranges
                .iter()
                .all(|(from, to)| ascii(from) && ascii(to)))
        {
            return Match::Unsure;
        }
        let mut unsure = false;
        let mut yes = self.single.contains(&c);
        for &(from, to) in &self.ranges {
            let all = |test: fn(&char) -> bool| test(&from) && test(&to);
            if all(char::is_ascii_digit)
                || (all(char::is_ascii_lowercase) && !c.is_ascii_uppercase())
                || (all(char::is_ascii_uppercase) && !c.is_ascii_lowercase())
            {
                yes |= (from..=to).contains(&c);
            } else {
                // Some languages sort `B` between `a` and `c`.
                unsure = true;
            }
        }
        match (yes, unsure) {
            (true, _) => Match::of(!self.negated),
            (false, true) => Match::Unsure,
            (false, false) => Match::of(self.negated),
        }
    }
}

/// Wildcard matching with a step back to the last `*`. `lenient` counts a
/// character that may match as one that does.
fn walk(pattern: &[Token], name: &[char], lenient: bool) -> bool {
    let fits = |token: &Token, c: char| {
        let found = match token {
            Token::Run => return false,
            // Without a language setting, a letter such as `ü` counts as two.
            Token::One if !c.is_ascii() => Match::Unsure,
            Token::One => Match::Yes,
            Token::Set(set) => set.matches(c),
            Token::Char(wanted) => Match::of(*wanted == c),
        };
        found == Match::Yes || (lenient && found == Match::Unsure)
    };
    let (mut p, mut n) = (0, 0);
    let mut star = None;
    while n < name.len() {
        match pattern.get(p) {
            Some(Token::Run) => {
                p += 1;
                star = Some((p, n));
            }
            Some(token) if fits(token, name[n]) => {
                p += 1;
                n += 1;
            }
            _ => {
                let Some((after, from)) = star else {
                    return false;
                };
                p = after;
                n = from + 1;
                star = Some((after, n));
            }
        }
    }
    pattern[p..].iter().all(|token| matches!(token, Token::Run))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(raw: &str, cwd: &Path) -> Option<Vec<String>> {
        let setting = Setting {
            cwd: Some(cwd),
            home: Some("/home/me"),
            pwd: Some("/work dir"),
            braces: true,
            reading: Reading::Exact,
        };
        expand(raw, &setting, &mut Budget::new()).map(|found| found.words)
    }

    #[test]
    fn a_word_becomes_the_words_bash_makes_of_it() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        std::fs::create_dir_all(dir.join("sub/deep")).unwrap();
        for name in [
            "a.md", "b.md", "C.md", "1.txt", "2.txt", ".hidden", "sub/x.md", "it's",
        ] {
            std::fs::write(dir.join(name), "").unwrap();
        }
        for (raw, expected) in [
            ("*.md", &["C.md", "a.md", "b.md"][..]),
            ("?.txt", &["1.txt", "2.txt"]),
            ("[12].txt", &["1.txt", "2.txt"]),
            ("[0-1].txt", &["1.txt"]),
            ("[!1].txt", &["2.txt"]),
            ("i*", &["it's"]),
            (".h*", &[".hidden"]),
            ("*/x.md", &["sub/x.md"]),
            ("*/", &["sub/"]),
            ("s*/*", &["sub/deep", "sub/x.md"]),
            // A pattern without a match stays as it is.
            ("*.none", &["*.none"]),
            ("*/none", &["*/none"]),
            ("'*'.md", &["*.md"]),
            ("\\*.md", &["*.md"]),
            ("x/{a,b}/y", &["x/a/y", "x/b/y"]),
            ("{a,b{1,2}}c", &["ac", "b1c", "b2c"]),
            ("{1..3}{a..b}", &["1a", "1b", "2a", "2b", "3a", "3b"]),
            ("{b..a}", &["b", "a"]),
            ("{}", &["{}"]),
            ("'{a,b}'", &["{a,b}"]),
            ("{a,b}*", &["a.md", "b.md"]),
            ("~", &["/home/me"]),
            ("~/x", &["/home/me/x"]),
            ("{~/x,y}", &["/home/me/x", "y"]),
            ("'~/x'", &["~/x"]),
            ("\"$PWD/x y\"", &["/work dir/x y"]),
            ("${HOME}/x", &["/home/me/x"]),
        ] {
            let found = words(raw, dir);
            let expected: Vec<_> = expected.iter().map(|word| (*word).to_owned()).collect();
            assert_eq!(found, Some(expected), "{raw}");
        }
        for raw in [
            // The letters in between depend on the language settings.
            "[a-b].md",
            "[[:alpha:]].md",
            "[a-",
            ".*",
            ".?",
            "{a",
            "{a}",
            "{01..3}",
            "{1..9..2}",
            "{a,}",
            "~root/x",
            "~+/x",
            "a=~/x",
            "$PWD/x",
            "$OTHER",
            "\"$1\"",
            "${HOME%x}",
            "$(ls)",
            "`ls`",
            "a|b",
            "@(a|b)",
        ] {
            assert_eq!(words(raw, dir), None, "{raw}");
        }
    }
}
