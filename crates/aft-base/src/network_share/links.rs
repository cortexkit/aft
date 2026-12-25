//! Links that lead to a network share.
//!
//! A repository can hold a link to `\\server\share`. The system follows a link
//! on the way of a path by itself, so before a lookup the links are read one
//! after the other, and their text decides.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How many links in one path are followed: more than Windows does, which stops
/// after 63. So a chain that is too long for this check leads nowhere.
const MAX_LINKS: usize = 64;
/// How long a folder counts as one that is no link. Lookups come in groups for
/// the same few folders, and each one would read all its parents again. A longer
/// time saves little, and a command could put a link in the folder's place.
const REMEMBERED: Duration = Duration::from_millis(20);
const MAX_REMEMBERED: usize = 4096;

static PLAIN_FOLDERS: Mutex<Option<HashMap<PathBuf, Instant>>> = Mutex::new(None);

fn is_plain(folder: &Path) -> bool {
    let folders = PLAIN_FOLDERS.lock().unwrap_or_else(|e| e.into_inner());
    folders
        .as_ref()
        .and_then(|folders| folders.get(folder))
        .is_some_and(|seen| seen.elapsed() < REMEMBERED)
}

fn remember_plain(folder: &Path) {
    let mut folders = PLAIN_FOLDERS.lock().unwrap_or_else(|e| e.into_inner());
    let folders = folders.get_or_insert_with(HashMap::new);
    if folders.len() >= MAX_REMEMBERED {
        folders.clear();
    }
    folders.insert(folder.to_path_buf(), Instant::now());
}

/// The place that `is_outside` tells from its text, to which a link on the way
/// of `path` leads, with the rest of the path behind it.
pub(super) fn leads_outside(path: &Path, is_outside: fn(&Path) -> bool) -> Option<PathBuf> {
    let mut links = MAX_LINKS;
    follow(path, &mut PathBuf::new(), &mut links, is_outside)
}

fn follow(
    path: &Path,
    reached: &mut PathBuf,
    links: &mut usize,
    is_outside: fn(&Path) -> bool,
) -> Option<PathBuf> {
    let mut parts = path.components();
    while let Some(part) = parts.next() {
        match part {
            Component::Prefix(_) | Component::RootDir => reached.push(part),
            Component::CurDir => {}
            Component::ParentDir => {
                reached.pop();
            }
            Component::Normal(name) => {
                reached.push(name);
                let rest = parts.as_path();
                let inner = !rest.as_os_str().is_empty();
                if inner && is_plain(reached) {
                    continue;
                }
                match std::fs::read_link(&*reached) {
                    Ok(target) => {
                        *links = links.checked_sub(1)?;
                        if is_outside(&target) {
                            return Some(target.join(rest));
                        }
                        reached.pop();
                        if let Some(outside) = follow(&target, reached, links, is_outside) {
                            return Some(outside.join(rest));
                        }
                    }
                    // Nothing below a missing folder can be a link.
                    Err(error) if error.kind() == ErrorKind::NotFound => return None,
                    Err(_) if inner => remember_plain(reached),
                    Err(_) => {}
                }
            }
        }
    }
    None
}
