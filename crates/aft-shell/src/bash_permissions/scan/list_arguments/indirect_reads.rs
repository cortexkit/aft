use super::{resolve, Path};
use crate::bash_permissions::copy_options;

const LIST_FILE_OPTIONS: &[&str] = &["files0-from", "files-from", "pathspec-from-file"];

pub(super) fn unresolved(program: &str, words: &[Option<String>], cwd: Option<&Path>) -> bool {
    let program = match program {
        "gcp" => "cp",
        "gcpio" => "cpio",
        "gdu" => "du",
        "gfind" => "find",
        "ggrep" => "grep",
        "gtar" => "tar",
        "gxargs" => "xargs",
        _ => program,
    };
    let args = Args::read(program, words);

    // These options and stdin readers take names from data the shell scan
    // cannot inspect. Require one-time approval rather than opening that data.
    if args.has_long(LIST_FILE_OPTIONS)
        || match program {
            "tar" => args.has_short('T'),
            "zip" => args.has_short('@'),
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
        "cp" => copy_options::readings(program, words).is_some_and(|readings| {
            readings.iter().any(|reading| {
                reading.has(&["-r", "-R", "-a", "--recursive", "--archive"])
                    && reading.has(&["-L", "-H", "--dereference", "--dereference-command-line"])
                    && reading.split().is_some_and(|(_, sources)| {
                        sources
                            .iter()
                            .flatten()
                            .any(|path| possible_directory(path, cwd))
                    })
            })
        }),
        "du" if args.has_short('L') || args.has_long(&["dereference"]) => {
            reads_tree(&args.operands, true)
        }
        "zip"
            if (args.has_short('r') || args.has_long(&["recurse-paths"]))
                && (!args.zip_stores_links || args.zip_disables_store_links) =>
        {
            reads_tree(args.operands.get(1..).unwrap_or_default(), false)
        }
        "tar" if args.has_short('h') || args.has_long(&["dereference"]) => {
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
            "-L" if !rooted => follows = true,
            "-H" | "-P" | "-E" | "-X" | "-s" | "-x" | "-O0" | "-O1" | "-O2" | "-O3" | "--"
                if !rooted => {}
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

#[derive(Default)]
struct Args<'a> {
    short: Vec<char>,
    long: Vec<&'a str>,
    operands: Vec<&'a str>,
    zip_stores_links: bool,
    zip_disables_store_links: bool,
}

impl<'a> Args<'a> {
    fn read(program: &str, words: &'a [Option<String>]) -> Self {
        // Skip values rather than mistaking a pattern or archive name for
        // option letters. Short options can share a word up to its first value.
        let short_values = match program {
            "grep" => "ABCDdefm",
            "rg" => "ABCEefgjMmrtT",
            "tar" => "bCfFHIKLNQTXg",
            "zip" => "bintx",
            "cpio" => "CEFHIO",
            _ => "",
        };
        let mut args = Self::default();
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
        self.long.iter().any(|name| names.contains(name))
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
        _ => false,
    }
}
