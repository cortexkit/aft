use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::registry::{ServerDef, ServerKind};
use crate::config::Config;

const SCRATCH_DIR: &str = "sourcekit-lsp";

pub(super) fn for_spawn(
    def: &ServerDef,
    workspace_root: &Path,
    config: &Config,
) -> Option<serde_json::Value> {
    if def.kind != ServerKind::SourceKit {
        return def.initialization_options.clone();
    }
    // Keep the background index with AFT's other rebuildable per-checkout
    // artifacts. The scope key uses the canonical workspace path, so separate
    // checkouts never share a SwiftPM build directory.
    let scratch = scratch_path(&crate::root_cache::cache_root(config), workspace_root);
    let mut options = serde_json::json!({
        "swiftPM": { "scratchPath": scratch.to_string_lossy() }
    });
    if let Some(configured) = def.initialization_options.clone() {
        super::manager::merge_json_override(&mut options, configured);
    }
    Some(options)
}

fn scratch_path(cache_root: &Path, workspace_root: &Path) -> PathBuf {
    cache_root
        .join("inspect")
        .join(crate::path_identity::project_scope_key(workspace_root))
        .join(SCRATCH_DIR)
}

/// Remove AFT's computed scratch path after a deleted checkout is shut down.
/// User-configured initialization options are deliberately not consulted: an
/// override can name an arbitrary directory and is not AFT's to reclaim.
pub fn remove_sourcekit_scratch_for_deleted_root(
    cache_root: &Path,
    workspace_root: &Path,
) -> io::Result<()> {
    match fs::symlink_metadata(workspace_root) {
        Ok(_) => return Ok(()),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) => {}
        Err(error) => return Err(error),
    }
    let inspect = cache_root.join("inspect");
    let scope = inspect.join(crate::path_identity::project_scope_key(workspace_root));
    let scratch = scope.join(SCRATCH_DIR);
    // Do not remove a symlinked path here: it may lead outside the inspect cache.
    for directory in [&inspect, &scope, &scratch] {
        match fs::symlink_metadata(directory) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        }
    }
    fs::remove_dir_all(scratch)
}
