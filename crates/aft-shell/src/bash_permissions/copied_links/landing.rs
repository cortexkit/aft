//! Links that already lie where a copied tree lands. `cp -r d notes/` writes
//! `d/y` to `notes/d/y`, and when that name is a link, to the file it leads
//! to. Only names that the copied tree holds are looked up, so a large
//! folder at the destination costs nothing.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use super::super::{created_links, scan};
use super::destination::{Copy, Placement};
use super::{record_target, Paths, Unknown, ENTRY_LIMIT};

/// The path below the destination folder at which `cp` creates `source`:
/// its last name, or its whole path with `--parents`. `None` when `source`
/// has no name of its own (`..`).
pub(in crate::bash_permissions) fn copied_name(source: &str, parents: bool) -> Option<&str> {
    if parents {
        return Some(source.trim_start_matches('/'));
    }
    Path::new(source).file_name()?.to_str()
}

/// Add where every link leads that `copy` would write through.
pub(super) fn link_targets(
    copy: &Copy,
    cwd: Option<&Path>,
    targets: &mut Vec<PathBuf>,
    unquote: &impl Fn(&str) -> String,
    paths: &Paths<'_>,
) -> Result<(), Unknown> {
    if !copy.writes_through_links {
        return Ok(());
    }
    let dest = copy.destination(cwd, unquote, paths);
    let mut pending = Vec::new();
    for word in &copy.sources {
        // The caller reports a source it can't place.
        let Ok(Some(source)) = (paths.resolve)(word, cwd) else {
            continue;
        };
        if copy.keeps_parents {
            let word = unquote(word);
            let dest = copy.written_destination(cwd, paths);
            let Some((dest, name)) = dest.zip(copied_name(&word, true)) else {
                return Err(Unknown::Tree);
            };
            pending.push((source, dest.join(name)));
        } else {
            match copy.place(word, &source, dest.as_deref(), unquote) {
                Placement::Filesystem(roots) => {
                    pending.extend(roots.into_iter().map(|root| (source.clone(), root)));
                }
                Placement::Archive | Placement::Unknown => return Err(Unknown::Tree),
            }
        }
    }
    // The caller has walked the sources within the line's budget already, so
    // this walk of the same names has its own.
    let mut left = ENTRY_LIMIT;
    let mut complete = true;
    while let Some((from, to)) = pending.pop() {
        left = left.checked_sub(1).ok_or(Unknown::Budget)?;
        if created_links::active() {
            // A link the line makes earlier isn't on disk yet.
            match scan::resolve_physical(&to) {
                Some(target) => {
                    if target != to {
                        targets.push(target);
                    }
                }
                None => complete = false,
            }
        } else {
            match to.symlink_metadata() {
                Ok(metadata) if metadata.is_symlink() => complete &= record_target(&to, targets),
                Ok(_) => {}
                // Nothing lies below a name that doesn't exist.
                Err(error)
                    if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
                {
                    continue
                }
                Err(_) => complete = false,
            }
        }
        let folder = match from.symlink_metadata() {
            Ok(metadata) if metadata.is_symlink() => copy.follows_folders && from.is_dir(),
            Ok(metadata) => metadata.is_dir(),
            Err(error) if error.kind() == ErrorKind::NotFound => false,
            Err(_) => {
                complete = false;
                false
            }
        };
        if !folder {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&from) else {
            complete = false;
            continue;
        };
        for entry in entries {
            match entry {
                Ok(entry) if pending.len() < ENTRY_LIMIT => {
                    pending.push((entry.path(), to.join(entry.file_name())));
                }
                Ok(_) => return Err(Unknown::Budget),
                Err(_) => complete = false,
            }
        }
    }
    complete.then_some(()).ok_or(Unknown::Tree)
}
