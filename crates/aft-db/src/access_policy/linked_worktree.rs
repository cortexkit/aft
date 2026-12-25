//! Read authority for other checkouts of the same repository. The caller
//! enables it only for first-party routes with an authenticated head scope.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

thread_local! {
    static HEAD_SCOPE: RefCell<HeadScope> = const { RefCell::new(HeadScope::Unset) };
}

/// Whether the call on this thread runs for a main agent, and for which of
/// its sessions.
#[derive(Clone)]
enum HeadScope {
    Unset,
    NotHead,
    Head(Arc<str>),
}

pub struct HeadScopeGuard(HeadScope, std::marker::PhantomData<*const ()>);

/// Mark the call on this thread as one of a head's session, or as not a
/// head's (`None`). Nested work can't get back what an outer call withholds.
pub fn head_scope_guard(session: Option<&str>) -> HeadScopeGuard {
    let outer = HEAD_SCOPE.with(|slot| slot.borrow().clone());
    let next = match (outer, session) {
        (HeadScope::NotHead, _) | (_, None) => HeadScope::NotHead,
        (_, Some(session)) => HeadScope::Head(session.into()),
    };
    install_head_scope(next)
}

fn install_head_scope(next: HeadScope) -> HeadScopeGuard {
    HeadScopeGuard(
        HEAD_SCOPE.with(|slot| slot.replace(next)),
        std::marker::PhantomData,
    )
}

impl Drop for HeadScopeGuard {
    fn drop(&mut self) {
        HEAD_SCOPE.with(|slot| slot.replace(std::mem::replace(&mut self.0, HeadScope::Unset)));
    }
}

/// What this thread's call may read as a head, for a thread that carries on
/// the call: without it, that thread would ask about a checkout that the call
/// itself may read.
pub struct CapturedHeadScope(HeadScope);

pub fn capture_head_scope() -> CapturedHeadScope {
    CapturedHeadScope(HEAD_SCOPE.with(|slot| slot.borrow().clone()))
}

impl CapturedHeadScope {
    pub fn install(self) -> HeadScopeGuard {
        install_head_scope(self.0)
    }
}

/// The session of the head this thread's call runs for.
pub fn head_session() -> Option<Arc<str>> {
    HEAD_SCOPE.with(|slot| match &*slot.borrow() {
        HeadScope::Head(session) => Some(session.clone()),
        HeadScope::Unset | HeadScope::NotHead => None,
    })
}

#[derive(Debug, Default)]
pub struct ProjectCache(parking_lot::Mutex<HashMap<PathBuf, Project>>);

impl ProjectCache {
    pub fn for_root(&self, root: &Path, home: &Path) -> Project {
        self.0
            .lock()
            .entry(root.to_owned())
            .or_insert_with(|| {
                Project(Arc::new(ProjectData {
                    root: root.to_owned(),
                    home: home.to_owned(),
                    git: OnceLock::new(),
                }))
            })
            .clone()
    }
}

#[derive(Debug, Clone)]
pub struct Project(Arc<ProjectData>);

impl PartialEq for Project {
    fn eq(&self, other: &Self) -> bool {
        // A project holds the shared, lazily resolved Git identity used by its policy.
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for Project {}

#[derive(Debug)]
struct ProjectData {
    root: PathBuf,
    home: PathBuf,
    git: OnceLock<Option<ProjectGit>>,
}

#[derive(Debug)]
struct ProjectGit {
    common: PathBuf,
    home: Option<PathBuf>,
}

impl Project {
    pub(super) fn admits(&self, path: &Path) -> bool {
        if self.0.git.get().is_some_and(Option::is_none) || aft_base::network_share::withheld(path)
        {
            return false;
        }
        let project = self.0.clone();
        aft_base::bounded_io::run(path, None, move |path| {
            let git = project.git.get_or_init(|| {
                let home = if project.home.as_os_str().is_empty() {
                    None
                } else {
                    Some(project.home.canonicalize().ok()?)
                };
                let common =
                    nearest_common_dir(&project.root.canonicalize().ok()?, home.as_deref())?;
                Some(ProjectGit { common, home })
            });
            let Some(git) = git.as_ref() else {
                return Ok(false);
            };
            let canonical = path.canonicalize()?;
            // Do not authorize a different path than the one already checked
            // against the protected paths, even if it is in the same checkout.
            if aft_base::path_identity::normalize_path(&canonical) != path {
                return Ok(false);
            }
            Ok(nearest_common_dir(&canonical, git.home.as_deref()).as_ref() == Some(&git.common))
        })
        .unwrap_or(false)
    }
}

fn nearest_common_dir(path: &Path, home: Option<&Path>) -> Option<PathBuf> {
    const MAX_ANCESTORS: usize = 64;
    let start = if path.metadata().ok()?.is_dir() {
        path
    } else {
        path.parent()?
    };
    for folder in start.ancestors().take(MAX_ANCESTORS) {
        if folder.parent().is_none() || home == Some(folder) {
            break;
        }
        let dot_git = folder.join(".git");
        match dot_git.symlink_metadata() {
            Ok(meta) if meta.is_dir() => return canonical_dir(&dot_git),
            Ok(meta) if meta.is_file() => return verified_linked_common_dir(&dot_git),
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            _ => return None,
        }
    }
    None
}

fn canonical_dir(path: &Path) -> Option<PathBuf> {
    let directory = path.canonicalize().ok()?;
    directory.is_dir().then_some(directory)
}

fn read_pointer(path: &Path) -> Option<String> {
    use aft_base::live_db_files::{is_live_sqlite_file_with_metadata, is_live_sqlite_handle};
    use aft_base::no_follow_file::open_no_follow;
    use aft_base::task_temp_reads::opened_location;

    const MAX_POINTER_BYTES: u64 = 16 * 1024;
    let metadata = path.symlink_metadata().ok()?;
    if !metadata.is_file() || is_live_sqlite_file_with_metadata(path, Some(&metadata)) {
        return None;
    }
    let mut file = open_no_follow(path.parent()?, path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file()
        || is_live_sqlite_handle(&metadata)
        || aft_base::path_identity::normalize_path(&opened_location(&file).ok()?)
            != aft_base::path_identity::normalize_path(path)
    {
        return None;
    }
    let mut value = String::new();
    (&mut *file)
        .take(MAX_POINTER_BYTES + 1)
        .read_to_string(&mut value)
        .ok()?;
    if value.len() as u64 > MAX_POINTER_BYTES {
        return None;
    }
    let line = value.strip_suffix('\n').unwrap_or(&value);
    let line = line.strip_suffix('\r').unwrap_or(line);
    (!line.trim().is_empty() && !line.contains(['\n', '\r', '\0'])).then(|| line.to_owned())
}

/// A `.git` pointer alone is a claim anyone who can write the checkout can
/// make. Require the repository's own worktree registration to point back.
fn verified_linked_common_dir(dot_git: &Path) -> Option<PathBuf> {
    let pointer = read_pointer(dot_git)?;
    let gitdir = canonical_dir(&dot_git.parent()?.join(pointer.strip_prefix("gitdir: ")?))?;
    let common = canonical_dir(&gitdir.join(read_pointer(&gitdir.join("commondir"))?))?;
    if gitdir.parent()? != common.join("worktrees") {
        return None;
    }
    let back = gitdir.join(read_pointer(&gitdir.join("gitdir"))?);
    (back.canonicalize().ok()? == dot_git.canonicalize().ok()?).then_some(common)
}

/// Standalone plugins can read the registered main checkout without asking.
/// Only a common directory named `.git` identifies that checkout's root.
pub fn verified_linked_main_root(worktree: &Path, common: &Path) -> Option<PathBuf> {
    let common = canonical_dir(common)?;
    if common.file_name()? != ".git"
        || verified_linked_common_dir(&worktree.canonicalize().ok()?.join(".git"))? != common
    {
        return None;
    }
    Some(aft_base::path_identity::normalize_path(common.parent()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access_policy::capture_ask_route;

    #[test]
    fn a_thread_that_carries_on_a_heads_call_keeps_its_session_and_no_more() {
        let on_its_own_thread = || {
            let captured = capture_ask_route();
            std::thread::spawn(move || {
                let before = head_session();
                let _call = captured.install();
                (before, head_session())
            })
            .join()
            .unwrap()
        };
        let _head = head_scope_guard(Some("head"));
        assert_eq!(on_its_own_thread(), (None, Some("head".into())));
        let _not_head = head_scope_guard(None);
        let _nested = head_scope_guard(Some("head"));
        assert_eq!(on_its_own_thread(), (None, None));
    }
}
