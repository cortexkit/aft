//! Folders where a command may create symlinks the scan can't list.
//!
//! Extracting an archive, checking out or merging in git, a recursive copy
//! and moving a folder can each put symlinks anywhere below their
//! destination, with targets the scan can't read from the line. A later
//! path below that folder may then lead anywhere, so it is unknown. Copying
//! or moving a symlink itself (`cp -P`, `cp -a`, `mv`, `rsync -l`) puts a
//! link at the destination, whose relative target reads from its new
//! folder, so there the destination itself is unknown too.

use std::path::{Path, PathBuf};

use super::path_resolution::Region;

/// Commands that can create symlinks (see `created_links`).
pub(super) const LINK_COMMANDS: &[&str] = &[
    "ln",
    "link",
    "cp",
    "mv",
    "tar",
    "bsdtar",
    "gtar",
    "unzip",
    "7z",
    "7za",
    "7zr",
    "7zz",
    "git",
    "rsync",
    "cmake",
    "cpio",
    "pax",
    "ditto",
    "unar",
    "jar",
    "patch",
    "rename",
    "rename.ul",
];

/// Whether the command `head` may create symlinks: one of
/// [`LINK_COMMANDS`], or an interpreter that may run code given on the
/// command line (see `inline_code`).
pub(super) fn makes_links(head: &str) -> bool {
    LINK_COMMANDS.contains(&head) || super::inline_code::interpreter(head)
}

/// The folders below which `head args…`, run in `cwd`, may create
/// symlinks: empty for a command that makes none, `None` for anywhere (the
/// folder can't be told).
pub(super) fn regions(head: &str, args: &[&str], cwd: Option<&Path>) -> Option<Vec<Region>> {
    let words: Vec<Option<String>> = args
        .iter()
        .map(|arg| crate::bash_parse::decode_literal_word(arg))
        .collect();
    let below = |roots: Option<Vec<PathBuf>>| {
        roots.map(|roots| roots.into_iter().map(|root| (root, false)).collect())
    };
    match head {
        // Code given on the command line may make links anywhere.
        _ if super::inline_code::interpreter(head) => {
            if super::inline_code::runs_inline_code(head, args) {
                None
            } else {
                Some(Vec::new())
            }
        }
        "tar" | "bsdtar" | "gtar" => below(tar(&words, cwd)),
        "unzip" => below(in_option_folder(&words, "-d", cwd)),
        "7z" | "7za" | "7zr" | "7zz" => below(seven_zip(&words, cwd)),
        "git" => below(git(&words, cwd)),
        "rsync" | "cp" | "mv" => copy(head, &words, cwd),
        "cmake" => cmake(&words, cwd),
        // Archivers and copiers the scan doesn't read the options of.
        "cpio" | "pax" | "ditto" | "unar" => None,
        // `patch` makes the symlinks a git diff adds (mode 120000), and
        // `rename` moves names, links the line made among them, to names
        // computed from its words.
        "patch" | "rename" | "rename.ul" => None,
        "jar"
            if words
                .first()
                .is_none_or(|first| first.as_deref().is_none_or(|first| first.contains('x'))) =>
        {
            None
        }
        _ => Some(Vec::new()),
    }
}

/// `cmake -E` copies, renames and extractions, which keep symlinks.
/// `create_symlink` and `create_hardlink` are read as `ln` (see
/// `created_links`).
fn cmake(words: &[Option<String>], cwd: Option<&Path>) -> Option<Vec<Region>> {
    let Some(at) = words.iter().position(|word| word.as_deref() == Some("-E")) else {
        return Some(Vec::new());
    };
    match words.get(at + 1)?.as_deref()? {
        "tar" => tar(&words[at + 2..], cwd)
            .map(|roots| roots.into_iter().map(|root| (root, false)).collect()),
        "copy"
        | "copy_directory"
        | "copy_if_different"
        | "copy_directory_if_different"
        | "rename" => None,
        _ => Some(Vec::new()),
    }
}

/// The physical folder `text` names from `cwd`.
fn folder(text: &str, cwd: Option<&Path>) -> Option<PathBuf> {
    super::scan::resolve_physical(&super::scan::joined_path(text, cwd)?)
}

/// The region of a copy or move: its destination, and the destination
/// itself when a source may be a symlink, which lands there as a link. A
/// `cp` that copies neither folders nor links, and an `mv` of neither,
/// makes none. Every way the tools read the words counts (see
/// `copy_options`); `None` when the scan can't read them.
fn copy(program: &str, words: &[Option<String>], cwd: Option<&Path>) -> Option<Vec<Region>> {
    let readings = super::copy_options::readings(program, words)?;
    let makes_links = match program {
        "cp" => readings.iter().any(copies_links),
        "mv" => readings.iter().any(|reading| moves_folder(reading, cwd)),
        _ => true,
    };
    if !makes_links {
        return Some(Vec::new());
    }
    let mut regions: Vec<Region> = Vec::new();
    for reading in &readings {
        // Without operands nothing is copied.
        let Some((destination, sources)) = reading.split() else {
            continue;
        };
        let destination = destination.as_deref()?;
        // An rsync `host:path` destination isn't local.
        if program == "rsync"
            && destination
                .split_once(':')
                .is_some_and(|(host, _)| !host.contains('/'))
        {
            continue;
        }
        let root = folder(destination, cwd)?;
        let itself = sources.iter().any(|source| match source.as_deref() {
            Some(source) => super::created_links::may_be_symlink(source, cwd),
            None => true,
        });
        match regions.iter_mut().find(|(known, _)| *known == root) {
            Some(region) => region.1 |= itself,
            None => regions.push((root, itself)),
        }
    }
    Some(regions)
}

fn tar(words: &[Option<String>], cwd: Option<&Path>) -> Option<Vec<PathBuf>> {
    fn literal(word: &Option<String>) -> &str {
        word.as_deref().unwrap_or("")
    }
    // `tar xzf a.tgz`: the first word holds the letters without a dash.
    let old_style = words
        .first()
        .and_then(Option::as_deref)
        .is_some_and(|first| !first.starts_with('-') && first.contains('x'));
    let extracts = old_style
        || words.iter().map(literal).any(|word| {
            matches!(word, "--extract" | "--get")
                || (word.starts_with('-') && !word.starts_with("--") && word.contains('x'))
        });
    if !extracts {
        return Some(Vec::new());
    }
    if words.iter().any(Option::is_none) {
        return None;
    }
    let mut roots = vec![folder(".", cwd)?];
    let mut words = words.iter().map(literal);
    while let Some(word) = words.next() {
        let target = if word == "-C" || word == "--directory" {
            words.next()
        } else if let Some(dir) = word.strip_prefix("--directory=") {
            Some(dir)
        } else if let Some(dir) = word.strip_prefix("-C").filter(|dir| !dir.is_empty()) {
            Some(dir)
        } else {
            continue;
        };
        roots.push(folder(target?, cwd)?);
    }
    Some(roots)
}

/// The folder an extraction writes to: the value of `option` (`-d dir` or
/// `-ddir`), else the working directory.
fn in_option_folder(
    words: &[Option<String>],
    option: &str,
    cwd: Option<&Path>,
) -> Option<Vec<PathBuf>> {
    if words.iter().any(Option::is_none) {
        return None;
    }
    let mut roots = vec![folder(".", cwd)?];
    let mut words = words.iter().flatten();
    while let Some(word) = words.next() {
        if word == option {
            roots.push(folder(words.next()?, cwd)?);
        } else if let Some(dir) = word.strip_prefix(option).filter(|dir| !dir.is_empty()) {
            roots.push(folder(dir, cwd)?);
        }
    }
    Some(roots)
}

fn seven_zip(words: &[Option<String>], cwd: Option<&Path>) -> Option<Vec<PathBuf>> {
    match words.first()?.as_deref() {
        Some("x" | "e") => in_option_folder(words, "-o", cwd),
        Some(_) => Some(Vec::new()),
        None => None,
    }
}

/// Git subcommands that write the work tree; `reset` only with one of
/// [`RESET_WRITES`].
const WORK_TREE_WRITES: &[&str] = &[
    "checkout",
    "mv",
    "switch",
    "restore",
    "pull",
    "merge",
    "stash",
    "apply",
    "am",
    "cherry-pick",
    "rebase",
    "revert",
    "submodule",
];
const RESET_WRITES: &[&str] = &["--hard", "--merge", "--keep"];

fn git(words: &[Option<String>], cwd: Option<&Path>) -> Option<Vec<PathBuf>> {
    let mut start = cwd.map(Path::to_path_buf);
    let mut work_tree = None;
    let mut index = 0;
    // Global options come before the subcommand.
    let subcommand = loop {
        // `git --version` and the like run no subcommand.
        let Some(word) = words.get(index) else {
            return Some(Vec::new());
        };
        let word = word.as_deref()?;
        index += 1;
        match word {
            "-C" => {
                // An expansion leaves the folder unknown, which matters only
                // for a subcommand that writes the work tree.
                let dir = words.get(index)?.as_deref();
                index += 1;
                start = dir.and_then(|dir| super::scan::joined_path(dir, start.as_deref()));
            }
            "-c" | "--git-dir" | "--namespace" | "--exec-path" | "--config-env" => index += 1,
            "--work-tree" => {
                work_tree = Some(words.get(index)?.as_deref()?.to_owned());
                index += 1;
            }
            _ if word.starts_with("--work-tree=") => {
                work_tree = Some(word["--work-tree=".len()..].to_owned());
            }
            _ if word.starts_with('-') => {}
            _ => break word,
        }
    };
    let rest = &words[index..];
    // A word with an expansion is not read as one of these options, as for
    // any other dynamic argument.
    let has = |options: &[&str]| {
        rest.iter()
            .any(|word| word.as_deref().is_some_and(|word| options.contains(&word)))
    };
    let writes =
        WORK_TREE_WRITES.contains(&subcommand) || (subcommand == "reset" && has(RESET_WRITES));
    if subcommand == "clone" || (subcommand == "worktree" && has(&["add", "move"])) {
        // The new folder's place comes from the remaining words; treat it
        // as unknown.
        return None;
    }
    if !writes {
        return Some(Vec::new());
    }
    let root = match work_tree {
        Some(tree) => folder(&tree, start.as_deref())?,
        None => repository_root(&super::scan::resolve_physical(&start?)?),
    };
    Some(vec![root])
}

/// The nearest folder at or above `dir` that holds `.git`, else `dir`.
fn repository_root(dir: &Path) -> PathBuf {
    dir.ancestors()
        .find(|folder| folder.join(".git").symlink_metadata().is_ok())
        .unwrap_or(dir)
        .to_path_buf()
}

/// Whether `cp` copies folders (`-r`, `-R`, `-a`), which keeps the
/// symlinks inside them, or copies a symlink as a link (`-P`, `-d`,
/// `--no-dereference`, `-a`).
fn copies_links(reading: &super::copy_options::Reading) -> bool {
    reading.has(&[
        "-r",
        "-R",
        "-a",
        "-P",
        "-d",
        "--recursive",
        "--archive",
        "--no-dereference",
    ])
}

/// Whether `mv` moves a folder or a symlink, whose relative links lead
/// elsewhere from their new place. A folder the line creates is not on
/// disk yet, so one that may hold links the line made counts as well.
fn moves_folder(reading: &super::copy_options::Reading, cwd: Option<&Path>) -> bool {
    let Some((_, sources)) = reading.split() else {
        return false;
    };
    // A source with an expansion or a pattern may name a symlink or a
    // folder, as for `copy`.
    sources.iter().any(|source| {
        let Some(source) = source.as_deref() else {
            return true;
        };
        let Some(path) = super::scan::joined_path(source, cwd) else {
            return true;
        };
        super::created_links::may_be_symlink(source, cwd)
            || path
                .symlink_metadata()
                .is_ok_and(|metadata| metadata.is_dir())
            || super::created_links::holds_links(source, cwd)
    })
}
