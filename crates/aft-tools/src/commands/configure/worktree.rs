use super::configure_cancellation_requested;
use crate::context::AppContext;
use crate::root_identity::key::bind_git;
use crate::slog_warn;
#[cfg(test)]
use aft_engine::test_bridge::display_data::AppContextTestExt as _;
use std::path::{Path, PathBuf};

/// Where a bind's folder belongs in Git's layout.
pub(super) struct GitLayout {
    pub(super) is_worktree_bridge: bool,
    pub(super) git_common_dir: Option<PathBuf>,
    /// Git was asked and did not answer within the bind's budget.
    pub(super) timed_out: bool,
}

impl GitLayout {
    fn new((is_worktree_bridge, git_common_dir): (bool, Option<PathBuf>)) -> Self {
        Self {
            timed_out: is_worktree_bridge && git_common_dir.is_none() && bind_git::expired(),
            is_worktree_bridge,
            git_common_dir,
        }
    }

    pub(super) fn ask(ctx: &AppContext, root: &Path) -> Self {
        Self::new(detect_worktree_bridge(ctx, root))
    }

    /// The layout to compare a bind with. `None` when only Git can tell and
    /// the bind shares the root: it may have to run again on another worker,
    /// so it spends the Git budget only once it has the root for itself.
    ///
    /// While a background retry already asks Git for this root
    /// (`git_answer_pending`), the bind does not ask too. It is compared with
    /// the layout the last bind published, so that an unchanged configuration
    /// is answered at once. The retry settles the root later, and refuses its
    /// own answer if the repository was replaced meanwhile.
    ///
    /// `may_be_plain` says that nothing else speaks against the folder still
    /// being a plain one.
    pub(super) fn for_bind(
        ctx: &AppContext,
        root: &Path,
        git_answer_pending: bool,
        may_be_plain: bool,
    ) -> Option<Self> {
        if git_answer_pending {
            return Some(Self::new((ctx.is_worktree_bridge(), ctx.git_common_dir())));
        }
        if !crate::executor::current_bind_gate_is_shared() {
            return Some(Self::ask(ctx, root));
        }
        if let Some(cached) = ctx.cached_worktree_bridge(root) {
            return Some(Self::new(cached));
        }
        // Plain folders have no successful Git probe to cache. Confirm the
        // same layout without Git, then run the usual equivalence checks.
        (may_be_plain
            && !ctx.is_worktree_bridge()
            && ctx.git_common_dir().is_none()
            && crate::git_probe::repository_absence_confirmed(root))
        .then(|| Self::new((false, None)))
    }
}

pub(super) fn detect_worktree_bridge(
    ctx: &AppContext,
    project_root: &Path,
) -> (bool, Option<PathBuf>) {
    if let Some(result) = ctx.cached_worktree_bridge(project_root) {
        return result;
    }

    // This is intentionally separate from artifact-cache-key memoization. The
    // cache key must validate the current HEAD, while worktree topology is
    // stable until the root's `.git` marker changes.
    let fail_closed_topology = || {
        let git_marker_is_file = project_root.join(".git").is_file();
        if git_marker_is_file {
            slog_warn!(
                "git worktree topology probe failed for {}; treating .git file root as borrow-only",
                project_root.display()
            );
        }
        (git_marker_is_file, None)
    };
    // Without runnable git this is the same answer a failed probe gives.
    if configure_cancellation_requested() || !crate::developer_tools::git_usable() {
        return fail_closed_topology();
    }
    #[cfg(test)]
    ctx.record_worktree_bridge_probe_spawn_for_test();
    let output = bind_git::worktree_dirs(project_root);
    if configure_cancellation_requested() {
        return fail_closed_topology();
    }
    let Some(output) = output else {
        // Without topology a linked worktree (including a subfolder of one)
        // must not become the shared writer just because we kept a saved key.
        if bind_git::expired() {
            let plain = crate::git_probe::repository_absence_confirmed(project_root);
            return (!plain, None);
        }
        return fail_closed_topology();
    };
    if !output.status.success() {
        return fail_closed_topology();
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut lines = text.lines();
    let Some(git_dir) = lines.next().map(PathBuf::from) else {
        return fail_closed_topology();
    };
    let Some(common_dir) = lines.next().map(PathBuf::from) else {
        return fail_closed_topology();
    };
    let git_dir = std::fs::canonicalize(&git_dir).unwrap_or(git_dir);
    let common_dir = std::fs::canonicalize(&common_dir).unwrap_or(common_dir);
    let is_worktree_bridge = git_dir != common_dir;
    ctx.cache_worktree_bridge(project_root, is_worktree_bridge, common_dir.clone());
    (is_worktree_bridge, Some(common_dir))
}
