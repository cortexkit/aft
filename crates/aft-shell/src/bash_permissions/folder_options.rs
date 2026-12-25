//! Folders a tool writes into, named by an option.
//!
//! `tar -C DIR` extracts into DIR, `git -C DIR commit` and
//! `git --work-tree=DIR checkout` write there, `git clone REPO DIR`,
//! `git init DIR` and `git worktree add DIR` create it, `make -C DIR` runs
//! its recipes there, and `unzip -d`, `cmake -S`/`-B`, `npm --prefix`,
//! `cargo --target-dir` and the like put their output there. The scan
//! checks such a folder like a file command's operand: outside the project
//! it gets a folder ask. A value with an expansion can't be placed, so it
//! makes the line's directory unknown. The files and folders a tool writes
//! through an operand or an output option (`rsync`'s destination,
//! `tar -cf`, `curl -o`) are read in `outputs`.
//!
//! A word that is only an expansion (`tar $OPTS`) is not read as one of
//! these options, as for any other dynamic argument.

use std::path::Path;

use super::scan::PathArgTarget;
use crate::bash_parse::decode_literal_word;

mod awk;
mod file_writes;
mod outputs;
mod writers;

pub(super) fn recursive_copy_operands<'a>(
    head: &str,
    words: &[&'a str],
) -> Option<(Vec<&'a str>, Option<&'a str>)> {
    let spec = match head {
        "scp" => file_writes::scp_options(),
        "zip" => Spec {
            short: "O",
            long: &["out", "output-file"],
            bundles: true,
            ..Spec::default()
        },
        _ => return None,
    };
    if !option_words(&spec, words).any(|word| {
        decode_literal_word(word).is_some_and(|word| {
            (head == "zip" && word == "--recurse-paths")
                || word.strip_prefix('-').is_some_and(|letters| {
                    !letters.starts_with('-')
                        && letters
                            .chars()
                            .take_while(|letter| {
                                !spec.values.contains(*letter) && !spec.short.contains(*letter)
                            })
                            .any(|letter| letter == 'r')
                })
        })
    }) {
        return None;
    }
    let mut operands = file_writes::operands(&spec, words);
    if head == "zip" {
        // The archive is a file, even when the inputs are walked recursively.
        Some((operands.into_iter().skip(1).collect(), None))
    } else {
        let destination = operands.pop()?;
        Some((operands, Some(destination)))
    }
}

/// A folder named by an option, as the scan should check it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum FolderWord {
    /// A shell word: the value as written, or literal text quoted again.
    Raw(String),
    /// Shell words read in turn (`tar -C a -C b`): bash expands each one in
    /// the shell's folder, and the tool reads a relative one from the
    /// folder the words before it name.
    Chain(Vec<String>),
    /// A value the scan can't separate from its option word.
    Unknown,
    /// The program may interpret the operand in a way the scan cannot model.
    Unreadable,
    /// The folder holding the file a shell word names, which need not exist:
    /// `split` writes files whose names start with that word.
    Parent(String),
}

/// Where `folder` leads when the shell is in `cwd`. Each word of a chain
/// is expanded before the scan decides whether it is relative: an
/// expansion such as `"$HOME"` can make it absolute. After a word the scan
/// can't place, a relative word is unknown too.
pub(super) fn target(folder: &FolderWord, cwd: Option<&Path>) -> PathArgTarget {
    let words = match folder {
        FolderWord::Raw(raw) => std::slice::from_ref(raw),
        FolderWord::Chain(words) => words.as_slice(),
        FolderWord::Unknown | FolderWord::Unreadable => return PathArgTarget::RelativeToUnknown,
        FolderWord::Parent(raw) => return parent_target(raw, cwd),
    };
    let mut base = cwd.map(Path::to_path_buf);
    let mut target = PathArgTarget::None;
    for word in words {
        target = super::scan::path_arg_target_from(word, cwd, base.as_deref());
        base = match &target {
            PathArgTarget::Path(path) => Some(path.clone()),
            _ => None,
        };
    }
    target
}

/// Tell the report of the scan the certain start of a folder that [`target`]
/// can't place.
pub(super) fn report_start(folder: &FolderWord, cwd: Option<&Path>, vars: super::scan::KnownVars) {
    let words = match folder {
        FolderWord::Raw(raw) | FolderWord::Parent(raw) => std::slice::from_ref(raw),
        FolderWord::Chain(words) => words.as_slice(),
        FolderWord::Unknown | FolderWord::Unreadable => return,
    };
    // After the first unknown folder a relative word has no known start, and
    // only the last word is the folder that the tool writes in.
    let Some((last, before)) = words.split_last() else {
        return;
    };
    let mut base = cwd.map(Path::to_path_buf);
    if !super::scan_report::active() {
        return;
    }
    for word in before {
        let text = decode_literal_word(word);
        base =
            text.and_then(
                |text| match super::scan::literal_path_target(&text, base.as_deref()) {
                    PathArgTarget::Path(path) => Some(path),
                    _ => None,
                },
            );
    }
    let operation = crate::access_policy::AccessOperation::Write;
    super::scan::known_start::report_from(last, cwd, base.as_deref(), vars, operation);
}

/// Where the folder of the file the shell word `raw` names leads. The
/// file's own name is dropped before the folder is followed, since a link
/// by that name is not where the new files go.
fn parent_target(raw: &str, cwd: Option<&Path>) -> PathArgTarget {
    let text = match decode_literal_word(raw) {
        Some(text) => text,
        None => match super::scan::expanded_text(raw, cwd) {
            // A pattern's matches may lie in any folder.
            Ok(text) if text.contains(['*', '?', '[']) => return PathArgTarget::RelativeToUnknown,
            Ok(text) => text,
            Err(target) => return target,
        },
    };
    let folder = match text.rfind('/') {
        Some(slash) => &text[..=slash],
        None => ".",
    };
    super::scan::literal_path_target(folder, cwd)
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
    /// Long options whose value (`--name=V` or the next word) is something
    /// else, so the next word is not an operand.
    long_values: &'static [&'static str],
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
            long: &["cwd", "outdir", "outfile"],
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
            long: &[
                "target",
                "prefix",
                "root",
                "src",
                "dest",
                "wheel-dir",
                "log",
                "report",
            ],
            values: "rcefi",
            long_values: PIP_VALUES,
            bundles: true,
            abbreviate: true,
            ..Spec::default()
        },
        _ => return None,
    };
    Some(spec)
}

/// The folders the command `head words…` (its words as written) writes
/// into through an option or, for `git`, an operand, and the files and
/// folders it writes that `outputs` reads.
pub(super) fn write_folders(head: &str, words: &[&str]) -> Vec<FolderWord> {
    write_folders_inner(head, words, OutputScan::Full)
}

pub(super) fn write_folders_for_refusal(
    head: &str,
    words: &[&str],
    trust_directory_vars: bool,
) -> Vec<FolderWord> {
    write_folders_inner(
        head,
        words,
        OutputScan::Refusal {
            trust_directory_vars,
        },
    )
}

#[derive(Clone, Copy)]
enum OutputScan {
    Full,
    Refusal { trust_directory_vars: bool },
}

fn write_folders_inner(head: &str, words: &[&str], scan: OutputScan) -> Vec<FolderWord> {
    if head == "git" {
        return git(words);
    }
    let mut out = outputs::output_paths(head, words, scan);
    out.extend(file_writes::written_paths(
        head,
        words,
        matches!(scan, OutputScan::Refusal { .. }),
    ));
    out.extend(writers::written_paths(head, words));
    if matches!(head, "pip" | "pip3") {
        out.extend(pip_cache(words));
    }
    let Some(spec) = spec(head) else {
        return out;
    };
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
    if matches!(head, "tar" | "bsdtar" | "gtar") {
        let (values, next) = tar_letters(&spec, words);
        index = next;
        for value in values {
            push(value, &mut out);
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

const PIP_VALUES: &[&str] = &[
    "log",
    "report",
    "target",
    "prefix",
    "root",
    "src",
    "dest",
    "wheel-dir",
    "proxy",
    "timeout",
    "retries",
    "cert",
    "client-cert",
    "trusted-host",
    "keyring-provider",
    "python",
    "index-url",
    "extra-index-url",
    "find-links",
    "requirement",
    "constraint",
    "build-constraint",
    "progress-bar",
    "resume-retries",
    "use-feature",
    "use-deprecated",
    "exists-action",
    "cache-dir",
];

fn pip_cache(words: &[&str]) -> Vec<FolderWord> {
    let spec = Spec {
        long: &["cache-dir"],
        long_values: PIP_VALUES,
        values: "rifcetdw",
        bundles: true,
        abbreviate: true,
        ..Spec::default()
    };
    let mut args = option_words(&spec, words)
        .map(decode_literal_word)
        .skip_while(|word| word.as_deref().is_some_and(|word| word.starts_with('-')));
    let writes = match args.next() {
        Some(None) => true, // An expansion can select a cache-writing command.
        Some(Some(command)) if command == "cache" => {
            matches!(
                args.next().as_ref().map(Option::as_deref),
                Some(None | Some("remove" | "purge"))
            )
        }
        Some(Some(command)) => matches!(command.as_str(), "install" | "download" | "wheel"),
        None => false,
    };
    if writes {
        write_options(&spec, words)
    } else {
        Vec::new()
    }
}

/// `tar xCf DIR a.tar`: the first word holds option letters without a
/// dash, and each letter that takes a value takes the next word, in order.
/// The values of `spec.short` letters, and the index of the first word
/// after the values (0 when the first word starts with a dash).
fn tar_letters(spec: &Spec, words: &[&str]) -> (Vec<FolderWord>, usize) {
    let mut out = Vec::new();
    let Some(first) = words.first().and_then(|word| decode_literal_word(word)) else {
        return (out, 0);
    };
    if first.starts_with('-') {
        return (out, 0);
    }
    let mut index = 1;
    for letter in first.chars() {
        if spec.short.contains(letter) {
            if let Some(value) = words.get(index) {
                out.push(FolderWord::Raw((*value).to_owned()));
            }
            index += 1;
        } else if spec.values.contains(letter) {
            index += 1;
        }
    }
    (out, index)
}

/// The literal text at the start of the shell word `raw`, before its first
/// expansion or quote (after an opening double quote).
fn literal_start(raw: &str) -> &str {
    raw.strip_prefix('"')
        .unwrap_or(raw)
        .split(['\'', '"', '$', '`', '~', '\\', '<', '>'])
        .next()
        .unwrap_or_default()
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
        None => literal_start(raw),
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
            None if literal
                && spec.long_values.iter().any(|option| {
                    *option == long
                        || (spec.abbreviate && !long.is_empty() && option.starts_with(long))
                }) =>
            {
                Found::SkipNext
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

/// Words before `--`, without the separate values of options. A value that
/// happens to look like a flag must not change the command's mode.
fn option_words<'a, 'w: 'a>(
    spec: &'a Spec,
    words: &'a [&'w str],
) -> impl Iterator<Item = &'w str> + 'a {
    let mut words = words.iter().copied();
    std::iter::from_fn(move || {
        let word = words.next()?;
        match read_word(spec, word) {
            Found::End => return None,
            Found::Next | Found::SkipNext => {
                words.next();
            }
            Found::Attached(_) | Found::Nothing => {}
        }
        Some(word)
    })
    .fuse()
}

/// `value` read from the folder `base` when it is relative. Whether it is
/// can be told only after bash expands it (`-C "$HOME"`), so the words stay
/// separate and [`target`] reads them in turn.
fn join(base: Option<FolderWord>, value: FolderWord) -> FolderWord {
    let Some(base) = base else {
        return value;
    };
    let mut words = match base {
        FolderWord::Raw(raw) => vec![raw],
        FolderWord::Chain(words) => words,
        FolderWord::Unknown | FolderWord::Unreadable | FolderWord::Parent(_) => {
            return FolderWord::Unknown
        }
    };
    match value {
        FolderWord::Raw(raw) => words.push(raw),
        FolderWord::Chain(more) => words.extend(more),
        FolderWord::Unknown | FolderWord::Unreadable | FolderWord::Parent(_) => {
            return FolderWord::Unknown
        }
    }
    FolderWord::Chain(words)
}

/// Git subcommands that only read, whatever folder `-C`, `--work-tree` or
/// `--git-dir` names. Any other subcommand (an alias too) may write there.
const GIT_READERS: &[&str] = &[
    "status",
    "log",
    "show",
    "diff",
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

// These inspect revisions without selecting a diff or refreshing the index.
pub(super) fn git_revision_reader(subcommand: &str) -> bool {
    matches!(subcommand, "merge-base" | "rev-parse")
}

/// Git's global options that take the next word as a value that is not a
/// folder.
const GIT_GLOBAL_VALUES: &[&str] = &["-c", "--namespace", "--config-env", "--super-prefix"];

/// Long options of `git clone`, `git init` and `git worktree add` whose
/// value, in the next word, is not the new folder.
const GIT_OPERAND_VALUES: &[&str] = &[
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
        if subcommand == "config" {
            out.extend(write_options(&git_config_options(), rest));
        }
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
    if git_revision_reader(subcommand) || GIT_READERS.contains(&subcommand) {
        return true;
    }
    match subcommand {
        "branch" | "tag" => {
            let spec = if subcommand == "branch" {
                Spec {
                    values: "u",
                    long_values: &["set-upstream-to", "format", "sort"],
                    bundles: true,
                    ..Spec::default()
                }
            } else {
                Spec {
                    values: "mFu",
                    optional: "n",
                    long_values: &[
                        "message",
                        "file",
                        "local-user",
                        "cleanup",
                        "format",
                        "sort",
                        "trailer",
                    ],
                    bundles: true,
                    ..Spec::default()
                }
            };
            let flags = option_words(&spec, rest);
            let lists = flags
                .filter_map(decode_literal_word)
                .any(|word| matches!(word.as_str(), "-l" | "--list"));
            lists
                || file_writes::operands(&spec, rest).is_empty()
                    && !option_words(&spec, rest)
                        .filter_map(decode_literal_word)
                        .any(|word| {
                            matches!(
                                word.as_str(),
                                "--edit-description"
                                    | "--unset-upstream"
                                    | "-u"
                                    | "--set-upstream-to"
                            ) || word.starts_with("--set-upstream-to=")
                                || word.starts_with("-u")
                        })
        }
        "remote" => {
            rest.iter()
                .all(|raw| decode_literal_word(raw).is_some_and(|word| word.starts_with('-')))
                || matches!(
                    rest.first()
                        .and_then(|raw| decode_literal_word(raw))
                        .as_deref(),
                    Some("show" | "get-url")
                )
        }
        "stash" | "worktree" => {
            rest.first()
                .and_then(|raw| decode_literal_word(raw))
                .as_deref()
                == Some("list")
        }
        "config" => option_words(&git_config_options(), rest)
            .map_while(|raw| decode_literal_word(raw).filter(|word| word.starts_with('-')))
            .any(|word| {
                matches!(
                    word.as_str(),
                    "-l" | "--list" | "--get" | "--get-all" | "--get-regexp"
                )
            }),
        _ => false,
    }
}

fn git_config_options() -> Spec {
    Spec {
        short: "f",
        long: &["file"],
        long_values: &["blob", "type", "default", "comment"],
        ..Spec::default()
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
        let decoded = decode_literal_word(raw);
        let literal = decoded.is_some();
        let word = decoded.as_deref().unwrap_or_else(|| literal_start(raw));
        if !options || (literal && word == "-") || (!word.is_empty() && !word.starts_with('-')) {
            out.push(if literal {
                FolderWord::Raw((*raw).to_owned())
            } else {
                FolderWord::Unknown
            });
            continue;
        }
        if literal && word == "--" {
            options = false;
        } else if let Some((name, _)) = word.strip_prefix("--").and_then(|s| s.split_once('=')) {
            // After a fixed `--name=`, the value belongs to this word,
            // even if the scanner can't read the value itself.
            if !name.is_empty() && "separate-git-dir".starts_with(name) {
                let spec = Spec {
                    long: &["separate-git-dir"],
                    abbreviate: true,
                    ..Spec::default()
                };
                if let Found::Attached(value) = read_word(&spec, raw) {
                    separate.push(value);
                }
            }
        } else if !literal {
            // An expansion may change which option this is, or leave a
            // value-taking short option with no attached value. The later
            // operands then have no fixed positions.
            if !word
                .strip_prefix('-')
                .filter(|_| !word.starts_with("--"))
                .and_then(git_short_value)
                .is_some_and(|rest| !rest.is_empty())
            {
                return (vec![FolderWord::Unknown], separate);
            }
        } else if word == "--separate-git-dir" {
            if let Some(dir) = words.get(index) {
                separate.push(FolderWord::Raw((*dir).to_owned()));
                index += 1;
            }
        } else if let Some(letters) = word.strip_prefix('-').filter(|_| !word.starts_with("--")) {
            if git_short_value(letters) == Some("") {
                index += 1;
            }
        } else if GIT_OPERAND_VALUES.contains(&word) {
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

/// In a cluster like `-qbdoc`, the first letter that takes a value takes
/// the rest of the word. With no remainder (`-qb`), it takes the next word.
fn git_short_value(letters: &str) -> Option<&str> {
    let at = letters.find(['b', 'B', 'o', 'c', 'u', 'j'])?;
    Some(&letters[at + 1..])
}

#[cfg(test)]
mod tests {
    use super::{write_folders, FolderWord};

    fn folders(head: &str, words: &[&str]) -> Vec<String> {
        write_folders(head, words)
            .into_iter()
            .map(|folder| match folder {
                FolderWord::Raw(raw) => raw,
                FolderWord::Chain(words) => words.join(" | "),
                FolderWord::Unknown | FolderWord::Unreadable => "?".to_owned(),
                FolderWord::Parent(raw) => format!("{raw}/.."),
            })
            .collect()
    }

    #[test]
    fn option_folders_are_read_as_the_tools_read_them() {
        assert_eq!(folders("tar", &["xCf", "d", "a.tar"]), ["d"]);
        assert_eq!(folders("tar", &["xfC", "a.tar", "d"]), ["d"]);
        assert_eq!(folders("tar", &["-xfC", "a.tar"]), Vec::<String>::new());
        assert_eq!(
            folders("tar", &["-x", "-C", "a", "-C", "b"]),
            ["a", "a | b"]
        );
        // Each value is expanded before it is read from the previous
        // folder (see `target`), so an absolute one stays in the chain.
        assert_eq!(folders("tar", &["-C", "a", "-C", "/b"]), ["a", "a | /b"]);
        assert_eq!(
            folders("tar", &["xCCf", "a", "\"$HOME\"", "f.tar"]),
            ["a", "a | \"$HOME\""]
        );
        assert_eq!(
            folders("tar", &["--directory=a", "-C", "\"$HOME\"/t"]),
            ["a", "a | \"$HOME\"/t"]
        );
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
        assert_eq!(folders("git", &["-C", "a", "-C", "b", "init"]), ["a | b"]);
        assert_eq!(
            folders("git", &["-C", "a", "--work-tree=w", "checkout"]),
            ["a | w", "a"]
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

    /// Git reads a short-option cluster letter by letter: a letter that
    /// takes a value takes the rest of the word, and the next word only
    /// when nothing follows it.
    #[test]
    fn git_short_option_clusters_take_their_value_as_git_does() {
        let cases: [(&[&str], &str); 8] = [
            (&["worktree", "add", "-q", "-bdoc", "../wt"], "../wt"),
            (&["worktree", "add", "-q", "-bfoo", "../wt"], "../wt"),
            (&["init", "-q", "-bgo", "../n"], "../n"),
            (&["clone", "-qob", ".", "../c"], "../c"),
            (&["clone", "-q", "-cuser.name=bob", ".", "../c"], "../c"),
            (&["clone", "-ccore.x=auto", ".", "../c"], "../c"),
            // A value-taking letter at the end of a cluster takes the next
            // word.
            (&["clone", "-qb", "main", ".", "../c"], "../c"),
            (&["worktree", "add", "-fB", "t", "../wt"], "../wt"),
        ];
        for (words, folder) in cases {
            assert_eq!(folders("git", words), [folder], "{words:?}");
        }
    }

    #[test]
    fn git_options_with_expansions_keep_known_operand_positions() {
        for option in ["--branch=\"$B\"", "--origin=${O:-up}", "-qbmain\"$B\""] {
            assert_eq!(folders("git", &["clone", option, ".", "../c"]), ["../c"]);
        }
        assert_eq!(
            folders("git", &["clone", "--branch", "\"$B\"", ".", "../c"]),
            ["../c"]
        );
        assert_eq!(
            folders(
                "git",
                &[
                    "clone",
                    "--branch=\"$B\"",
                    "--separate-git-dir=\"$D\"",
                    ".",
                    "c"
                ]
            ),
            ["c", "\"$D\""]
        );
        for option in ["--bran\"$X\"", "\"$OPT\"", "-qb\"$B\""] {
            assert_eq!(folders("git", &["clone", option, ".", "../c"]), ["?"]);
        }
    }

    /// A relative folder is read from the previous one only when it is
    /// still relative after expansion.
    #[cfg(unix)]
    #[test]
    fn chained_folders_are_expanded_before_they_are_joined() {
        use super::target;
        use crate::bash_permissions::scan::PathArgTarget;
        use std::path::{Path, PathBuf};
        let cwd = Path::new("/workspace/project");
        let resolve = |head: &str, words: &[&str]| -> Vec<Option<PathBuf>> {
            write_folders(head, words)
                .iter()
                .map(|folder| match target(folder, Some(cwd)) {
                    PathArgTarget::Path(path) => Some(path),
                    _ => None,
                })
                .collect()
        };
        let path = |text: &str| Some(PathBuf::from(text));
        assert_eq!(
            resolve(
                "tar",
                &["-xf", "a.tar", "-C", "sub", "-C", "\"$PWD/../other\""]
            ),
            [path("/workspace/project/sub"), path("/workspace/other")]
        );
        assert_eq!(
            resolve("tar", &["-C", "sub", "-C", "in", "-C", ".."]),
            [
                path("/workspace/project/sub"),
                path("/workspace/project/sub/in"),
                path("/workspace/project/sub")
            ]
        );
        assert_eq!(
            resolve("git", &["-C", "sub", "diff", "--output=\"$PWD\"/../d"]),
            [path("/workspace/d")]
        );
        // After a value the scan can't place, a relative one is unknown
        // too, while an absolute one is still placed.
        assert_eq!(
            resolve("tar", &["-C", "\"$D\"", "-C", "x", "-C", "/abs"]),
            [None, None, path("/abs")]
        );
    }
}
