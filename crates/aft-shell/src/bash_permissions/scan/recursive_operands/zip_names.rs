//! Whether `zip` walks its working directory or reads names from elsewhere.
//!
//! `zip -@` (`--names-stdin`) reads the names of the files to archive from
//! standard input, and an include or exclude pattern written `@file`
//! (`-x@list`, `-i @list`, `--exclude=@list`) reads its patterns from that
//! file. The escape check sees neither list, so such a command keeps an
//! unreadable ask. The words are read with zip's own option grammar (Info-ZIP
//! zip 3.0), so an option's value (`-Orelease@2.zip`) or a file named after
//! `--` is never taken for one of these. A word the grammar here doesn't
//! cover counts as unknown, which keeps the ask too.

use Takes::{NamesStdin, Nothing, Patterns, Value};

/// What follows an option.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Takes {
    Nothing,
    /// One value: the rest of the option word (after an optional `=`), or
    /// else the next word, whatever it holds, `--` and `-@` included.
    Value,
    /// Patterns: a first value as for `Value`, then every following word
    /// that doesn't start with `-`.
    Patterns,
    /// File names from standard input.
    NamesStdin,
}

/// zip 3.0's options on Unix, macOS and Windows: short name, long name, and
/// what follows them. zip on these systems rejects the options of other
/// systems, which count as unknown here. Two-letter short names of any of
/// these systems are kept even where zip lacks them: zip prefers such a
/// pair to its single letters, so where `ic` is missing `-ic@x` gives `-i`
/// the value `c@x`, and reading `-ic` then `-@` here only adds an ask.
const OPTIONS: &[(&str, &str, Takes)] = &[
    ("0", "store", Nothing),
    ("1", "compress-1", Nothing),
    ("2", "compress-2", Nothing),
    ("3", "compress-3", Nothing),
    ("4", "compress-4", Nothing),
    ("5", "compress-5", Nothing),
    ("6", "compress-6", Nothing),
    ("7", "compress-7", Nothing),
    ("8", "compress-8", Nothing),
    ("9", "compress-9", Nothing),
    ("A", "adjust-sfx", Nothing),
    ("AC", "archive-clear", Nothing),
    ("AS", "archive-set", Nothing),
    ("b", "temp-path", Value),
    ("c", "entry-comments", Nothing),
    ("d", "delete", Nothing),
    ("db", "display-bytes", Nothing),
    ("dc", "display-counts", Nothing),
    ("dd", "display-dots", Nothing),
    ("dg", "display-globaldots", Nothing),
    ("ds", "dot-size", Value),
    ("du", "display-usize", Nothing),
    ("dv", "display-volume", Nothing),
    ("D", "no-dir-entries", Nothing),
    ("DF", "difference-archive", Nothing),
    ("e", "encrypt", Nothing),
    ("F", "fix", Nothing),
    ("FF", "fixfix", Nothing),
    ("FI", "fifo", Nothing),
    ("FS", "filesync", Nothing),
    ("f", "freshen", Nothing),
    ("fd", "force-descriptors", Nothing),
    ("fz", "force-zip64", Nothing),
    ("g", "grow", Nothing),
    ("h", "help", Nothing),
    ("H", "", Nothing),
    ("?", "", Nothing),
    ("h2", "more-help", Nothing),
    ("i", "include", Patterns),
    ("ic", "ignore-case", Nothing),
    ("j", "junk-paths", Nothing),
    ("J", "junk-sfx", Nothing),
    ("k", "DOS-names", Nothing),
    ("l", "to-crlf", Nothing),
    ("ll", "from-crlf", Nothing),
    ("lf", "logfile-path", Value),
    ("la", "log-append", Nothing),
    ("li", "log-info", Nothing),
    ("L", "license", Nothing),
    ("m", "move", Nothing),
    ("mm", "", Nothing),
    ("MM", "must-match", Nothing),
    ("n", "suffixes", Value),
    ("nw", "no-wild", Nothing),
    ("o", "latest-time", Nothing),
    ("O", "output-file", Value),
    ("p", "paths", Nothing),
    ("P", "password", Value),
    ("q", "quiet", Nothing),
    ("r", "recurse-paths", Nothing),
    ("R", "recurse-patterns", Nothing),
    ("RE", "regex", Nothing),
    ("s", "split-size", Value),
    ("sp", "split-pause", Nothing),
    ("sv", "split-verbose", Nothing),
    ("sb", "split-bell", Nothing),
    ("sc", "show-command", Nothing),
    ("sC", "create-files", Nothing),
    ("sd", "show-debug", Nothing),
    ("sf", "show-files", Nothing),
    ("so", "show-options", Nothing),
    ("su", "show-unicode", Nothing),
    ("sU", "show-just-unicode", Nothing),
    ("S", "", Nothing),
    ("t", "from-date", Value),
    ("tt", "before-date", Value),
    ("T", "test", Nothing),
    ("TT", "unzip-command", Value),
    ("u", "update", Nothing),
    ("U", "copy-entries", Nothing),
    ("UN", "unicode", Value),
    ("v", "verbose", Nothing),
    ("", "version", Nothing),
    ("ws", "wild-stop-dirs", Nothing),
    ("x", "exclude", Patterns),
    ("X", "strip-extra", Nothing),
    ("y", "symlinks", Nothing),
    ("z", "archive-comment", Nothing),
    ("Z", "compression-method", Value),
    ("$", "volume-label", Nothing),
    ("!", "use-privileges", Nothing),
    ("@", "names-stdin", NamesStdin),
];

/// Whether zip walks its working directory for matching files. Refuse to
/// classify the command if it reads names from standard input, reads patterns
/// from a file, or has arguments whose meaning the scan can't determine.
pub(super) fn walks_cwd(words: &[Option<String>]) -> Result<bool, ()> {
    let mut words = words.iter().map(Option::as_deref);
    let mut walks_cwd = false;
    // After a pattern option, the words that don't start with `-` are more
    // patterns, not files to archive.
    let mut in_patterns = false;
    while let Some(word) = words.next() {
        let word = word.ok_or(())?;
        if in_patterns && !word.starts_with('-') {
            if word.starts_with('@') {
                return Err(());
            }
            continue;
        }
        in_patterns = false;
        // Every word after `--` is a file name.
        if word == "--" {
            break;
        }
        // zip reads options anywhere on the line, and `-` alone as a file.
        let Some(option) = word.strip_prefix('-').filter(|option| !option.is_empty()) else {
            continue;
        };
        let (takes, attached, recurse_patterns) = match option.strip_prefix('-') {
            Some(long) => long_option(long),
            None => short_options(option),
        }
        .ok_or(())?;
        walks_cwd |= recurse_patterns;
        let value = match (takes, attached) {
            (NamesStdin, _) | (Nothing, Some(_)) => return Err(()),
            (Nothing, None) => continue,
            (_, Some(value)) => value,
            (_, None) => match words.next() {
                Some(Some(value)) => value,
                Some(None) => return Err(()),
                // zip stops with an error.
                None => break,
            },
        };
        if takes == Patterns {
            if value.starts_with('@') {
                return Err(());
            }
            in_patterns = true;
        }
    }
    Ok(walks_cwd)
}

/// What a long option (the text after `--`) takes, its attached value, and
/// whether it walks the working directory. zip accepts an exact name or a
/// unique prefix; anything else is `None`. So is a shortened `--recurse-paths` or
/// `--recurse-patterns`, since the rest of the scan knows these two only by
/// their full names.
fn long_option(long: &str) -> Option<(Takes, Option<&str>, bool)> {
    let (name, value) = match long.split_once('=') {
        Some((name, value)) => (name, Some(value)),
        None => (long, None),
    };
    let named = |full: &&(&str, &str, Takes)| !full.1.is_empty();
    let (_, full, takes) = match OPTIONS.iter().filter(named).find(|option| option.1 == name) {
        Some(option) => option,
        None => {
            let mut prefixed = OPTIONS
                .iter()
                .filter(named)
                .filter(|option| option.1.starts_with(name));
            match (prefixed.next(), prefixed.next()) {
                (Some(option), None) => option,
                _ => return None,
            }
        }
    };
    if *full != name && matches!(*full, "recurse-paths" | "recurse-patterns") {
        return None;
    }
    Some((*takes, value, *full == "recurse-patterns"))
}

/// What the last option of a short option word (the text after `-`) takes,
/// its attached value, and whether the bundle requests a working-directory
/// walk. zip reads two-letter options before single letters, and a `-`
/// after an option that takes nothing negates it. An unknown letter returns
/// `None`.
fn short_options(mut letters: &str) -> Option<(Takes, Option<&str>, bool)> {
    let mut after_flag = false;
    let mut recurse_patterns = false;
    loop {
        if letters.is_empty() {
            return Some((Nothing, None, recurse_patterns));
        }
        if after_flag {
            if let Some(rest) = letters.strip_prefix('-') {
                letters = rest;
                after_flag = false;
                continue;
            }
        }
        let (short, _, takes) = OPTIONS
            .iter()
            .find(|option| option.0.len() == 2 && letters.starts_with(option.0))
            .or_else(|| {
                OPTIONS
                    .iter()
                    .find(|option| option.0.len() == 1 && letters.starts_with(option.0))
            })?;
        // Check the working directory for -RE too, in case zip reads -R separately.
        recurse_patterns |= short.starts_with('R');
        letters = &letters[short.len()..];
        match takes {
            Nothing => after_flag = true,
            NamesStdin => return Some((NamesStdin, None, recurse_patterns)),
            Value | Patterns => {
                let value =
                    (!letters.is_empty()).then(|| letters.strip_prefix('=').unwrap_or(letters));
                return Some((*takes, value, recurse_patterns));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::walks_cwd;

    fn scan(line: &str) -> Result<bool, ()> {
        let words: Vec<_> = line.split(' ').map(|word| Some(word.to_owned())).collect();
        walks_cwd(&words)
    }

    #[test]
    fn stdin_names_and_pattern_files_are_unknown() {
        for line in [
            "-@ out.zip",
            "-r@ out.zip",
            "-qr -@ out.zip",
            "out.zip -@",
            "--names-stdin out.zip",
            "--names out.zip",
            "--n out.zip",
            "-r out.zip src -x@list",
            "-r out.zip src -x=@list",
            "-r out.zip src -x @list",
            "-r out.zip src -x *.o @list",
            "-r out.zip src -i@list",
            "-r out.zip src --exclude=@list",
            "-r out.zip src --excl @list",
            "-r out.zip src -x @",
            // `-O` takes `--` as its value, so `-@` is still an option.
            "-O -- -@ in.zip",
            // A shortened recursion option, or one the scan doesn't know.
            "--recurse out.zip src",
            "--recurse-pat out.zip",
            "-K out.zip src",
            "--frobnicate out.zip src",
            "--recurse-paths=x out.zip src",
            "--s out.zip src",
        ] {
            assert_eq!(scan(line), Err(()), "{line}");
        }
        assert_eq!(walks_cwd(&[Some("-r".to_owned()), None]), Err(()));
    }

    #[test]
    fn option_values_and_files_after_the_end_of_options_are_not_options() {
        for line in [
            "-ORelease@2.zip existing.zip assets/logo.txt",
            "-O Release@2.zip existing.zip assets/logo.txt",
            "--output-file=release@2.zip existing.zip src",
            "--out release@2.zip existing.zip src",
            "out.zip -- --names-stdin",
            "out.zip -- -@ -x@list -R --recurse-patterns",
            "-qr out.zip src",
            "-r9yq out.zip src -x *.o",
            "-r out.zip src -x a@b *.o -q",
            // The pattern list ends at an option; later words are files,
            // and zip reads names starting with `@` as plain files.
            "-r out.zip -x *.o -q @file",
            // These take the rest of the word, or the next word, as a value.
            "-P -@ out.zip src",
            "-tt@x out.zip src",
            "-lf@log out.zip src",
            "-s@ out.zip src",
            "-b @tmp out.zip src",
            // `-X-` negates `-X`.
            "-X- out.zip src",
            "out.zip -",
            "--recurse-paths out.zip src",
        ] {
            assert_eq!(scan(line), Ok(false), "{line}");
        }
    }

    #[test]
    fn recurse_patterns_walks_the_working_directory() {
        for line in [
            "-R out.zip *.c",
            "-qR out.zip *.c",
            "-RORelease@2.zip in.zip *.c",
            "--recurse-patterns out.zip *.c",
        ] {
            assert_eq!(scan(line), Ok(true), "{line}");
        }
    }
}
