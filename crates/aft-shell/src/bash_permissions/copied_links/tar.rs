use std::path::{Component, Path, PathBuf};

use super::{Paths, Placement};

pub(in super::super) fn is_tar(head: &str) -> bool {
    matches!(head, "tar" | "gtar" | "bsdtar")
}

enum Operand<'a> {
    Directory(Option<&'a str>),
    /// A member as written, and whether tar walks it when it is a folder.
    Member(&'a str, bool),
}

struct Tar<'a> {
    operands: Vec<Operand<'a>>,
    stream: bool,
    create: bool,
    writes: bool,
    extract: bool,
    known_layout: bool,
    /// `-h`, `--dereference` (GNU) or `-L` (bsdtar): links inside the
    /// archived trees are followed and the files they lead to archived.
    dereference: bool,
    /// Whether every option is one that names no files to archive beyond
    /// the member operands (`-T`, `--files-from` and unknown options do).
    known_members: bool,
}

/// Short options that add no member beyond the operands.
const MEMBER_SAFE_LETTERS: &str = "AabCcfHhJjkLmOoPpSsUuvXxzZ";

/// Short options that take a value, the rest of the word or else the next
/// word, in both GNU tar and bsdtar.
const VALUE_LETTERS: &str = "bCfX";

/// Short options that take a value in one tar and none in the other: GNU's
/// `-H FORMAT` and `-L LENGTH` are bsdtar's link-following flags, and
/// bsdtar's `-s PATTERN` is GNU's `--same-order`. A next word that is not
/// an option reads the same either way, as a member or as a value that the
/// scan checks as a member, which only adds a path to check.
const AMBIGUOUS_LETTERS: &str = "HLs";

/// Long options among [`MEMBER_SAFE_LONG`] that take a value, after `=` or
/// in the next word.
const VALUED_LONG: &[&str] = &[
    "directory",
    "exclude",
    "exclude-from",
    "file",
    "format",
    "group",
    "mode",
    "mtime",
    "owner",
    "sort",
    "transform",
];

/// Long options that add no member beyond the operands.
const MEMBER_SAFE_LONG: &[&str] = &[
    "absolute-names",
    "append",
    "auto-compress",
    "bzip2",
    "catenate",
    "concatenate",
    "create",
    "dereference",
    "directory",
    "exclude",
    "exclude-caches",
    "exclude-from",
    "exclude-vcs",
    "exclude-vcs-ignores",
    "extract",
    "file",
    "format",
    "get",
    "group",
    "gzip",
    "lzma",
    "mode",
    "mtime",
    "no-recursion",
    "numeric-owner",
    "owner",
    "preserve-permissions",
    "same-permissions",
    "sort",
    "totals",
    "transform",
    "update",
    "verbose",
    "xz",
    "zstd",
];

impl<'a> Tar<'a> {
    fn parse(args: &'a [String], unquote: &impl Fn(&str) -> String) -> Self {
        let mut tar = Self {
            operands: Vec::new(),
            stream: false,
            create: false,
            writes: false,
            extract: false,
            known_layout: true,
            dereference: false,
            known_members: true,
        };
        let mut only_members = false;
        // GNU tar reads `--no-recursion` for the members after it only, and
        // bsdtar for all of them, so each member walks unless it follows one.
        let mut recursing = true;
        let mut args = args.iter().map(String::as_str).enumerate().peekable();
        while let Some((index, raw)) = args.next() {
            let word = unquote(raw);
            // Traditional tar bundles options in the first word without a
            // dash. Values for these letters are separate arguments.
            let old_style = index == 0 && !word.starts_with('-');
            if only_members || (!old_style && (!word.starts_with('-') || word == "-")) {
                tar.operands.push(Operand::Member(raw, recursing));
            } else if word == "--" {
                only_members = true;
            } else if let Some(long) = word.strip_prefix("--") {
                let (name, value) = long
                    .split_once('=')
                    .map_or((long, None), |(n, v)| (n, Some(v)));
                tar.known_members &= MEMBER_SAFE_LONG.contains(&name);
                // Every option that takes a value takes it here, so the next
                // word is never read as an option of its own: in
                // `--exclude --no-recursion`, the second word is a pattern.
                let value = match value {
                    Some(_) => raw.strip_prefix(&word[..name.len() + 3]),
                    None if VALUED_LONG.contains(&name) => args.next().map(|(_, raw)| raw),
                    None => None,
                };
                match name {
                    "directory" => tar.operands.push(Operand::Directory(value)),
                    "file" => tar.stream = value.is_some_and(|word| unquote(word) == "-"),
                    "create" => tar.create = true,
                    "append" | "catenate" | "concatenate" | "update" => tar.writes = true,
                    "extract" | "get" => tar.extract = true,
                    "no-recursion" => {
                        recursing = false;
                        tar.known_layout = false;
                    }
                    "verbose" | "gzip" | "bzip2" | "xz" | "zstd" => {}
                    "dereference" => {
                        tar.dereference = true;
                        tar.known_layout = false;
                    }
                    _ => tar.known_layout = false,
                }
            } else {
                for (offset, option) in word.char_indices().skip(usize::from(!old_style)) {
                    let end = offset + option.len_utf8();
                    tar.known_members &= MEMBER_SAFE_LETTERS.contains(option);
                    tar.dereference |= matches!(option, 'h' | 'L');
                    if AMBIGUOUS_LETTERS.contains(option) {
                        tar.known_layout = false;
                        // One tar reads the words after the letter as its
                        // value and the other as more options, so an option
                        // there (`-L --no-recursion`, `-Lf out.tar`) means
                        // different members to each.
                        let next_is_option = args
                            .peek()
                            .is_some_and(|&(_, next)| unquote(next).starts_with('-'));
                        if old_style || end != word.len() || next_is_option {
                            tar.known_members = false;
                        }
                        continue;
                    }
                    if VALUE_LETTERS.contains(option) {
                        let value = if old_style || end == word.len() {
                            args.next().map(|(_, raw)| raw)
                        } else {
                            raw.strip_prefix(&word[..end])
                        };
                        match option {
                            'C' => tar.operands.push(Operand::Directory(value)),
                            'f' => tar.stream = value.is_some_and(|word| unquote(word) == "-"),
                            _ => tar.known_layout = false,
                        }
                        if !old_style {
                            break;
                        }
                        continue;
                    }
                    match option {
                        'c' => tar.create = true,
                        'A' | 'r' | 'u' => tar.writes = true,
                        'x' => tar.extract = true,
                        'v' | 'z' | 'j' | 'J' => {}
                        _ => tar.known_layout = false,
                    }
                }
            }
        }
        tar
    }
}

/// Inspect each member a writing tar archives. Returns `false` when its
/// options may add members the scan can't see (`-T list`), so the trees it
/// reads are not all known.
pub(super) fn inspect(
    args: &[String],
    reader: Option<&[String]>,
    cwd: Option<&Path>,
    unquote: &impl Fn(&str) -> String,
    paths: &Paths<'_>,
    inspect: &mut impl FnMut(&str, Option<&Path>, &dyn Fn(&Path) -> Placement, bool, bool),
) -> bool {
    let tar = Tar::parse(args, unquote);
    if !tar.create && !tar.writes {
        return true;
    }
    let extraction = if tar.create && tar.stream && tar.known_layout {
        reader.and_then(|reader| extraction_folder(reader, cwd, unquote, paths))
    } else {
        None
    };
    let mut folder = cwd.map(Path::to_owned);
    for operand in tar.operands {
        match operand {
            Operand::Directory(word) => folder = change_folder(word, folder.as_deref(), paths),
            Operand::Member(word, recursive) => inspect(
                word,
                folder.as_deref(),
                &|_| {
                    if !tar.known_layout {
                        return Placement::Unknown;
                    }
                    let Some(extraction) = extraction.as_deref() else {
                        return Placement::Archive;
                    };
                    // -C changes where tar finds the source, not its member name.
                    // Tar removes leading slashes by default when writing names.
                    let word = unquote(word);
                    if word.starts_with(['~', '@']) || word.contains(['$', '`']) {
                        return Placement::Unknown;
                    }
                    let mut root = extraction.to_owned();
                    for component in Path::new(&word).components() {
                        match component {
                            Component::Normal(name) => root.push(name),
                            Component::RootDir | Component::CurDir => {}
                            _ => return Placement::Unknown,
                        }
                    }
                    Placement::Filesystem(vec![root])
                },
                recursive,
                tar.dereference,
            ),
        }
    }
    tar.known_members
}

fn change_folder(folder: Option<&str>, cwd: Option<&Path>, paths: &Paths<'_>) -> Option<PathBuf> {
    let folder = folder?;
    (paths.resolve)(folder, cwd).ok().flatten()
}

fn extraction_folder(
    args: &[String],
    cwd: Option<&Path>,
    unquote: &impl Fn(&str) -> String,
    paths: &Paths<'_>,
) -> Option<PathBuf> {
    let tar = Tar::parse(args, unquote);
    if !tar.extract || !tar.stream || !tar.known_layout {
        return None;
    }
    let mut folder = cwd.map(Path::to_owned);
    for operand in tar.operands {
        match operand {
            Operand::Directory(word) => {
                if unquote(word?).contains(['*', '?', '[']) {
                    return None;
                }
                folder = change_folder(word, folder.as_deref(), paths);
            }
            // A filtered extraction may not restore the links the writer
            // walked. Do not assume it restored the whole tree.
            Operand::Member(..) => return None,
        }
    }
    folder
}
