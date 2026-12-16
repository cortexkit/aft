use super::{resolve, Path};
use crate::bash_permissions::copy_options;

const LIST_FILE_OPTIONS: &[&str] = &["files0-from", "files-from", "pathspec-from-file"];
pub(super) const TAR_SHORT_VALUES: &str = "bCfFHIKLNQTXg";
pub(super) const BSD_TAR_SHORT_VALUES: &str = "bCfIsTWX";

pub(super) fn program_family(program: &str) -> &str {
    match program {
        "gcp" | "uu-cp" => "cp",
        "gcpio" | "bsdcpio" => "cpio",
        "gdu" | "uu-du" => "du",
        "gfind" => "find",
        "ggrep" => "grep",
        "gtar" | "bsdtar" => "tar",
        "gsort" => "sort",
        "gwc" => "wc",
        "gxargs" => "xargs",
        _ => program,
    }
}

pub(super) fn short_values(program: &str) -> Option<&'static str> {
    Some(match program {
        "grep" => "ABCDdefm",
        "rg" => "ABCEefgjMmrtT",
        "tar" => TAR_SHORT_VALUES,
        "zip" => "bintxO",
        "cpio" => "CEFHIO",
        "cp" => "St",
        "sort" => "kSoTt",
        _ => return None,
    })
}

pub(super) fn unresolved(program: &str, words: &[Option<String>], cwd: Option<&Path>) -> bool {
    let bsd_tar = matches!(program, "tar" | "bsdtar");
    let program = program_family(program);
    // On systems where tar is bsdtar, -L is a flag rather than an option
    // that consumes a value, and -I is another name for -T.
    (bsd_tar
        && unresolved_args(
            program,
            &Args::read(program, words, BSD_TAR_SHORT_VALUES),
            words,
            cwd,
            true,
        ))
        || unresolved_args(
            program,
            &Args::read(program, words, short_values(program).unwrap_or_default()),
            words,
            cwd,
            false,
        )
}

fn unresolved_args(
    program: &str,
    args: &Args<'_>,
    words: &[Option<String>],
    cwd: Option<&Path>,
    bsd_tar: bool,
) -> bool {
    // These options and stdin readers take names from data the shell scan
    // cannot inspect. Require one-time approval rather than opening that data.
    if args.has_long(LIST_FILE_OPTIONS)
        || match program {
            "tar" => args.has_short('T') || (bsd_tar && args.has_short('I')),
            "zip" => args.has_short('@') || args.has_long(&["names-stdin"]),
            "cpio" => {
                args.has_short('o')
                    || args.has_short('p')
                    || args.has_long(&["create", "pass-through"])
            }
            "find" => words.iter().flatten().any(|word| word == "-files0-from"),
            "xargs" => true,
            _ => false,
        }
    {
        return true;
    }

    let reads_tree = |paths: &[&str], implicit| {
        (implicit && paths.is_empty()) || paths.iter().any(|path| possible_directory(path, cwd))
    };

    // A named directory is not enough to check these recursive reads: a tool
    // that follows links may read files outside the directory it was given.
    match program {
        "grep"
            if args.has_short('R')
                || args.has_short('S')
                || args.has_long(&["dereference-recursive"]) =>
        {
            reads_tree(args.search_paths(), true)
        }
        "find" => follows_find(words, cwd),
        "rg" if args.has_short('L') || args.has_long(&["follow"]) => {
            reads_tree(args.search_paths(), true)
        }
        "cp" => {
            let gnu = copy_options::readings(program, words);
            let conservative = gnu.is_none()
                && (args.has_short('r')
                    || args.has_short('R')
                    || args.has_short('a')
                    || args.has_long(&["recursive", "archive"]))
                && (args.has_short('H')
                    || args.has_short('L')
                    || args.has_long(&["dereference", "dereference-command-line"]))
                && reads_tree(&args.operands, false);
            let bsd = gnu
                .is_none()
                .then(|| copy_options::bsd_cp_reading(words))
                .flatten();
            gnu.into_iter().flatten().chain(bsd).any(|reading| {
                reading.has(&["-r", "-R", "-a", "--recursive", "--archive"])
                    && reading.has(&["-L", "-H", "--dereference", "--dereference-command-line"])
                    && reading.split().is_some_and(|(_, sources)| {
                        sources
                            .iter()
                            .flatten()
                            .any(|path| possible_directory(path, cwd))
                    })
            }) || conservative
        }
        "du" if args.has_short('L') || args.has_long(&["dereference"]) => {
            reads_tree(&args.operands, true)
        }
        "zip" if !args.zip_stores_links || args.zip_disables_store_links => {
            // Pattern recursion starts at the current folder rather than at
            // a directory supplied as an operand.
            args.has_short('R')
                || args.has_long(&["recurse-patterns"])
                || ((args.has_short('r') || args.has_long(&["recurse-paths"]))
                    && reads_tree(args.operands.get(1..).unwrap_or_default(), false))
        }
        "tar"
            if args.has_short('h')
                || args.has_long(&["dereference"])
                || (bsd_tar && args.has_short('L')) =>
        {
            // After -C, an operand may be relative to a different directory.
            args.has_short('C') || args.has_long(&["directory"]) || reads_tree(&args.operands, true)
        }
        _ => false,
    }
}

fn possible_directory(word: &str, cwd: Option<&Path>) -> bool {
    if word.is_empty() || word == "-" {
        return false;
    }
    // A missing operand may be created by an earlier command in the line.
    resolve(word, cwd).is_none_or(|path| path.is_dir() || !path.exists())
}

fn follows_find(words: &[Option<String>], cwd: Option<&Path>) -> bool {
    let mut rooted = false;
    let mut follows = false;
    let mut directory = false;
    let mut words = words.iter().flatten().map(String::as_str);
    while let Some(word) = words.next() {
        match word {
            "-D" if !rooted => {
                words.next();
            }
            "-O0" | "-O1" | "-O2" | "-O3" | "--" if !rooted => {}
            word if !rooted && word.starts_with("-D") => {}
            word if !rooted && find_flags(word) => follows |= word.contains('L'),
            "-f" => {
                rooted = true;
                directory |= words
                    .next()
                    .is_some_and(|word| possible_directory(word, cwd));
            }
            word if word.starts_with(['-', '(', '!', ')', ',']) => {
                follows |= word == "-follow" || words.any(|word| word == "-follow");
                break;
            }
            _ => {
                rooted = true;
                directory |= possible_directory(word, cwd);
            }
        }
    }
    follows && (!rooted || directory)
}

fn find_flags(word: &str) -> bool {
    word.strip_prefix('-').is_some_and(|flags| {
        !flags.is_empty() && flags.chars().all(|flag| "HLPEXdsx".contains(flag))
    })
}

#[derive(Default)]
struct Args<'a> {
    program: &'a str,
    short: Vec<char>,
    long: Vec<&'a str>,
    operands: Vec<&'a str>,
    zip_stores_links: bool,
    zip_disables_store_links: bool,
}

impl<'a> Args<'a> {
    fn read(program: &'a str, words: &'a [Option<String>], short_values: &str) -> Self {
        // Skip values rather than mistaking a pattern or archive name for
        // option letters. Short options can share a word up to its first value.
        let mut args = Self {
            program,
            ..Self::default()
        };
        let mut words = words.iter().flatten().map(String::as_str).peekable();
        if program == "tar" {
            if let Some(letters) = words.next_if(|word| !word.starts_with('-')) {
                // Traditional tar uses a first word of option letters, with
                // each value in a separate word after the whole bundle.
                for letter in letters.chars() {
                    args.short.push(letter);
                    if short_values.contains(letter) {
                        words.next();
                    }
                }
            }
        }
        while let Some(word) = words.next() {
            if word == "--" {
                args.operands.extend(words);
                break;
            }
            if let Some(long) = word.strip_prefix("--") {
                let (name, value) = long
                    .split_once('=')
                    .map_or((long, None), |(n, v)| (n, Some(v)));
                args.long.push(name);
                if program == "zip" {
                    args.zip_stores_links |= name == "symlinks";
                    args.zip_disables_store_links |= name == "symlinks-";
                }
                if value.is_none() && takes_long_value(program, name) {
                    words.next();
                }
            } else if let Some(short) = word.strip_prefix('-').filter(|short| !short.is_empty()) {
                let mut letters = short.chars().peekable();
                while let Some(letter) = letters.next() {
                    args.short.push(letter);
                    if program == "zip" && letter == 'y' {
                        // zip allows a trailing dash to turn off a switch.
                        let disabled = letters.peek() == Some(&'-');
                        args.zip_stores_links |= !disabled;
                        args.zip_disables_store_links |= disabled;
                    }
                    if short_values.contains(letter) {
                        if letters.peek().is_none() {
                            words.next();
                        }
                        break;
                    }
                }
            } else {
                args.operands.push(word);
            }
        }
        args
    }

    fn has_short(&self, letter: char) -> bool {
        self.short.contains(&letter)
    }

    fn has_long(&self, names: &[&str]) -> bool {
        self.long.iter().any(|name| {
            names.contains(name)
                || (!name.is_empty()
                    && !exact_option(self.program, name)
                    && names.iter().any(|listed| {
                        supports_prefix(self.program, listed) && listed.starts_with(name)
                    }))
        })
    }

    fn search_paths(&self) -> &[&'a str] {
        if self.has_short('e') || self.has_short('f') || self.has_long(&["regexp", "file", "files"])
        {
            &self.operands
        } else {
            // Without a pattern option the first positional word is the pattern.
            self.operands.get(1..).unwrap_or_default()
        }
    }
}

fn supports_prefix(program: &str, option: &str) -> bool {
    // The full names are checked for every program. Abbreviations only
    // apply where the program accepts them and actually has the option.
    match option {
        "files0-from" => matches!(program, "sort" | "wc" | "du"),
        "files-from" => matches!(program, "tar" | "file"),
        "pathspec-from-file" => program == "git",
        _ => matches!(program, "cp" | "cpio" | "du" | "grep" | "tar" | "zip"),
    }
}

fn exact_option(program: &str, name: &str) -> bool {
    takes_long_value(program, name)
        || crate::bash_permissions::working_directory::known_reader_long_option(program, name)
        || (program == "cp" && copy_options::known_cp_long_option(name))
}

fn takes_long_value(program: &str, name: &str) -> bool {
    if LIST_FILE_OPTIONS.contains(&name) {
        return true;
    }
    match program {
        "grep" | "rg" => matches!(
            name,
            "regexp"
                | "file"
                | "context"
                | "before-context"
                | "after-context"
                | "max-count"
                | "exclude"
                | "exclude-dir"
                | "exclude-from"
                | "include"
                | "directories"
                | "devices"
                | "encoding"
                | "glob"
                | "iglob"
                | "ignore-file"
                | "type"
                | "type-not"
                | "type-add"
                | "type-clear"
                | "replace"
                | "threads"
                | "max-depth"
                | "max-filesize"
                | "engine"
                | "mmap-limit"
                | "dfa-size-limit"
                | "regex-size-limit"
                | "pre"
                | "pre-glob"
                | "field-context-separator"
                | "field-match-separator"
                | "path-separator"
                | "sort"
                | "sortr"
        ),
        "tar" => matches!(
            name,
            "file" | "directory" | "exclude" | "exclude-from" | "transform" | "strip-components"
        ),
        "cp" => matches!(
            name,
            "target-directory" | "no-preserve" | "sparse" | "suffix"
        ),
        _ => false,
    }
}
