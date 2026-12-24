//! Links to folders below the place where an archive is unpacked. The archive
//! may hold `d/key`, and where `d` is such a link, `unzip`, Python and some
//! forms of `tar` write to the folder it leads to.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};

use super::super::{created_links, link_regions};
use super::{literal_path_target, PathArgTarget};
use crate::bash_parse::decode_literal_word;

/// Names looked at below one destination, the nearest first. A person may
/// unpack into a folder that holds more, so what lies past the limit is not
/// checked instead of refusing the command.
const NAME_LIMIT: usize = 10_000;

/// The folders outside the destination that unpacking with these words may
/// write to, through links that are on disk now. `None` when the line itself
/// moves or copies the destination there first, with links that can't be
/// listed yet.
pub(super) fn targets(head: &str, words: &[&str], cwd: Option<&Path>) -> Option<Vec<PathBuf>> {
    let python = head.starts_with("python");
    let mut roots: Vec<PathBuf> = if matches!(head, "tar" | "bsdtar" | "gtar" | "unzip") {
        // Unreadable words keep their own question.
        let regions = link_regions::regions(head, words, cwd).unwrap_or_default();
        regions.into_iter().map(|(root, _)| root).collect()
    } else if python {
        python_destination(words, cwd).into_iter().collect()
    } else {
        Vec::new()
    };
    // The working folder comes first and counts only when the words name no
    // other one.
    if roots.len() > 1 {
        roots.remove(0);
    }
    let mut found = Vec::new();
    for root in roots {
        if !root.exists()
            && root
                .to_str()
                .is_none_or(|text| created_links::holds_links(text, None))
        {
            return None;
        }
        let mut names = 0;
        let mut walked = HashSet::from([root.clone()]);
        let mut pending = VecDeque::from([root]);
        while let Some(folder) = pending.pop_front() {
            let Ok(entries) = std::fs::read_dir(&folder) else {
                continue;
            };
            for entry in entries.flatten() {
                names += 1;
                if names > NAME_LIMIT {
                    pending.clear();
                    break;
                }
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                if kind.is_dir() {
                    pending.push_back(entry.path());
                } else if kind.is_symlink() {
                    let target = super::super::path_resolution::resolve(&entry.path(), false);
                    let Some(target) = target.filter(|target| {
                        // Only Python also writes through a link to a file.
                        target.is_dir() || (python && target.is_file())
                    }) else {
                        continue;
                    };
                    if walked.insert(target.clone()) {
                        if target.is_dir() {
                            pending.push_back(target.clone());
                        }
                        found.push(target);
                    }
                }
            }
        }
    }
    Some(found)
}

/// The folder of `python3 -m zipfile -e <archive> <folder>`, and of the same
/// form of `tarfile`, whose folder may be left out.
fn python_destination(words: &[&str], cwd: Option<&Path>) -> Option<PathBuf> {
    let words: Vec<_> = words
        .iter()
        .map(|word| decode_literal_word(word).unwrap_or_default())
        .collect();
    let at = words.iter().position(|word| word == "-m")?;
    if !matches!(words.get(at + 1)?.as_str(), "zipfile" | "tarfile") {
        return None;
    }
    let extract = words
        .iter()
        .position(|word| matches!(word.as_str(), "-e" | "--extract"))?;
    let folder = words.get(extract + 2).map_or(".", String::as_str);
    match literal_path_target(folder, cwd) {
        PathArgTarget::Path(path) => Some(path),
        _ => None,
    }
}
