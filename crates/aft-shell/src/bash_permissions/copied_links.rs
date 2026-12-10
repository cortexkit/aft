//! Symbolic links inside folders that a command copies as a whole tree.
//!
//! `cp -a`/`-R`/`-r`, `rsync -a`/`-l`, `ditto` and `tar` copy a link inside a
//! folder as a link. When the link leads outside the project, the copy is a
//! new way into that place: a later write through the copied link (`cp -a sub
//! copy && echo x >> copy/l`) lands outside. So every outside place such a
//! link leads to counts as written, the same as a copied source that is
//! itself a link.
//!
//! Only links already on disk when the line is scanned are seen. Links an
//! earlier command of the same line makes are reported by that command (`ln`
//! sources are writes); links that unmodeled programs make, and archives
//! `tar` extracts, are not.

use std::path::{Path, PathBuf};

/// Bound the number of roots and directory entries inspected on one line.
const ENTRY_LIMIT: usize = 10_000;

/// The entries left to visit for one command line.
pub(super) struct Budget {
    remaining: usize,
}

impl Budget {
    pub(super) fn new() -> Self {
        Self {
            remaining: ENTRY_LIMIT,
        }
    }
}

/// Why the outside places a copy's links lead to are not known.
pub(super) enum Unknown {
    /// A copied word is relative to a folder the scan does not know.
    Folder,
    /// A tree is larger than the budget, or a folder or link in it could not
    /// be read.
    Tree,
}

/// How the scan finds the paths a word names.
pub(super) struct Paths<'a> {
    /// Where a word leads, following every link: `Ok(None)` for a word the
    /// scanner can't resolve to a path (an expansion), `Err(())` for a
    /// relative word whose folder is unknown.
    pub resolve: &'a dyn Fn(&str, Option<&Path>) -> Result<Option<PathBuf>, ()>,
    /// Whether the word itself names a symbolic link.
    pub names_link: &'a dyn Fn(&str, Option<&Path>) -> bool,
}

/// Append the targets resolved so far, even if some of the copy is unreadable.
/// `head` is the program name and `args` its words as written; `unquote`
/// removes quotes from a word.
pub(super) fn link_targets(
    head: &str,
    args: &[String],
    cwd: Option<&Path>,
    budget: &mut Budget,
    targets: &mut Vec<PathBuf>,
    unquote: impl Fn(&str) -> String,
    paths: &Paths<'_>,
) -> Result<(), Unknown> {
    for (folder, word) in copied_words(head, args, &unquote).ok_or(Unknown::Folder)? {
        // A glob copies the entries it matches; the folder in front of the
        // first glob character holds all of them.
        let word = match word.find(['*', '?', '[']) {
            Some(glob) => word[..glob].rfind('/').map_or(".", |slash| &word[..=slash]),
            None => word,
        };
        let base = match folder {
            None => cwd.map(Path::to_owned),
            Some(folder) => match (paths.resolve)(folder, cwd) {
                Ok(Some(folder)) => Some(folder),
                // A folder that can't be resolved leaves the words after it
                // without a base.
                Ok(None) | Err(()) => return Err(Unknown::Folder),
            },
        };
        match (paths.resolve)(word, base.as_deref()) {
            // A copied word that is itself a link is copied as that link.
            Ok(Some(path)) if (paths.names_link)(word, base.as_deref()) => targets.push(path),
            Ok(Some(path)) => walk(&path, budget, targets)?,
            Ok(None) => {}
            Err(()) => return Err(Unknown::Folder),
        }
    }
    Ok(())
}

/// The words a command copies as trees, each with the `tar -C` folder it is
/// relative to (`None` for the working folder). The destination of `cp`,
/// `rsync` and `ditto` is left out. Words that are values of other options
/// are kept: walking a word that is not copied can only add an ask. `None`
/// when a folder can't be told apart from its option.
fn copied_words<'w>(
    head: &str,
    args: &'w [String],
    unquote: &impl Fn(&str) -> String,
) -> Option<Vec<(Option<&'w str>, &'w str)>> {
    let words: Vec<String> = args.iter().map(|arg| unquote(arg)).collect();
    // Options as GNU reads them, anywhere before `--`. Reading more words as
    // options than BSD does only walks more.
    let options = words.iter().take_while(|word| *word != "--");
    let has_option = |letters: &[char], longs: &[&str]| {
        options.clone().any(|word| match word.strip_prefix("--") {
            Some(long) => longs.contains(&long.split('=').next().unwrap_or(long)),
            None => word.len() > 1 && word.starts_with('-') && word.contains(letters),
        })
    };
    let tar = matches!(head, "tar" | "gtar" | "bsdtar");
    let copies = match head {
        "cp" => has_option(&['a', 'R', 'r'], &["archive", "recursive"]),
        "rsync" => has_option(&['a', 'l'], &["archive", "links"]),
        "ditto" => true,
        // Only a `tar` that writes an archive reads the words as files to
        // copy; the first word may hold the letters without a dash (`tar
        // czf`).
        _ if tar => {
            const CREATE: &[char] = &['A', 'c', 'r', 'u'];
            has_option(
                CREATE,
                &["append", "catenate", "concatenate", "create", "update"],
            ) || words
                .first()
                .is_some_and(|first| !first.starts_with('-') && first.contains(CREATE))
        }
        _ => false,
    };
    if !copies {
        return Some(Vec::new());
    }
    let mut folder = None;
    let mut target_directory = false;
    let mut out = Vec::new();
    let mut operands_only = false;
    let mut index = 0;
    while index < args.len() {
        let (raw, word) = (args[index].as_str(), words[index].as_str());
        index += 1;
        if operands_only || word == "-" || !word.starts_with('-') {
            out.push((folder, raw));
            continue;
        }
        if word == "--" {
            operands_only = true;
        } else if head == "cp" {
            // `-t folder` names the destination; every operand is a source.
            if word == "--target-directory" || (!word.starts_with("--") && word.ends_with('t')) {
                target_directory = true;
                index += 1;
            } else if word.starts_with("--target-directory=")
                || (!word.starts_with("--") && word.contains('t'))
            {
                target_directory = true;
            }
        } else if tar {
            // `-C folder`, `-Cfolder`, `--directory folder` and
            // `--directory=folder` make later words relative to the folder.
            if word == "--directory" {
                folder = args.get(index).map(String::as_str);
                index += 1;
            } else if word.starts_with("--directory=") {
                // Quotes before the `=` hide where the folder starts.
                folder = Some(raw.strip_prefix("--directory=")?);
            } else if !word.starts_with("--") {
                if let Some(at) = word.find('C') {
                    if at + 1 == word.len() {
                        folder = args.get(index).map(String::as_str);
                        index += 1;
                    } else {
                        // Quotes inside the option letters hide where the
                        // folder starts.
                        folder = Some(raw.strip_prefix(&word[..=at])?);
                    }
                }
            }
        }
    }
    if !tar && !target_directory {
        out.pop();
    }
    Some(out)
}

/// Add where every link at or below `path` leads, without following links
/// to folders.
fn walk(path: &Path, budget: &mut Budget, targets: &mut Vec<PathBuf>) -> Result<(), Unknown> {
    walk_with(path, budget, targets, |path| {
        std::fs::read_dir(path).map(|entries| entries.map(|entry| entry.map(|entry| entry.path())))
    })
}

fn walk_with<I>(
    path: &Path,
    budget: &mut Budget,
    targets: &mut Vec<PathBuf>,
    mut read_children: impl FnMut(&Path) -> std::io::Result<I>,
) -> Result<(), Unknown>
where
    I: Iterator<Item = std::io::Result<PathBuf>>,
{
    budget.remaining = budget.remaining.checked_sub(1).ok_or(Unknown::Tree)?;
    let mut pending = vec![path.to_owned()];
    let mut incomplete = false;
    while let Some(path) = pending.pop() {
        let file_type = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata.file_type(),
            // A word that names nothing yet copies nothing that is on disk.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return Err(Unknown::Tree),
        };
        if file_type.is_symlink() {
            targets.push(super::path_resolution::resolve(&path, false).ok_or(Unknown::Tree)?);
        } else if file_type.is_dir() {
            if budget.remaining == 0 {
                incomplete = true;
                continue;
            }
            let mut entries = read_children(&path).map_err(|_| Unknown::Tree)?;
            while budget.remaining > 0 {
                let Some(entry) = entries.next() else { break };
                budget.remaining -= 1;
                pending.push(entry.map_err(|_| Unknown::Tree)?);
            }
            // Don't pull another entry to check for EOF. Still inspect the paths
            // already paid for so their link targets aren't lost.
            incomplete |= budget.remaining == 0;
        }
    }
    if incomplete {
        Err(Unknown::Tree)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_directory_stops_reading_at_the_entry_budget() {
        let directory = tempfile::tempdir().unwrap();
        let mut budget = Budget { remaining: 4 };
        let reads = std::cell::Cell::new(0);
        let read_count = &reads;
        let result = walk_with(directory.path(), &mut budget, &mut Vec::new(), |path| {
            let path = path.to_owned();
            Ok((0..20).map(move |index| {
                read_count.set(read_count.get() + 1);
                Ok(path.join(index.to_string()))
            }))
        });
        assert!(matches!(result, Err(Unknown::Tree)));
        assert_eq!(reads.get(), 3, "the root uses one of the four entries");
    }
}
