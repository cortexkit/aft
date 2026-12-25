//! Tool results that a CortexKit runner cut for its model and saved whole.
//!
//! When a tool's answer is too long, the runner saves its text in a file below
//! `<CortexKit data folder>/tool-outputs` and names that file in the shortened
//! answer. The files of all sessions lie there, so AFT keeps the folder closed
//! and opens a file only for the session it was saved for. The names of the
//! folders and the rule for who may open a file come from the runners' shared
//! contract (`cortexkit-role-llm-runner`).
//!
//! Who asks is decided by [`Route`], which only the dispatch of a call sets,
//! from the route that the call arrived on. A call without one, such as one from
//! another computer, from an app that isn't trusted or from a host without
//! routes, can open nothing here.

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use cortexkit_role_llm_runner::saved_output::{self, Opens};

/// The answer to a path that leads to another session's output.
pub const OTHER_SESSION: &str = "This output was saved for another part of this chat, so it can't be opened here. Run the tool again to get its output.";

/// The answer to a file of this session that its runner has removed already.
pub const GONE: &str =
    "This saved output isn't there any more. Run the tool again to get its output.";

/// The harness and session that a call's route was opened with, letter for
/// letter: the runner made the name of the session's folder from the same two.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Route {
    pub harness: String,
    pub session: String,
}

thread_local! {
    static ROUTE: RefCell<Option<Route>> = const { RefCell::new(None) };
}

/// Restores the thread's earlier route when dropped.
pub struct RouteScope(Option<Route>);

impl Drop for RouteScope {
    fn drop(&mut self) {
        let previous = self.0.take();
        ROUTE.with(|slot| *slot.borrow_mut() = previous);
    }
}

/// Run the call on this thread for `route`. `None` closes every saved output.
#[must_use]
pub fn enter(route: Option<Route>) -> RouteScope {
    RouteScope(ROUTE.with(|slot| slot.replace(route)))
}

pub fn current() -> Option<Route> {
    ROUTE.with(|slot| slot.borrow().clone())
}

/// What `path` is for the route of the call on this thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Saved {
    /// An output of the calling session, with every link in its path resolved.
    /// The file may be gone already.
    Own(PathBuf),
    /// Something else in the folder of saved outputs, or a path through it.
    OtherSession,
    /// Not a saved output: the usual rules for a path apply.
    No,
}

/// Whether `path` is an output that was saved for the call on this thread.
pub fn is_own(path: &Path) -> bool {
    path.is_absolute()
        && current().is_some_and(|route| matches!(route.look_up(path), Saved::Own(_)))
}

/// The folders with the outputs of the session that the call on this thread
/// belongs to. A command may read them, whatever its sandbox closes around
/// them.
pub fn own_folders() -> Vec<PathBuf> {
    current().map_or_else(Vec::new, |route| route.folders())
}

impl Route {
    /// Look up `path`, which must be absolute. This reads the file system, so a
    /// caller that must not wait for a slow disk uses a helper thread.
    pub fn look_up(&self, path: &Path) -> Saved {
        // Nothing may look at a network folder before the person was asked.
        if aft_base::network_share::outside_allowance(path) {
            return Saved::No;
        }
        look_up_in(&roots(), self, path)
    }

    /// The folders with this session's outputs, one for each runner that saved
    /// some. A folder that doesn't exist yet is left out.
    pub fn folders(&self) -> Vec<PathBuf> {
        folders_in(&roots(), self)
    }
}

/// The folders of saved outputs, whether or not they exist.
fn roots() -> Vec<PathBuf> {
    aft_base::cortexkit_data::saved_output_roots(&aft_base::read_deny::home_folder())
}

fn look_up_in(roots: &[PathBuf], route: &Route, path: &Path) -> Saved {
    // Ordinary paths end here, after one lookup: a path without a link that
    // doesn't lie in the folder can't lead into it or through it.
    let plain = aft_base::path_identity::normalize_path(path);
    let resolved = std::fs::canonicalize(path)
        .ok()
        .map(|path| aft_base::path_identity::normalize_path(&path));
    let mut other = false;
    for root in roots {
        let below = |path: &Path| {
            aft_base::policy_path::contains_resolved(path, root)
                || aft_base::policy_path::contains_resolved(
                    path,
                    &aft_base::policy_path::policy_path(root),
                )
        };
        if resolved.as_deref() == Some(plain.as_path()) && !below(&plain) {
            continue;
        }
        let Some(data) = root.parent() else {
            continue;
        };
        match saved_output::opens(data, &route.harness, &route.session, path) {
            Opens::Yes => {
                let file = resolved
                    .clone()
                    .unwrap_or_else(|| aft_base::policy_path::policy_path(path));
                // The link that was judged above can have been exchanged since.
                // Take the place that was found only if it is this session's too.
                if saved_output::opens(data, &route.harness, &route.session, &file) == Opens::Yes {
                    return Saved::Own(file);
                }
                other = true;
            }
            Opens::OtherSession => other = true,
            // A link in the folder itself can lead anywhere. A path that is
            // written as one into the folder stays closed.
            Opens::NotSaved => other |= below(&plain),
        }
    }
    if other {
        Saved::OtherSession
    } else {
        Saved::No
    }
}

fn folders_in(roots: &[PathBuf], route: &Route) -> Vec<PathBuf> {
    let name = saved_output::session_folder(&route.harness, &route.session);
    // A link in place of a folder could open another place to a command.
    let folder = |path: &Path| {
        std::fs::symlink_metadata(path)
            .is_ok_and(|metadata| metadata.is_dir() && !metadata.file_type().is_symlink())
    };
    let mut folders = roots
        .iter()
        .filter_map(|root| std::fs::canonicalize(root).ok())
        .filter_map(|root| std::fs::read_dir(root).ok())
        .flatten()
        .filter_map(Result::ok)
        .map(|runner| runner.path())
        .filter(|runner| folder(runner))
        .map(|runner| runner.join(&name))
        .filter(|session| folder(session))
        .map(|session| aft_base::path_identity::normalize_path(&session))
        .collect::<Vec<_>>();
    folders.sort_unstable();
    folders.dedup();
    folders
}

#[cfg(test)]
#[path = "saved_outputs_tests.rs"]
mod tests;
