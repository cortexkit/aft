//! Symbolic links inside folders that a command copies as a whole tree.
//!
//! `cp -a`/`-R`/`-r`, `rsync -a`/`-l`, `ditto` and `tar` copy a link inside a
//! folder as a link. A relative link can lead somewhere different after the
//! copy, so count both the original and the relocated targets as writes.
//!
//! Only links already on disk when the line is scanned are seen. Links an
//! earlier command of the same line makes are reported by that command (`ln`
//! sources are writes); links that unmodeled programs make, and archives
//! `tar` extracts, are not.

use std::path::{Path, PathBuf};

use super::scan::{capturing_omitted_targets, record_omitted_target};
use crate::access_policy::{AccessOperation, GrantKind};

mod destination;
pub(super) mod tar;

use destination::Placement;

pub(super) fn is_copy(head: &str) -> bool {
    matches!(head, "cp" | "rsync" | "ditto") || tar::is_tar(head)
}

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
    /// There were more entries than the scanner could inspect.
    Budget,
    /// A folder or link could not be read, or the location of a copied
    /// relative link is not known.
    Tree,
}

/// How the scan finds the paths a word names.
pub(super) struct Paths<'a> {
    /// Where a word leads, following every link: `Ok(None)` for a word the
    /// scanner can't resolve to a path (an expansion), `Err(())` for a
    /// relative word whose folder is unknown.
    pub resolve: &'a dyn Fn(&str, Option<&Path>) -> Result<Option<PathBuf>, ()>,
    /// The original path when the word itself names a symbolic link.
    pub link_path: &'a dyn Fn(&str, Option<&Path>) -> Option<PathBuf>,
}

pub(super) struct Command<'a> {
    pub head: &'a str,
    pub args: &'a [String],
    /// A literal tar reader immediately downstream of this command, if any.
    pub tar_reader: Option<&'a [String]>,
}

/// Append every target that can be resolved, even when the copy also needs
/// exact approval for paths that cannot be resolved.
pub(super) fn link_targets(
    command: Command<'_>,
    cwd: Option<&Path>,
    budget: &mut Budget,
    targets: &mut Vec<PathBuf>,
    unquote: impl Fn(&str) -> String,
    paths: &Paths<'_>,
) -> Result<(), Unknown> {
    let Command {
        head,
        args,
        tar_reader,
    } = command;
    let capturing = capturing_omitted_targets();
    let mut result = Ok(());
    let mut inspect = |word: &str,
                       base: Option<&Path>,
                       placement: &dyn Fn(&Path) -> Placement,
                       record_read_tree| {
        // A glob copies the entries it matches; the folder in front of the
        // first glob character holds all of them.
        let glob = word.find(['*', '?', '[']);
        let lookup = match glob {
            Some(glob) => word[..glob].rfind('/').map_or(".", |slash| &word[..=slash]),
            None => word,
        };
        let path = match (paths.link_path)(lookup, base) {
            Some(link) => Ok(Some(link)),
            None => (paths.resolve)(lookup, base),
        };
        let inspected = match path {
            Ok(Some(path)) => {
                if record_read_tree {
                    // Floors apply to the resolved operand, not to the location
                    // of a link that the copy's separate link walk inspects.
                    if let Ok(Some(resolved)) = (paths.resolve)(lookup, base) {
                        record_omitted_target(&resolved, AccessOperation::Read, GrantKind::Subtree);
                    }
                }
                let placement = if glob.is_some() {
                    Placement::Unknown
                } else {
                    placement(&path)
                };
                walk(&path, &placement, budget, targets)
            }
            Ok(None) => Ok(()),
            Err(()) => Err(Unknown::Folder),
        };
        if let Err(problem) = inspected {
            // Exhausting the budget must not hide a different failure the
            // scan already found in another source.
            if !matches!(problem, Unknown::Budget) || result.is_ok() {
                result = Err(problem);
            }
        }
    };
    if tar::is_tar(head) {
        tar::inspect(
            args,
            tar_reader,
            cwd,
            &unquote,
            paths,
            &mut |word, base, place, recursive| {
                inspect(word, base, place, capturing && recursive);
            },
        );
    } else {
        for copy in destination::Copy::parses(head, args, &unquote)? {
            let dest = copy.destination(cwd, &unquote, paths);
            if capturing && head == "ditto" {
                if let Some(dest) = &dest {
                    record_omitted_target(dest, AccessOperation::Write, GrantKind::Subtree);
                }
            }
            for word in &copy.sources {
                inspect(
                    word,
                    cwd,
                    &|path| copy.place(word, path, dest.as_deref(), &unquote),
                    capturing && head == "ditto",
                );
            }
        }
    }
    result
}

/// Add where every link at or below `path` leads, without following links
/// to folders.
fn walk(
    path: &Path,
    placement: &Placement,
    budget: &mut Budget,
    targets: &mut Vec<PathBuf>,
) -> Result<(), Unknown> {
    walk_with(path, placement, budget, targets, |path| {
        std::fs::read_dir(path).map(|entries| entries.map(|entry| entry.map(|entry| entry.path())))
    })
}

fn walk_with<I>(
    path: &Path,
    placement: &Placement,
    budget: &mut Budget,
    targets: &mut Vec<PathBuf>,
    mut read_children: impl FnMut(&Path) -> std::io::Result<I>,
) -> Result<(), Unknown>
where
    I: Iterator<Item = std::io::Result<PathBuf>>,
{
    budget.remaining = budget.remaining.checked_sub(1).ok_or(Unknown::Budget)?;
    let mut pending = vec![path.to_owned()];
    let mut incomplete = false;
    let mut exhausted = false;
    while let Some(entry) = pending.pop() {
        let file_type = match std::fs::symlink_metadata(&entry) {
            Ok(metadata) => metadata.file_type(),
            // A word that names nothing yet copies nothing that is on disk.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => {
                incomplete = true;
                continue;
            }
        };
        if file_type.is_symlink() {
            incomplete |= !record_target(&entry, targets);
            let Ok(target) = std::fs::read_link(&entry) else {
                incomplete = true;
                continue;
            };
            if !target.is_absolute() {
                let relative = entry.strip_prefix(path).expect("walk stays under its root");
                incomplete |= !placement.record(relative, &target, targets);
            }
        } else if file_type.is_dir() {
            if budget.remaining == 0 {
                exhausted = true;
                continue;
            }
            let Ok(mut entries) = read_children(&entry) else {
                incomplete = true;
                continue;
            };
            while budget.remaining > 0 {
                let Some(entry) = entries.next() else { break };
                budget.remaining -= 1;
                match entry {
                    Ok(entry) => pending.push(entry),
                    Err(_) => incomplete = true,
                }
            }
            // Don't pull another entry to check for EOF. Still inspect the paths
            // already paid for so their link targets aren't lost.
            exhausted |= budget.remaining == 0;
        }
    }
    if incomplete {
        Err(Unknown::Tree)
    } else if exhausted {
        Err(Unknown::Budget)
    } else {
        Ok(())
    }
}

fn record_target(path: &Path, targets: &mut Vec<PathBuf>) -> bool {
    if let Some(target) = super::path_resolution::resolve(path, false) {
        targets.push(target);
        true
    } else {
        false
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
        let result = walk_with(
            directory.path(),
            &Placement::Unknown,
            &mut budget,
            &mut Vec::new(),
            |path| {
                let path = path.to_owned();
                Ok((0..20).map(move |index| {
                    read_count.set(read_count.get() + 1);
                    Ok(path.join(index.to_string()))
                }))
            },
        );
        assert!(matches!(result, Err(Unknown::Budget)));
        assert_eq!(reads.get(), 3, "the root uses one of the four entries");
    }
}
