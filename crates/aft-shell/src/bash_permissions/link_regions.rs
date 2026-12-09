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
        "tar" | "bsdtar" | "gtar" => below(tar(&words, cwd)),
        "unzip" => below(in_option_folder(&words, "-d", cwd)),
        "7z" | "7za" | "7zr" | "7zz" => below(seven_zip(&words, cwd)),
        "git" => below(git(&words, cwd)),
        "rsync" => copy(&words, cwd, true),
        "cp" if copies_links(&words) => copy(&words, cwd, false),
        "mv" if moves_folder(&words, cwd) => copy(&words, cwd, false),
        "cmake" => cmake(&words, cwd),
        // Archivers and copiers the scan doesn't read the options of.
        "cpio" | "pax" | "ditto" | "unar" => None,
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
/// itself when a source may be a symlink, which lands there as a link.
fn copy(words: &[Option<String>], cwd: Option<&Path>, remote: bool) -> Option<Vec<Region>> {
    let roots = destination(words, cwd, remote)?;
    let operands: Vec<&Option<String>> = words
        .iter()
        .filter(|word| word.as_deref().is_none_or(|word| !word.starts_with('-')))
        .collect();
    let sources = match operands.split_last() {
        Some((_, sources)) => sources,
        None => &[][..],
    };
    let itself = sources.iter().any(|source| match source.as_deref() {
        Some(source) => super::created_links::may_be_symlink(source, cwd),
        None => true,
    });
    Some(roots.into_iter().map(|root| (root, itself)).collect())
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
fn copies_links(words: &[Option<String>]) -> bool {
    words
        .iter()
        .flatten()
        .take_while(|word| word.as_str() != "--")
        .any(|word| {
            if matches!(
                word.as_str(),
                "--recursive" | "--archive" | "--no-dereference"
            ) {
                return true;
            }
            let Some(flags) = word
                .strip_prefix('-')
                .filter(|flags| !flags.starts_with('-'))
            else {
                return false;
            };
            // The rest of a cluster after `-S` (suffix) or `-t` (folder) is
            // that option's value.
            flags
                .chars()
                .take_while(|flag| !matches!(flag, 'S' | 't'))
                .any(|flag| matches!(flag, 'r' | 'R' | 'a' | 'P' | 'd'))
        })
}

/// Whether `mv` moves a folder or a symlink, whose relative links lead
/// elsewhere from their new place.
fn moves_folder(words: &[Option<String>], cwd: Option<&Path>) -> bool {
    let operands: Vec<&Option<String>> = words
        .iter()
        .filter(|word| word.as_deref().is_none_or(|word| !word.starts_with('-')))
        .collect();
    let Some((_, sources)) = operands.split_last() else {
        return false;
    };
    // A source with an expansion is a path the scan doesn't follow, as
    // for any other command.
    sources.iter().any(|source| {
        let Some(source) = source.as_deref() else {
            return false;
        };
        let Some(path) = super::scan::joined_path(source, cwd) else {
            return true;
        };
        super::created_links::may_be_symlink(source, cwd)
            || path
                .symlink_metadata()
                .is_ok_and(|metadata| metadata.is_dir())
    })
}

/// The destination of a copy: `-t dir` or the last operand. `remote` allows
/// an rsync `host:path` destination, which isn't local.
fn destination(words: &[Option<String>], cwd: Option<&Path>, remote: bool) -> Option<Vec<PathBuf>> {
    let mut words_iter = words.iter();
    while let Some(word) = words_iter.next() {
        match word.as_deref() {
            Some("-t" | "--target-directory") => {
                return Some(vec![folder(words_iter.next()?.as_deref()?, cwd)?]);
            }
            Some(word) if word.starts_with("--target-directory=") => {
                return Some(vec![folder(&word["--target-directory=".len()..], cwd)?]);
            }
            _ => {}
        }
    }
    let last = words
        .iter()
        .rev()
        .find(|word| word.as_deref().is_none_or(|word| !word.starts_with('-')))?
        .as_deref()?;
    if remote
        && last
            .split_once(':')
            .is_some_and(|(host, _)| !host.contains('/'))
    {
        return Some(Vec::new());
    }
    Some(vec![folder(last, cwd)?])
}
