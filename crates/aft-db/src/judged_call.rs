//! What the path checks of one tool call decided, for the code that opens
//! files after them (see [`aft_base::call_places`]).

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use aft_base::call_places::CallPlaces;
use parking_lot::RwLock;

use crate::access_policy::{AccessDecision, AccessDenial, AccessOperation, AccessPolicy};

/// Which question a check answered about a path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JudgedUse {
    Read,
    /// Writing the content of the file, through a link at the path if one is
    /// there.
    WriteContent,
    /// Creating, replacing or removing the entry itself.
    WriteEntry,
}

/// The record of one call. Its read fence carries it to every thread that
/// works for the call.
pub struct JudgedCall {
    state: RwLock<State>,
    /// The policy for files that the call opens by a name no check saw. It
    /// knows the project and the locations that are never open to file tools,
    /// such as login files, but nothing that a person allowed.
    project: LazyLock<AccessPolicy, BuildPolicy>,
    /// Whether the call may use nothing outside the project except the exact
    /// places that its checks allowed.
    confined: bool,
}

/// `path` in the one spelling under which the record keeps it. On Windows a tool
/// can check a file as `C:\a` and then open it as `\\?\C:\a`.
fn key(path: &Path) -> Cow<'_, Path> {
    #[cfg(windows)]
    return Cow::Owned(aft_base::windows_path::normalize_windows_path(path));
    #[cfg(not(windows))]
    Cow::Borrowed(path)
}

type BuildPolicy = Box<dyn FnOnce() -> AccessPolicy + Send>;

#[derive(Default)]
struct State {
    /// The policy that judged last for each context the call used. A call can
    /// reach the indexes of other checkouts, and each has its own roots.
    policies: Vec<(usize, Arc<AccessPolicy>)>,
    /// The judged location of each checked path, by the path that the check
    /// returned to the tool and by the location itself.
    locations: HashMap<PathBuf, PathBuf>,
    content: HashMap<PathBuf, PathBuf>,
    entries: HashMap<PathBuf, PathBuf>,
}

impl State {
    /// The judged location of `path` or of the nearest folder above it that a
    /// check of this call covers.
    fn covering(&self, path: &Path) -> Option<&PathBuf> {
        path.ancestors()
            .find_map(|ancestor| self.locations.get(ancestor))
    }

    fn admits_read(&self, project: &AccessPolicy, opened: &Path) -> bool {
        let policies = self.policies.iter().map(|(_, policy)| policy.as_ref());
        policies.chain([project]).any(|policy| {
            if policy.decide_read_by_path(opened) == Some(AccessDecision::Allow) {
                return true;
            }
            match policy.decide_resolved(AccessOperation::Read, opened, false) {
                AccessDecision::Allow => true,
                // The person was asked about the folder that the call names,
                // not about each file in it.
                AccessDecision::Ask => self.covering(opened).is_some(),
                AccessDecision::Deny(AccessDenial::UnsafeTemp(_)) => self
                    .covering(opened)
                    .is_some_and(|folder| crate::task_temp_reads::is_scratch(folder)),
                AccessDecision::Deny(_) => false,
            }
        })
    }
}

impl JudgedCall {
    /// `project` builds the policy for names that no check saw. Few calls need
    /// it, so it runs at the first such name.
    pub fn new(project: impl FnOnce() -> AccessPolicy + Send + 'static) -> Self {
        Self {
            state: RwLock::default(),
            project: LazyLock::new(Box::new(project)),
            confined: false,
        }
    }

    /// The record of a call that is confined to the roots of `policy`, which
    /// also judges the paths that the call names. A permission that `policy`
    /// has for another place doesn't count.
    pub fn confined(policy: AccessPolicy) -> Self {
        Self {
            confined: true,
            ..Self::new(move || policy)
        }
    }

    /// Whether the call can't use `location` whatever its policies say.
    fn is_fenced_off(&self, location: &Path) -> bool {
        self.confined
            && !self
                .project
                .roots
                .iter()
                .any(|root| location.starts_with(root))
    }

    /// Let the call read `path`, a document that AFT itself wrote for this
    /// call, such as a fetched page or a file taken from a Git revision.
    pub fn record_own(&self, path: &Path) {
        self.record_candidate(path, crate::policy_path::policy_path(path));
    }

    /// Let the call read `path` at `location`, which is not a closed place, to
    /// see whether the file matters at all. Its content must not get into a
    /// reply before the path is checked in full.
    pub fn record_candidate(&self, path: &Path, location: PathBuf) {
        self.state
            .write()
            .locations
            .insert(key(path).into_owned(), location);
    }

    /// Remember that `policy`, the policy of the context `context`, allowed
    /// `judged_use` of `location` for the path `path`.
    ///
    /// `member` marks a path that the call found by itself in a folder it was
    /// allowed to search. A folder can hold very many of them, so they are only
    /// kept when no checked folder covers them.
    pub fn record(
        &self,
        context: usize,
        policy: &Arc<AccessPolicy>,
        path: &Path,
        location: &Path,
        judged_use: JudgedUse,
        member: bool,
    ) {
        let path = &*key(path);
        if member && {
            let state = self.state.read();
            state.locations.contains_key(path) || state.covering(path).is_some()
        } {
            return;
        }
        let mut state = self.state.write();
        match state.policies.iter_mut().find(|(at, _)| *at == context) {
            Some((_, current)) => *current = Arc::clone(policy),
            None => state.policies.push((context, Arc::clone(policy))),
        }
        for name in [path, &*key(location)] {
            state
                .locations
                .insert(name.to_path_buf(), location.to_path_buf());
            match judged_use {
                JudgedUse::Read => None,
                JudgedUse::WriteContent => state
                    .content
                    .insert(name.to_path_buf(), location.to_path_buf()),
                JudgedUse::WriteEntry => state
                    .entries
                    .insert(name.to_path_buf(), location.to_path_buf()),
            };
        }
    }
}

impl CallPlaces for JudgedCall {
    fn checked_location(&self, path: &Path) -> Option<PathBuf> {
        self.state.read().locations.get(key(path).as_ref()).cloned()
    }

    fn content_target(&self, path: &Path) -> Option<PathBuf> {
        let state = self.state.read();
        let path = &*key(path);
        state
            .content
            .get(path)
            .or_else(|| state.entries.get(path))
            .cloned()
    }

    fn entry_target(&self, path: &Path) -> Option<PathBuf> {
        self.state.read().entries.get(&*key(path)).cloned()
    }

    fn admits_write(&self, location: &Path) -> bool {
        let state = self.state.read();
        // The check of a file also covers the folders that have to be created
        // for it, and removed again if the call fails.
        state
            .content
            .values()
            .chain(state.entries.values())
            .any(|judged| judged.starts_with(location))
            || !self.is_fenced_off(location)
                && state.policies.iter().any(|(_, policy)| {
                    policy.decide_file_write(location, location, true) == AccessDecision::Allow
                })
    }

    fn admits_read(&self, named: &Path, opened: &Path) -> bool {
        let named = &*key(named);
        let state = self.state.read();
        match state.locations.get(named) {
            Some(location) if location == opened => return true,
            // A file that the call found by itself in a folder it may search
            // was judged by its name.
            None if named == opened && state.covering(named).is_some() => return true,
            _ => {}
        }
        if self.is_fenced_off(opened) {
            return false;
        }
        let project = &*self.project;
        named == opened && project.roots.iter().any(|root| opened.starts_with(root))
            || state.admits_read(project, opened)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(root: &Path) -> JudgedCall {
        let root = root.to_path_buf();
        JudgedCall::new(move || AccessPolicy::clone(&policy(&root)))
    }

    fn policy(root: &Path) -> Arc<AccessPolicy> {
        let config = crate::config::Config {
            project_root: Some(root.to_path_buf()),
            file_access: crate::config::FileAccessConfig {
                outside_project: crate::config::OutsideProject::Refuse,
            },
            ..Default::default()
        };
        Arc::new(AccessPolicy::from_config(
            &config,
            Path::new("/storage-of-this-test"),
            vec![root.to_path_buf()],
            Path::new("/home-of-this-test"),
        ))
    }

    #[test]
    fn a_checked_name_only_reads_what_was_judged_or_is_allowed_anyway() {
        let root = Path::new("/project-of-this-test");
        let call = call(root);
        let named = root.join("folder/file.py");
        // Without any check, only the project itself can be read.
        assert!(call.admits_read(&named, &named));
        assert!(!call.admits_read(&named, Path::new("/elsewhere/file.py")));
        let elsewhere = Path::new("/elsewhere/file.py");
        assert!(!call.admits_read(elsewhere, elsewhere));
        call.record(1, &policy(root), &named, &named, JudgedUse::Read, false);
        assert!(call.admits_read(&named, &named));
        assert!(call.admits_read(&named, &root.join("other.py")));
        assert!(!call.admits_read(&named, Path::new("/elsewhere/file.py")));
    }

    #[test]
    fn a_confined_call_gets_nothing_outside_from_a_permission_or_the_setting() {
        let root = Path::new("/project-of-this-test");
        let mut open = AccessPolicy::clone(&policy(root));
        open.outside = AccessDecision::Allow;
        let named = root.join("folder/file.py");
        let elsewhere = Path::new("/elsewhere/file.py");
        // The real path of an open file always has a drive on Windows, so this
        // one needs a drive too.
        let own = &crate::policy_path::policy_path(Path::new("/storage-of-this-test/output.txt"));
        for confined in [false, true] {
            let policy = open.clone();
            let call = if confined {
                JudgedCall::confined(policy)
            } else {
                JudgedCall::new(move || policy)
            };
            call.record(
                1,
                &Arc::new(open.clone()),
                &named,
                &named,
                JudgedUse::Read,
                false,
            );
            assert_eq!(call.admits_read(&named, elsewhere), !confined);
            assert_eq!(call.admits_write(elsewhere), !confined);
            assert!(call.admits_read(&named, &root.join("other.py")));
            assert!(call.admits_write(&root.join("other.py")));
            // A place that a check of this call allowed by itself.
            call.record_own(own);
            assert!(call.admits_read(own, own));
        }
    }

    #[test]
    fn a_found_file_may_not_lead_out_of_the_searched_folder() {
        let root = Path::new("/project-of-this-test");
        let call = call(root);
        call.record(1, &policy(root), root, root, JudgedUse::Read, false);
        let member = root.join("folder/file.py");
        call.record(1, &policy(root), &member, &member, JudgedUse::Read, true);
        assert_eq!(
            call.state.read().locations.len(),
            1,
            "covered members are not kept"
        );
        assert!(call.admits_read(&member, &member));
        assert!(!call.admits_read(&member, Path::new("/elsewhere/file.py")));
        let own = &crate::policy_path::policy_path(Path::new("/storage-of-this-test/page.md"));
        assert!(!call.admits_read(own, own));
        call.record_own(own);
        assert!(call.admits_read(own, own));
    }

    /// A session's saved output lies in AFT's own storage, so only its check
    /// opens it, and a tool may open it in the longer spelling.
    #[cfg(windows)]
    #[test]
    fn a_checked_file_can_be_opened_in_the_other_windows_spelling() {
        let root = Path::new(r"C:\project-of-this-test");
        let output = Path::new(r"C:\storage-of-this-test\io\stdout");
        let exact = Path::new(r"\\?\C:\storage-of-this-test\io\stdout");
        for (checked, opened_as) in [(output, exact), (exact, output), (exact, exact)] {
            let call = call(root);
            assert!(!call.admits_read(opened_as, output));
            call.record(1, &policy(root), checked, output, JudgedUse::Read, false);
            assert!(call.admits_read(opened_as, output));
            let other = Path::new(r"C:\storage-of-this-test\io\other");
            assert!(!call.admits_read(opened_as, other));
            assert!(!call.admits_read(other, other));
            let use_of = JudgedUse::WriteEntry;
            call.record(1, &policy(root), checked, output, use_of, false);
            assert_eq!(call.entry_target(opened_as).as_deref(), Some(output));
            assert_eq!(call.content_target(opened_as).as_deref(), Some(output));
        }
    }

    #[test]
    fn a_write_goes_to_the_judged_place() {
        let root = Path::new("/project-of-this-test");
        let call = call(root);
        let (link, target) = (root.join("link"), root.join("real/file"));
        call.record(
            1,
            &policy(root),
            &link,
            &target,
            JudgedUse::WriteContent,
            false,
        );
        assert_eq!(call.content_target(&link), Some(target.clone()));
        assert_eq!(call.entry_target(&link), None);
        call.record(1, &policy(root), &link, &link, JudgedUse::WriteEntry, false);
        assert_eq!(call.content_target(&link), Some(target));
        assert_eq!(call.entry_target(&link), Some(link));
        assert!(!call.admits_write(Path::new("/elsewhere/file")));

        // Folders above an outside file that was allowed by itself.
        let outside = Path::new("/elsewhere/new/folder/file");
        call.record(
            1,
            &policy(root),
            outside,
            outside,
            JudgedUse::WriteContent,
            false,
        );
        assert!(call.admits_write(Path::new("/elsewhere/new/folder")));
        assert!(!call.admits_write(Path::new("/elsewhere/new/folder/other")));
    }
}
