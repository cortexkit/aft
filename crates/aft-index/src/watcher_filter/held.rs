//! What the index serves below a watched root, so the watcher never drops a
//! change to a file that queries still answer from.

use std::cell::OnceCell;
use std::path::Path;

use crate::data_layer::bound_checkouts::{newest_bound_checkouts, root_kind, RootKind};
use crate::data_layer::checkout::CheckoutView;

/// The served views of one watched root, taken once per flush when an ignored
/// path first needs them. Looking a path up takes no lock.
pub(super) struct HeldPaths<'a> {
    root: &'a Path,
    views: OnceCell<Vec<CheckoutView>>,
}

impl<'a> HeldPaths<'a> {
    pub(super) fn below(root: &'a Path) -> Self {
        Self {
            root,
            views: OnceCell::new(),
        }
    }

    /// Whether an index holds `path`, or any file under it when it is or was a
    /// folder. The rules may have changed since the index was built, and the
    /// scan of the path then takes it out.
    pub(super) fn holds(&self, path: &Path) -> bool {
        self.views().iter().any(|view| {
            let Some(relative) = path
                .strip_prefix(view.root())
                .ok()
                .and_then(Path::to_str)
                .filter(|relative| !relative.is_empty())
            else {
                return false;
            };
            #[cfg(windows)]
            let relative = &relative.replace('\\', "/");
            let state = view.current_state();
            state.get(relative.as_bytes()).is_some()
                || state
                    .directory_records(relative.as_bytes())
                    .next()
                    .is_some()
        })
    }

    fn views(&self) -> &[CheckoutView] {
        self.views.get_or_init(|| {
            // Events under a folder of repositories go to each repository's
            // checkout. A project's go to its own alone: a checkout bound to a
            // worktree inside it has a watcher of its own.
            let repositories = root_kind(&crate::path_identity::normalize_path(self.root))
                == RootKind::Repositories;
            newest_bound_checkouts()
                .iter()
                .filter(|checkout| {
                    checkout.root() == self.root
                        || (repositories && checkout.root().starts_with(self.root))
                })
                .filter_map(|checkout| checkout.view())
                .collect()
        })
    }
}
