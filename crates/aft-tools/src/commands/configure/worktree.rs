use super::configure_cancellation_requested;
use crate::context::AppContext;
use crate::root_identity::key::bind_git;
use crate::slog_warn;
#[cfg(test)]
use aft_engine::test_bridge::display_data::AppContextTestExt as _;
use std::path::{Path, PathBuf};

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
