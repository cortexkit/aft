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
mod landing;
pub(super) mod tar;

use destination::Placement;
pub(super) use landing::copied_name;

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
    // `record_read_tree`: the escape check needs the tree the command reads;
    // `follows`: the command follows the links it meets inside that tree.
    let mut inspect = |word: &str,
                       base: Option<&Path>,
                       placement: &dyn Fn(&Path) -> Placement,
                       record_read_tree: bool,
                       follows: bool| {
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
        match path {
            Ok(Some(path)) => {
                if record_read_tree {
                    // Floors apply to the resolved operand, not to the location
                    // of a link that the copy's separate link walk inspects.
                    match (paths.resolve)(lookup, base) {
                        Ok(Some(resolved)) => {
                            record_omitted_target(
                                &resolved,
                                AccessOperation::Read,
                                GrantKind::Subtree,
                            );
                            if follows {
                                // Links the line makes aren't on disk yet.
                                if super::created_links::holds_links(lookup, base) {
                                    merge(&mut result, Err(Unknown::Tree));
                                }
                                merge(
                                    &mut result,
                                    follow_links(&resolved, AccessOperation::Read, budget),
                                );
                            }
                        }
                        // The tree read can't be placed, so the escape check
                        // can't clear it.
                        _ => merge(&mut result, Err(Unknown::Tree)),
                    }
                }
                let placement = if glob.is_some() {
                    Placement::Unknown
                } else {
                    placement(&path)
                };
                merge(&mut result, walk(&path, &placement, budget, targets));
            }
            // A word with an expansion may name any tree.
            Ok(None) if record_read_tree => merge(&mut result, Err(Unknown::Tree)),
            Ok(None) => {}
            Err(()) => merge(&mut result, Err(Unknown::Folder)),
        }
    };
    if tar::is_tar(head) {
        let known = tar::inspect(
            args,
            tar_reader,
            cwd,
            &unquote,
            paths,
            &mut |word, base, place, recursive, follows| {
                inspect(word, base, place, capturing && recursive, follows);
            },
        );
        if capturing && !known {
            merge(&mut result, Err(Unknown::Tree));
        }
    } else {
        let copies = destination::Copy::parses(head, args, &unquote)?;
        for copy in &copies {
            let dest = copy.destination(cwd, &unquote, paths);
            if capturing && head == "ditto" {
                if let Some(dest) = &dest {
                    record_omitted_target(dest, AccessOperation::Write, GrantKind::Subtree);
                }
            }
            for word in &copy.sources {
                // ditto copies the files a link inside the tree leads to.
                inspect(
                    word,
                    cwd,
                    &|path| copy.place(word, path, dest.as_deref(), &unquote),
                    capturing && head == "ditto",
                    true,
                );
            }
        }
        if capturing {
            for copy in &copies {
                merge(
                    &mut result,
                    landing::link_targets(copy, cwd, targets, &unquote, paths),
                );
            }
        }
    }
    result
}

/// Keep the first failure that is not an exhausted budget: running out of
/// budget must not hide a different failure the scan already found.
fn merge(result: &mut Result<(), Unknown>, next: Result<(), Unknown>) {
    if let Err(problem) = next {
        if !matches!(problem, Unknown::Budget) || result.is_ok() {
            *result = Err(problem);
        }
    }
}

/// Add where every link at or below `path` leads, without following links
/// to folders.
fn walk(
    path: &Path,
    placement: &Placement,
    budget: &mut Budget,
    targets: &mut Vec<PathBuf>,
) -> Result<(), Unknown> {
    let known = targets.len();
    let at_link = |entry: &Path| {
        let mut complete = record_target(entry, targets);
        let Ok(target) = std::fs::read_link(entry) else {
            return Err(());
        };
        if !target.is_absolute() {
            let relative = entry.strip_prefix(path).expect("walk stays under its root");
            complete &= placement.record(relative, &target, targets);
        }
        if complete {
            Ok(None)
        } else {
            Err(())
        }
    };
    let result = walk_with(path, budget, at_link, read_children);
    super::scan_report::links_below(path, &targets[known..]);
    result
}

/// Record every place a link at or below `root` leads to as accessed with
/// `operation`, for a command that follows the links it meets inside the
/// trees it walks (`grep -R`, `cp -RL`, `scp -r`, `tar -h`). A link to a
/// folder counts as that whole folder, which is walked too for the links
/// inside it. `root` itself is recorded by the caller.
pub(super) fn follow_links(
    root: &Path,
    operation: AccessOperation,
    budget: &mut Budget,
) -> Result<(), Unknown> {
    let mut walked = std::collections::HashSet::from([root.to_owned()]);
    let at_link = |entry: &Path| {
        let target = super::path_resolution::resolve(entry, false).ok_or(())?;
        if !target.is_dir() {
            record_omitted_target(&target, operation, GrantKind::File);
            return Ok(None);
        }
        // A link back to a folder already walked (a loop) adds nothing new.
        if !walked.insert(target.clone()) {
            return Ok(None);
        }
        record_omitted_target(&target, operation, GrantKind::Subtree);
        Ok(Some(target))
    };
    walk_with(root, budget, at_link, read_children)
}

/// The files that links below `root` lead to, as far as the entry limit goes
/// and leaving out links that can't be followed.
pub(super) fn linked_files(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let at_link = |entry: &Path| {
        files.extend(super::path_resolution::resolve(entry, false).filter(|path| path.is_file()));
        Ok(None)
    };
    let _ = walk_with(root, &mut Budget::new(), at_link, read_children);
    files
}

fn read_children(path: &Path) -> std::io::Result<impl Iterator<Item = std::io::Result<PathBuf>>> {
    std::fs::read_dir(path).map(|entries| entries.map(|entry| entry.map(|entry| entry.path())))
}

/// Visit `path` and everything below it, without following links unless
/// `at_link` returns a folder to walk as well. `at_link` gets each link
/// found and returns `Err(())` when it could not be read.
fn walk_with<I>(
    path: &Path,
    budget: &mut Budget,
    mut at_link: impl FnMut(&Path) -> Result<Option<PathBuf>, ()>,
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
        super::scan_report::checkpoint();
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
            match at_link(&entry) {
                Ok(Some(folder)) => pending.push(folder),
                Ok(None) => {}
                Err(()) => incomplete = true,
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
        super::scan_report::note(super::scan_report::Reason::TooComplex, None);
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
            &mut budget,
            |_| Ok(None),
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

    #[cfg(unix)]
    #[test]
    fn followed_links_that_outgrow_the_budget_are_not_cleared() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let (tree, elsewhere) = (root.join("tree"), root.join("elsewhere"));
        std::fs::create_dir(&tree).unwrap();
        std::fs::create_dir(&elsewhere).unwrap();
        for index in 0..5 {
            std::fs::write(elsewhere.join(index.to_string()), "").unwrap();
        }
        std::os::unix::fs::symlink(&elsewhere, tree.join("link")).unwrap();

        let mut budget = Budget { remaining: 4 };
        let result = follow_links(&tree, AccessOperation::Read, &mut budget);
        assert!(matches!(result, Err(Unknown::Budget)));
        let mut budget = Budget::new();
        assert!(follow_links(&tree, AccessOperation::Read, &mut budget).is_ok());
    }
}
