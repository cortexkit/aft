//! Folders a tool writes into, named by an option.
//!
//! `tar -C DIR` extracts into DIR, `git -C DIR commit` and
//! `git --work-tree=DIR checkout` write there, `git clone REPO DIR`,
//! `git init DIR` and `git worktree add DIR` create it, `make -C DIR` runs
//! its recipes there, and `unzip -d`, `cmake -S`/`-B`, `npm --prefix`,
//! `cargo --target-dir` and the like put their output there. The scan
//! checks such a folder like a file command's operand: outside the project
//! it gets a folder ask. A value with an expansion can't be placed, so it
//! makes the line's directory unknown.
//!
//! A word that is only an expansion (`tar $OPTS`) is not read as one of
//! these options, as for any other dynamic argument.

use crate::bash_parse::decode_literal_word;

/// A folder named by an option, as the scan should check it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum FolderWord {
    /// A shell word: the value as written, or literal text quoted again.
    Raw(String),
    /// A value the scan can't separate from its option word.
    Unknown,
}

/// How a tool reads the options that name a folder it writes into.
#[derive(Default)]
struct Spec {
    /// Short options naming such a folder, with the value attached or in
    /// the next word.
    short: &'static str,
    /// Long options naming one (`--name=DIR` or `--name DIR`).
    long: &'static [&'static str],
    /// Short options whose value (attached, or the next word) is something
    /// else.
    values: &'static str,
    /// Short options with an optional value, which is attached.
    optional: &'static str,
    /// Short options bundle (`-xC DIR`), as getopt reads them.
    bundles: bool,
    /// A long option may be shortened to any prefix of its name (GNU
    /// getopt_long, npm's nopt, Python's optparse).
    abbreviate: bool,
    /// Long options are spelled with one dash too (Go's flag package).
    single_dash_long: bool,
    /// A relative folder is read from the previous one (`tar -C a -C b`).
    cumulative: bool,
}

fn spec(head: &str) -> Option<Spec> {
    let spec = match head {
        "tar" | "bsdtar" | "gtar" => Spec {
            short: "C",
            long: &["directory"],
            values: "bfFgHIKLNTVX",
            bundles: true,
            abbreviate: true,
            cumulative: true,
            ..Spec::default()
        },
        "make" | "gmake" | "bmake" => Spec {
            short: "C",
            long: &["directory"],
            values: "fIoWE",
            optional: "jlO",
            bundles: true,
            abbreviate: true,
            cumulative: true,
            ..Spec::default()
        },
        "ninja" => Spec {
            short: "C",
            values: "fjkldtw",
            bundles: true,
            ..Spec::default()
        },
        "unzip" => Spec {
            short: "d",
            values: "P",
            bundles: true,
            ..Spec::default()
        },
        "cmake" => Spec {
            short: "SB",
            long: &["build", "install", "prefix"],
            ..Spec::default()
        },
        "npm" => Spec {
            short: "C",
            long: &["prefix"],
            abbreviate: true,
            ..Spec::default()
        },
        "pnpm" => Spec {
            short: "C",
            long: &["dir"],
            ..Spec::default()
        },
        "yarn" => Spec {
            long: &["cwd", "modules-folder"],
            ..Spec::default()
        },
        "bun" => Spec {
            long: &["cwd", "outdir"],
            ..Spec::default()
        },
        "cargo" => Spec {
            short: "C",
            long: &[
                "manifest-path",
                "target-dir",
                "artifact-dir",
                "out-dir",
                "root",
                "lockfile-path",
            ],
            ..Spec::default()
        },
        "go" => Spec {
            long: &["C", "o"],
            single_dash_long: true,
            ..Spec::default()
        },
        "pip" | "pip3" => Spec {
            short: "tdw",
            long: &["target", "prefix", "root", "src", "dest", "wheel-dir"],
            values: "rcefi",
            bundles: true,
            abbreviate: true,
            ..Spec::default()
        },
        _ => return None,
    };
    Some(spec)
}

/// The folders the command `head words…` (its words as written) writes
/// into through an option or, for `git`, an operand.
pub(super) fn write_folders(head: &str, words: &[&str]) -> Vec<FolderWord> {
    if head == "git" {
        return git(words);
    }
    let Some(spec) = spec(head) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut base: Option<FolderWord> = None;
    let mut index = 0;
    let mut push = |value: FolderWord, out: &mut Vec<FolderWord>| {
        let value = if spec.cumulative {
            let joined = join(base.take(), value);
            base = Some(joined.clone());
            joined
        } else {
            value
        };
        out.push(value);
    };
    // `tar xCf DIR a.tar`: the first word holds option letters without a
    // dash, and each letter that takes a value takes the next word, in
    // order.
    if matches!(head, "tar" | "bsdtar" | "gtar") {
        if let Some(first) = words.first().and_then(|word| decode_literal_word(word)) {
            if !first.starts_with('-') {
                index = 1;
                for letter in first.chars() {
                    if letter == 'C' {
                        if let Some(value) = words.get(index) {
                            push(FolderWord::Raw((*value).to_owned()), &mut out);
                        }
                        index += 1;
                    } else if spec.values.contains(letter) {
                        index += 1;
                    }
                }
            }
        }
    }
    while let Some(raw) = words.get(index) {
        index += 1;
        match read_word(&spec, raw) {
            Found::End => break,
            Found::Nothing => {}
            Found::SkipNext => index += 1,
            Found::Attached(value) => push(value, &mut out),
            Found::Next => {
                if let Some(value) = words.get(index) {
                    push(FolderWord::Raw((*value).to_owned()), &mut out);
                    index += 1;
                }
            }
        }
    }
    out
}

/// What one word means for the options a [`Spec`] reads.
enum Found {
    /// `--`: no options follow.
    End,
    Nothing,
    /// An option whose value, in the next word, is not a folder.
    SkipNext,
    /// A folder option with its value in the same word.
    Attached(FolderWord),
    /// A folder option whose value is the next word.
    Next,
}

fn read_word(spec: &Spec, raw: &str) -> Found {
    let decoded = decode_literal_word(raw);
    let text = match decoded.as_deref() {
        Some("--") => return Found::End,
        Some(text) => text,
        // The literal text before the word's first expansion or quote.
        None => raw
            .strip_prefix('"')
            .unwrap_or(raw)
            .split(['\'', '"', '$', '`', '~', '\\', '<', '>'])
            .next()
            .unwrap_or_default(),
    };
    let literal = decoded.is_some();
    // The value that starts at byte `start` of the word's text.
    let value_at = |start: usize| match decoded.as_deref() {
        Some(text) => FolderWord::Raw(super::indirect::quote(&text[start..])),
        // The option part is plain text at the start of the word as
        // written, so the rest of it is the value with its quotes and
        // expansions.
        None if raw.is_char_boundary(start) && raw.starts_with(&text[..start]) => {
            FolderWord::Raw(raw[start..].to_owned())
        }
        None => FolderWord::Unknown,
    };
    let long = if spec.single_dash_long {
        text.strip_prefix("--").or_else(|| text.strip_prefix('-'))
    } else {
        text.strip_prefix("--")
    };
    if let Some(long) = long {
        let names = |name: &str| {
            spec.long.iter().any(|option| {
                *option == name || (spec.abbreviate && !name.is_empty() && option.starts_with(name))
            })
        };
        return match long.split_once('=') {
            Some((name, _)) if names(name) => {
                Found::Attached(value_at(text.len() - long.len() + name.len() + 1))
            }
            Some(_) => Found::Nothing,
            None if literal && names(long) => Found::Next,
            // An expansion may finish the option's name.
            None if !literal && spec.long.iter().any(|option| option.starts_with(long)) => {
                Found::Attached(FolderWord::Unknown)
            }
            None => Found::Nothing,
        };
    }
    let Some(letters) = text
        .strip_prefix('-')
        .filter(|_| text.len() > 1 || !literal)
    else {
        return Found::Nothing;
    };
    for (index, letter) in letters.char_indices() {
        let start = 1 + index + letter.len_utf8();
        let attached = start < text.len() || !literal;
        if spec.short.contains(letter) {
            return if attached {
                Found::Attached(value_at(start))
            } else {
                Found::Next
            };
        }
        if spec.values.contains(letter) {
            return if attached {
                Found::Nothing
            } else {
                Found::SkipNext
            };
        }
        if spec.optional.contains(letter) || !spec.bundles {
            return Found::Nothing;
        }
    }
    // An expansion after the letters read so far may add a folder option.
    if !literal && !spec.short.is_empty() {
        return Found::Attached(FolderWord::Unknown);
    }
    Found::Nothing
}

/// `value` read from the folder `base` when it is relative.
fn join(base: Option<FolderWord>, value: FolderWord) -> FolderWord {
    let (Some(base), FolderWord::Raw(raw)) = (base, &value) else {
        return value;
    };
    let absolute = raw.starts_with(['/', '~'])
        || decode_literal_word(raw).is_some_and(|text| std::path::Path::new(&text).is_absolute());
    match base {
        _ if absolute => value,
        FolderWord::Raw(base) => FolderWord::Raw(format!("{base}/{raw}")),
        FolderWord::Unknown => FolderWord::Unknown,
    }
}

/// Git subcommands that only read, whatever folder `-C`, `--work-tree` or
/// `--git-dir` names. Any other subcommand (an alias too) may write there.
const GIT_READERS: &[&str] = &[
    "status",
    "log",
    "show",
    "diff",
    "rev-parse",
    "ls-files",
    "ls-tree",
    "ls-remote",
    "cat-file",
    "grep",
    "blame",
    "annotate",
    "describe",
    "shortlog",
    "rev-list",
    "whatchanged",
    "name-rev",
    "for-each-ref",
    "show-ref",
    "show-branch",
    "diff-tree",
    "diff-files",
    "diff-index",
    "merge-base",
    "count-objects",
    "check-ignore",
    "check-attr",
    "check-ref-format",
    "var",
    "cherry",
    "version",
    "help",
    "range-diff",
    "verify-commit",
    "verify-tag",
];

/// Git's global options that take the next word as a value that is not a
/// folder.
const GIT_GLOBAL_VALUES: &[&str] = &["-c", "--namespace", "--config-env", "--super-prefix"];

/// Options of `git clone`, `git init` and `git worktree add` whose value,
/// in the next word, is not the new folder.
const GIT_OPERAND_VALUES: &[&str] = &[
    "-b",
    "-B",
    "-o",
    "-c",
    "-u",
    "-j",
    "--branch",
    "--origin",
    "--config",
    "--depth",
    "--reference",
    "--reference-if-able",
    "--upload-pack",
    "--template",
    "--jobs",
    "--filter",
    "--shallow-since",
    "--shallow-exclude",
    "--server-option",
    "--bundle-uri",
    "--ref-format",
    "--revision",
    "--initial-branch",
    "--object-format",
    "--reason",
];

/// Options of a git subcommand that name a file or folder it writes:
/// `checkout-index --prefix=DIR/`, `archive -o FILE`, `format-patch -o
/// DIR`, `diff --output=FILE` and the like.
fn git_output_options(subcommand: &str) -> Spec {
    let (short, long): (&str, &'static [&'static str]) = match subcommand {
        "checkout-index" => ("", &["prefix"]),
        "archive" => ("o", &["output"]),
        "format-patch" => ("o", &["output-directory"]),
        "bundle" | "diff" | "log" | "show" | "range-diff" => ("", &["output"]),
        _ => ("", &[]),
    };
    Spec {
        short,
        long,
        ..Spec::default()
    }
}

/// The folders a `git` command writes into: the `-C` folder, the
/// `--work-tree` and `--git-dir` ones for a subcommand that may write, the
/// new folder of `clone`, `init` and `worktree add`/`move`, and output
/// options. Relative ones are read from the `-C` folder.
fn git(words: &[&str]) -> Vec<FolderWord> {
    let mut base: Option<FolderWord> = None;
    let mut folders: Vec<FolderWord> = Vec::new();
    let mut index = 0;
    let subcommand = loop {
        let Some(raw) = words.get(index) else {
            // Without a subcommand git only prints.
            return Vec::new();
        };
        index += 1;
        let Some(word) = decode_literal_word(raw) else {
            // A global option or the subcommand the scan can't read.
            return vec![FolderWord::Unknown];
        };
        let next = |index: usize| {
            words
                .get(index)
                .map(|raw| FolderWord::Raw((*raw).to_owned()))
        };
        match word.as_str() {
            "-C" => {
                let Some(dir) = next(index) else {
                    return Vec::new();
                };
                index += 1;
                base = Some(join(base.take(), dir));
            }
            "--work-tree" | "--git-dir" => {
                let Some(dir) = next(index) else {
                    return Vec::new();
                };
                index += 1;
                folders.push(dir);
            }
            _ if GIT_GLOBAL_VALUES.contains(&word.as_str()) => index += 1,
            _ => {
                if let Some(dir) = word
                    .strip_prefix("--work-tree=")
                    .or_else(|| word.strip_prefix("--git-dir="))
                {
                    folders.push(FolderWord::Raw(super::indirect::quote(dir)));
                } else if !word.starts_with('-') {
                    break word;
                }
            }
        }
    };
    let rest = &words[index..];
    let mut out: Vec<FolderWord> = write_options(&git_output_options(&subcommand), rest);
    let (operands, separate) = match subcommand.as_str() {
        // `clone REPO DIR`, `init DIR`, `worktree add DIR [COMMIT]` and
        // `worktree move OLD NEW`: the operands that are folders.
        "clone" => git_operands(rest, 1..2),
        "init" => git_operands(rest, 0..1),
        "worktree" => match rest.first().and_then(|word| decode_literal_word(word)) {
            Some(action) if action == "add" => git_operands(&rest[1..], 0..1),
            Some(action) if action == "move" => git_operands(&rest[1..], 0..2),
            Some(_) => (Vec::new(), Vec::new()),
            None => (vec![FolderWord::Unknown], Vec::new()),
        },
        _ => (Vec::new(), Vec::new()),
    };
    out.extend(operands);
    out.extend(separate);
    let reads = git_reads(&subcommand, rest);
    if !reads {
        out.extend(folders);
    }
    // Relative folders are read from the `-C` folder, which is itself one
    // for a subcommand that may write.
    let mut out: Vec<FolderWord> = out
        .into_iter()
        .map(|folder| join(base.clone(), folder))
        .collect();
    if !reads {
        out.extend(base);
    }
    out
}

/// Whether the git subcommand `subcommand`, with the words `rest` after
/// it, only reads: one of [`GIT_READERS`], or a listing form of a command
/// that can also write (`branch --list`, `tag -l`, `remote -v`,
/// `stash list`, `worktree list`, `config --get`).
fn git_reads(subcommand: &str, rest: &[&str]) -> bool {
    if GIT_READERS.contains(&subcommand) {
        return true;
    }
    // A word with an expansion counts as an operand.
    let words: Vec<String> = rest
        .iter()
        .map(|word| decode_literal_word(word).unwrap_or_else(|| "$".to_owned()))
        .collect();
    let has = |options: &[&str]| words.iter().any(|word| options.contains(&word.as_str()));
    let operands = words.iter().filter(|word| !word.starts_with('-')).count();
    match subcommand {
        "branch" | "tag" => has(&["-l", "--list"]) || operands == 0,
        "remote" => {
            operands == 0 || matches!(words.first().map(String::as_str), Some("show" | "get-url"))
        }
        "stash" | "worktree" => words.first().is_some_and(|word| word == "list"),
        "config" => has(&["-l", "--list", "--get", "--get-all", "--get-regexp"]),
        _ => false,
    }
}

/// [`write_folders`]'s option reading with `spec`, without the
/// `cumulative` and old-style `tar` rules.
fn write_options(spec: &Spec, words: &[&str]) -> Vec<FolderWord> {
    let mut out = Vec::new();
    let mut index = 0;
    while let Some(raw) = words.get(index) {
        index += 1;
        match read_word(spec, raw) {
            Found::End => break,
            Found::Nothing => {}
            Found::SkipNext => index += 1,
            Found::Attached(value) => out.push(value),
            Found::Next => {
                if let Some(value) = words.get(index) {
                    out.push(FolderWord::Raw((*value).to_owned()));
                    index += 1;
                }
            }
        }
    }
    out
}

/// The operands at the positions `folders` of a `git clone`, `init` or
/// `worktree` call, which it writes (an operand with an expansion is
/// unknown), and the `--separate-git-dir` folder.
fn git_operands(
    words: &[&str],
    folders: std::ops::Range<usize>,
) -> (Vec<FolderWord>, Vec<FolderWord>) {
    let mut out = Vec::new();
    let mut separate = Vec::new();
    let mut index = 0;
    let mut options = true;
    while let Some(raw) = words.get(index) {
        index += 1;
        let Some(word) = decode_literal_word(raw) else {
            out.push(FolderWord::Unknown);
            continue;
        };
        if !options || !word.starts_with('-') || word == "-" {
            out.push(FolderWord::Raw((*raw).to_owned()));
            continue;
        }
        if word == "--" {
            options = false;
        } else if word == "--separate-git-dir" {
            if let Some(dir) = words.get(index) {
                separate.push(FolderWord::Raw((*dir).to_owned()));
                index += 1;
            }
        } else if let Some(dir) = word.strip_prefix("--separate-git-dir=") {
            separate.push(FolderWord::Raw(super::indirect::quote(dir)));
        } else if GIT_OPERAND_VALUES.contains(&word.as_str())
            || (!word.starts_with("--")
                && word[1..]
                    .chars()
                    .last()
                    .is_some_and(|last| "bBocuj".contains(last)))
        {
            // A bundle such as `-qb NAME` ends with the option that takes
            // the next word.
            index += 1;
        }
    }
    let out = out
        .into_iter()
        .enumerate()
        .filter(|(position, _)| folders.contains(position))
        .map(|(_, operand)| operand)
        .collect();
    (out, separate)
}

#[cfg(test)]
mod tests {
    use super::{write_folders, FolderWord};

    fn folders(head: &str, words: &[&str]) -> Vec<String> {
        write_folders(head, words)
            .into_iter()
            .map(|folder| match folder {
                FolderWord::Raw(raw) => raw,
                FolderWord::Unknown => "?".to_owned(),
            })
            .collect()
    }

    #[test]
    fn option_folders_are_read_as_the_tools_read_them() {
        assert_eq!(folders("tar", &["xCf", "d", "a.tar"]), ["d"]);
        assert_eq!(folders("tar", &["xfC", "a.tar", "d"]), ["d"]);
        assert_eq!(folders("tar", &["-xfC", "a.tar"]), Vec::<String>::new());
        assert_eq!(folders("tar", &["-x", "-C", "a", "-C", "b"]), ["a", "a/b"]);
        assert_eq!(folders("tar", &["-C", "a", "-C", "/b"]), ["a", "/b"]);
        assert_eq!(folders("tar", &["--dir=d"]), ["d"]);
        assert_eq!(folders("tar", &["--", "-C", "d"]), Vec::<String>::new());
        // An expansion may finish the option's name, or carry the value.
        assert_eq!(folders("make", &["--dir\"$X\"", "d"]), ["?"]);
        assert_eq!(folders("make", &["-C\"$D\""]), ["\"$D\""]);
        assert_eq!(folders("make", &["-j$(nproc)"]), Vec::<String>::new());
        assert_eq!(folders("unzip", &["-q$X", "a.zip"]), ["?"]);
        assert_eq!(folders("npm", &["--pre", "d"]), ["d"]);
        assert_eq!(folders("pnpm", &["--pre", "d"]), Vec::<String>::new());
        assert_eq!(folders("go", &["build", "-o=bin/x"]), ["bin/x"]);
        assert_eq!(folders("cmake", &["-DX_B=d", "-Bb"]), ["b"]);
        assert_eq!(
            folders("cargo", &["run", "--", "--target-dir", "d"]),
            Vec::<String>::new()
        );
        assert_eq!(folders("cat", &["-C", "d"]), Vec::<String>::new());
    }

    #[test]
    fn git_folders_depend_on_the_subcommand() {
        assert_eq!(folders("git", &["-C", "d", "commit"]), ["d"]);
        assert!(folders("git", &["-C", "d", "log"]).is_empty());
        assert!(folders("git", &["-C", "d", "branch", "--list", "x*"]).is_empty());
        assert!(folders("git", &["-C", "d", "branch", "-a"]).is_empty());
        assert_eq!(folders("git", &["-C", "d", "branch", "-D", "x"]), ["d"]);
        assert_eq!(folders("git", &["-C", "d", "config", "k", "v"]), ["d"]);
        assert_eq!(folders("git", &["-C", "a", "-C", "b", "init"]), ["a/b"]);
        assert_eq!(
            folders("git", &["-C", "a", "--work-tree=w", "checkout"]),
            ["a/w", "a"]
        );
        assert_eq!(
            folders("git", &["clone", "-b", "m", "repo", "dir"]),
            ["dir"]
        );
        assert_eq!(
            folders("git", &["worktree", "add", "-B", "t", "--", "wt", "main"]),
            ["wt"]
        );
        assert_eq!(folders("git", &["worktree", "move", "a", "b"]), ["a", "b"]);
        assert_eq!(folders("git", &["init", "\"$D\""]), ["?"]);
        assert_eq!(folders("git", &["$X", "commit"]), ["?"]);
        assert_eq!(
            folders("git", &["archive", "--output=o.tar", "HEAD"]),
            ["o.tar"]
        );
        assert!(folders("git", &["--version"]).is_empty());
    }
}
